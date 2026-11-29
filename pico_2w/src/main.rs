//! This example tests the RP Pico 2 W onboard LED.
//!
//! It does not work with the RP Pico 2 board. See `blinky.rs`.

#![no_std]
#![no_main]
#![warn(clippy::pedantic)]
extern crate alloc;

mod temp_humidity_sensor;

use alloc::sync::Arc;
use chlorophyll_protocol::postcard::to_allocvec;
use chlorophyll_protocol::{DataType, temperature, humidity, light, PacketBuilder, postcard, Packet, PacketCommand};
use chlorophyll_sensor_lib::config::{self as device_config, DeviceConfig};
use embassy_rp::flash::{Flash, ERASE_SIZE};
use chlorophyll_ui::display::{DisplayState, SensorDisplay};
use chlorophyll_ui::displays::binary_250x122::Display250x122Binary;
use core::cell::RefCell;
use core::net::Ipv4Addr;
use chlorophyll_sensor_lib::State;
use core::sync::atomic::Ordering;
use cyw43::JoinOptions;
use cyw43_pio::{PioSpi, RM2_CLOCK_DIVIDER};
use defmt::{info, unwrap, warn};
use embassy_embedded_hal::shared_bus::blocking::i2c::I2cDevice;
use embassy_executor::Spawner;
use embassy_futures::select::{Either, select};
use embassy_net::{IpAddress, Stack};
use embassy_net::{
    IpEndpoint, StackResources,
    udp::{PacketMetadata, UdpSocket},
};
use embassy_rp::gpio::{Input, Level, Output};
use embassy_rp::peripherals::{DMA_CH0, I2C1, PIO0, SPI0};
use embassy_rp::pio::{InterruptHandler, Pio};
use embassy_rp::spi;
use embassy_rp::spi::{Async, Spi};
use embassy_rp::watchdog::Watchdog;
use embassy_rp::{
    bind_interrupts,
    i2c::{self, InterruptHandler as I2CInterruptHandler},
};
use embassy_rp::{block::ImageDef, clocks::RoscRng};
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::{CriticalSectionRawMutex, NoopRawMutex};
use embassy_sync::channel::{Channel, Receiver, Sender};
use embassy_time::{Delay, Duration, Timer};
use embedded_alloc::LlffHeap as Heap;
use embedded_hal::digital::{InputPin, OutputPin};
use embedded_hal_async::spi::SpiDevice as AsyncSpiDeviceTrait;
use embedded_hal_bus::spi::ExclusiveDevice;
use ssd1680::driver::Ssd1680Async;
use ssd1680::graphics::{Display, Display2in13, DisplayRotation};
use static_cell::StaticCell;
use tsl2591_eh_driver::Driver as Tsl2591Driver;
use {defmt_rtt as _, panic_probe as _};

// Type defs
type I2c1Bus = Mutex<NoopRawMutex, RefCell<i2c::I2c<'static, I2C1, i2c::Blocking>>>;

const SENSOR_DATA_CHANNEL_DEPTH: usize = 32;

#[cfg(all(
    not(feature = "flash-2mb"),
    not(feature = "flash-4mb"),
    not(feature = "flash-8mb"),
))]
compile_error!("Select a flash size feature: flash-2mb, flash-4mb, or flash-8mb");

#[cfg(feature = "flash-2mb")] const FLASH_SIZE: usize = 2 * 1024 * 1024;
#[cfg(feature = "flash-4mb")] const FLASH_SIZE: usize = 4 * 1024 * 1024;
#[cfg(feature = "flash-8mb")] const FLASH_SIZE: usize = 8 * 1024 * 1024;

/// Offset of the device-config sector: the last 4 KB of flash, outside the firmware image.
const SETTINGS_OFFSET: u32 = (FLASH_SIZE - ERASE_SIZE) as u32;

type NvmFlash = Flash<'static, embassy_rp::peripherals::FLASH, embassy_rp::flash::Blocking, FLASH_SIZE>;

type SensorDataChannel = Channel<CriticalSectionRawMutex, DataType, SENSOR_DATA_CHANNEL_DEPTH>;
type SensorDataReceiver =
    Receiver<'static, CriticalSectionRawMutex, DataType, SENSOR_DATA_CHANNEL_DEPTH>;
type SensorDataSender =
    Sender<'static, CriticalSectionRawMutex, DataType, SENSOR_DATA_CHANNEL_DEPTH>;
type DisplaySpiDevice = ExclusiveDevice<Spi<'static, SPI0, Async>, Output<'static>, Delay>;

// Static vars
#[global_allocator]
static HEAP: Heap = Heap::empty();

static_toml::static_toml! {
    static CONFIG = include_toml!("config.toml");
}

#[unsafe(link_section = ".start_block")]
#[used]
pub static IMAGE_DEF: ImageDef = ImageDef::secure_exe();

// Program metadata for `picotool info`.
// This isn't needed, but it's recommended to have these minimal entries.
#[unsafe(link_section = ".bi_entries")]
#[used]
pub static PICOTOOL_ENTRIES: [embassy_rp::binary_info::EntryAddr; 4] = [
    embassy_rp::binary_info::rp_program_name!(c"Blinky Example"),
    embassy_rp::binary_info::rp_program_description!(
        c"This example tests the RP Pico 2 W's onboard LED, connected to GPIO 0 of the cyw43 \
        (WiFi chip) via PIO 0 over the SPI bus."
    ),
    embassy_rp::binary_info::rp_cargo_version!(),
    embassy_rp::binary_info::rp_program_build_attribute!(),
];

bind_interrupts!(struct Irqs {
    PIO0_IRQ_0 => InterruptHandler<PIO0>;
    I2C1_IRQ => I2CInterruptHandler<I2C1>;
});

static SENSOR_DATA_CHANNEL: SensorDataChannel = Channel::new();

// Funcs
#[embassy_executor::task]
async fn cyw43_task(
    runner: cyw43::Runner<'static, Output<'static>, PioSpi<'static, PIO0, 0, DMA_CH0>>,
) -> ! {
    runner.run().await
}

#[embassy_executor::task]
async fn net_task(mut runner: embassy_net::Runner<'static, cyw43::NetDriver<'static>>) -> ! {
    runner.run().await
}

#[embassy_executor::task]
async fn watchdog_task(mut watchdog: Watchdog) -> ! {
    loop {
        Timer::after(Duration::from_secs(4)).await;
        watchdog.feed();
    }
}

/// Handles all sensors that read from the i2c1 shared bus
#[embassy_executor::task]
async fn i2c1_sensor_task(i2c_bus: &'static I2c1Bus, tx: SensorDataSender) {
    info!("Init I2c Shared bus");
    let i2c_device = I2cDevice::new(i2c_bus);
    let timer = &mut Delay;
    let mut aht20_uninit = aht20_driver::AHT20::new(i2c_device, aht20_driver::SENSOR_ADDRESS);
    let mut aht20 = aht20_uninit.init(timer).unwrap();

    // TSL2591
    let tsl_device = I2cDevice::new(i2c_bus);
    let mut tsl2591 = Tsl2591Driver::new(tsl_device).unwrap();
    tsl2591.enable().unwrap();

    loop {
        let measure = aht20.measure(timer).unwrap();
        tx.send(DataType::Temperature(temperature::Celsius::new(
            measure.temperature,
        )))
        .await;
        tx.send(DataType::RelativeHumidity(humidity::RelativeHumidity::new(
            measure.humidity,
        )))
        .await;

        let lux_value = match tsl2591.get_channel_data() {
            Err(_) => {
                warn!("Light sensor I2C error reading channel data");
                None
            }
            Ok((ch0, ch1)) => {
                tx.send(DataType::LightFull(light::SpectralChannel::new(ch0 as f32)))
                    .await;
                tx.send(DataType::LightInfrared(light::SpectralChannel::new(ch1 as f32)))
                    .await;
                tx.send(DataType::LightVisible(light::SpectralChannel::new(
                    ch0.saturating_sub(ch1) as f32,
                )))
                .await;

                match tsl2591.calculate_lux(ch0, ch1) {
                    Ok(lux) => Some(light::Lux::new(lux)),
                    Err(tsl2591_eh_driver::Error::SignalOverflow()) => {
                        warn!("Light sensor saturated (signal overflow)");
                        None
                    }
                    Err(tsl2591_eh_driver::Error::InfraredOverflow()) => {
                        warn!("Light sensor infrared overflow");
                        None
                    }
                    Err(tsl2591_eh_driver::Error::IdMismatch(id)) => {
                        warn!("Light sensor ID mismatch: {}", id);
                        None
                    }
                    Err(tsl2591_eh_driver::Error::I2cError(_)) => {
                        warn!("Light sensor I2C error during lux calculation");
                        None
                    }
                }
            }
        };
        if let Some(lux_value) = lux_value {
            tx.send(DataType::Light(lux_value)).await;
        }

        Timer::after(Duration::from_millis(100)).await;
    }
}

fn get_unique_id() -> u128 {
    u128::from(embassy_rp::otp::get_chipid().expect("error fetching chip ID"))
}

/// Handles all network I/O: responds to sensor info requests, then streams sensor data multicast.
///
/// Protocol flow:
///   Server → multicast `RequestSensorInfo` → we reply `SensorsInfo` (unicast, chip ID in header)
///   `DataReading` packets are multicast to 239.0.0.1:5000 so every server receives them
#[embassy_executor::task]
async fn network_task(stack: Stack<'static>, rx: SensorDataReceiver, _shared_state: Arc<State>, flash_periph: embassy_rp::Peri<'static, embassy_rp::peripherals::FLASH>) {
    let mut flash = Flash::<_, embassy_rp::flash::Blocking, FLASH_SIZE>::new_blocking(flash_periph);

    let mut cfg: DeviceConfig = device_config::load(&mut flash, SETTINGS_OFFSET).unwrap_or_default();
    if !cfg.name.is_empty() {
        info!("Loaded sensor name from NVM: {}", cfg.name.as_str());
    }
    info!("network_task: waiting for DHCP");
    while !stack.is_config_up() {
        Timer::after_millis(100).await;
    }
    info!("DHCP is up");

    let multicast_ip = IpAddress::Ipv4(Ipv4Addr::new(239, 0, 0, 1));
    stack
        .join_multicast_group(multicast_ip)
        .expect("Unable to join multicast group");

    static RX_BUFFER: StaticCell<[u8; 4096]> = StaticCell::new();
    static TX_BUFFER: StaticCell<[u8; 4096]> = StaticCell::new();
    static RX_META: StaticCell<[PacketMetadata; 16]> = StaticCell::new();
    static TX_META: StaticCell<[PacketMetadata; 16]> = StaticCell::new();
    static RECV_BUF: StaticCell<[u8; 1500]> = StaticCell::new();

    let rx_buffer = RX_BUFFER.init([0; 4096]);
    let tx_buffer = TX_BUFFER.init([0; 4096]);
    let rx_meta = RX_META.init([PacketMetadata::EMPTY; 16]);
    let tx_meta = TX_META.init([PacketMetadata::EMPTY; 16]);
    let recv_buf = RECV_BUF.init([0; 1500]);

    let mut socket = UdpSocket::new(stack, rx_meta, rx_buffer, tx_meta, tx_buffer);
    socket.bind(5000).expect("Error binding to socket");

    let packet_builder = PacketBuilder::new(get_unique_id());
    let multicast_ep = IpEndpoint::new(IpAddress::Ipv4(Ipv4Addr::new(239, 0, 0, 1)), 5000);

    // On boot, multicast our name so any already-running server learns it immediately.
    if !cfg.name.is_empty() {
        let ann = packet_builder.build(PacketCommand::SensorsInfo(Some(cfg.name.as_str().into())));
        if let Ok(data) = to_allocvec(&ann) {
            if let Err(e) = socket.send_to(&data, multicast_ep).await {
                warn!("boot announce send error: {:?}", e);
            } else {
                info!("Announced name \"{}\" to multicast", cfg.name.as_str());
            }
        }
    }

    loop {
        match select(socket.recv_from(recv_buf), rx.receive()).await {
            Either::First(recv_result) => match recv_result {
                Ok((len, meta)) => {
                    let src = meta.endpoint;
                    if let Ok(packet) = postcard::from_bytes::<Packet>(&recv_buf[..len]) {
                        if packet.command() == &PacketCommand::RequestSensorInfo {
                            info!("RequestSensorInfo from {:?}", src);
                            let name = if cfg.name.is_empty() { None } else { Some(cfg.name.as_str().into()) };
                            // Unicast back to the requester — they have our address from this packet.
                            let resp = packet_builder.build(PacketCommand::SensorsInfo(name));
                            if let Ok(data) = to_allocvec(&resp) {
                                if let Err(e) = socket.send_to(&data, src).await {
                                    warn!("SensorsInfo send error: {:?}", e);
                                }
                            } else {
                                warn!("SensorsInfo serialize error");
                            }
                        } else if let PacketCommand::SetName(ref name) = packet.command().clone() {
                            if packet.id() == get_unique_id() {
                                info!("SetName: storing \"{}\" to NVM", name.as_str());
                                cfg.name = name.as_str().try_into().unwrap_or_default();
                                device_config::save(&mut flash, SETTINGS_OFFSET, ERASE_SIZE as u32, &cfg);
                                // Multicast confirmation so all servers learn the new name immediately.
                                let ann = packet_builder.build(PacketCommand::SensorsInfo(Some(cfg.name.as_str().into())));
                                if let Ok(data) = to_allocvec(&ann) {
                                    if let Err(e) = socket.send_to(&data, multicast_ep).await {
                                        warn!("SetName confirm send error: {:?}", e);
                                    }
                                }
                            }
                        }
                    } else { warn!("packet parse error") }
                }
                Err(e) => warn!("recv_from error: {:?}", e),
            },
            Either::Second(reading) => {
                let packet = packet_builder.build(PacketCommand::DataReading(reading));
                if let Ok(data) = to_allocvec(&packet) {
                    if let Err(e) = socket.send_to(&data, multicast_ep).await {
                        warn!("DataReading send error: {:?}", e);
                    }
                } else { warn!("DataReading serialize error") }
            }
        }
    }
}

/// Counts-per-lux for the TSL2591 at its default 200ms integration / MED (25x) gain —
/// `(integration_ms * gain) / 408`, matching `tsl2591_eh_driver::calculate_lux`'s internal
/// `cpl`. The driver never exposes the configured gain/integration time (no public getters),
/// and this firmware never calls `set_gain`/`set_timing`, so the defaults are hardcoded here;
/// if that ever changes, this constant needs to change with it.
const TSL2591_COUNTS_PER_LUX: f32 = (200.0 * 25.0) / 408.0;

/// Converts a raw visible-channel count (full − infrared) to an approximate lux value,
/// using the sensor's own gain/integration calibration but without the driver's extra
/// IR-rejection multiplier — good enough for a human-readable display value.
fn visible_counts_to_lux(counts: f32) -> f32 {
    counts / TSL2591_COUNTS_PER_LUX
}

struct Averager<T> {
    sum: T,
    count: usize,
}

impl<T: Default> Default for Averager<T> {
    fn default() -> Self {
        Self {
            sum: T::default(),
            count: 0,
        }
    }
}

impl<T> Averager<T>
where
    T: core::ops::Add<Output = T> + core::ops::Div<usize, Output = T> + Default + Copy,
{
    fn push(&mut self, val: T) {
        self.sum = self.sum + val;
        self.count += 1;
    }

    fn avg(self) -> Option<T> {
        if self.count > 0 {
            Some(self.sum / self.count)
        } else {
            None
        }
    }
}

async fn run_display<SPI, DC, BSY, RST>(
    spi_device: SPI,
    dc: DC,
    busy: BSY,
    rst: RST,
    rx: SensorDataReceiver,
    state: Arc<State>,
) where
    SPI: AsyncSpiDeviceTrait,
    DC: OutputPin,
    BSY: InputPin,
    RST: OutputPin,
{
    static WHITE: [u8; (ssd1680::WIDTH as usize / 8) * ssd1680::HEIGHT as usize] =
        [0xFF; (ssd1680::WIDTH as usize / 8) * ssd1680::HEIGHT as usize];

    let mut delay = Delay;
    let mut ssd1680 = Ssd1680Async::new(spi_device, busy, dc, rst, &mut delay)
        .await
        .unwrap();
    ssd1680.full_refresh(&WHITE, &mut delay).await.unwrap();
    let mut display = Display250x122Binary::new(Display2in13::bw());
    display.inner.set_rotation(DisplayRotation::Rotate270);

    let delay_duration = Duration::from_millis(1);

    // Main render loop
    // every 5ms, accumulate all available sensors data
    // and render a new frame
    loop {
        // Wait for data
        rx.ready_to_receive().await;
        // Accumulate the avg of all available readings
        let mut humidity = Averager::default();
        let mut temperature = Averager::default();
        let mut lux = Averager::default();

        while let Ok(reading) = rx.try_receive() {
            match reading {
                DataType::Temperature(celsius) => temperature.push(celsius),
                DataType::RelativeHumidity(relative_humidity) => humidity.push(relative_humidity),
                // The display shows the visible-spectrum reading (more relevant to plants
                // than the standard full+IR-rejected lux), not the raw `Light` value.
                DataType::LightVisible(channel) => {
                    lux.push(light::Lux::new(visible_counts_to_lux(channel.counts())));
                }
                DataType::Light(_) | DataType::LightFull(_) | DataType::LightInfrared(_) => {}
            }
        }

        let state = DisplayState {
            temperature: temperature.avg(),
            humidity: humidity.avg(),
            lux: lux.avg(),
            watchdog_reset: state.was_reset_by_watchdog.load(Ordering::Relaxed),
            pairing_qr: None,
        };

        display.render(&state).unwrap();
        ssd1680
            .display_frame(display.inner.buffer(), &mut Delay)
            .await
            .unwrap();
        Timer::after(delay_duration).await;
    }
}

/// Concrete Embassy task — thin wrapper over `run_display`.
#[embassy_executor::task]
async fn display_task(
    spi_device: DisplaySpiDevice,
    dc: Output<'static>,
    busy: Input<'static>,
    rst: Output<'static>,
    rx: SensorDataReceiver,
    state: Arc<State>,
) {
    run_display(spi_device, dc, busy, rst, rx, state).await;
}

#[embassy_executor::main]
async fn main(spawner: Spawner) {
    // Init allocator
    {
        use core::mem::MaybeUninit;
        use core::ptr::addr_of_mut;
        const HEAP_SIZE: usize = 1024;
        static mut HEAP_MEM: [MaybeUninit<u8>; HEAP_SIZE] = [MaybeUninit::uninit(); HEAP_SIZE];
        unsafe { HEAP.init(addr_of_mut!(HEAP_MEM) as usize, HEAP_SIZE) }
    }

    let p = embassy_rp::init(Default::default());

    let state = Arc::new(State::default());

    let mut watchdog = Watchdog::new(p.WATCHDOG);
    let was_reset = watchdog
        .reset_reason()
        .is_some_and(|r| r == embassy_rp::watchdog::ResetReason::TimedOut);

    state
        .was_reset_by_watchdog
        .store(was_reset, Ordering::Relaxed);

    if was_reset {
        warn!("*** Watchdog reset detected ***");
    }

    watchdog.start(Duration::from_secs(8));
    unwrap!(spawner.spawn(watchdog_task(watchdog)));

    let mut rng = RoscRng;
    let fw = include_bytes!("../cyw43-firmware/43439A0.bin");
    let clm = include_bytes!("../cyw43-firmware/43439A0_clm.bin");

    //TODO: I think there is a cleaner way to do this ... with a feature flag ?
    //is there a way to detect if we have it flashed or not ?
    // To make flashing faster for development, you may want to flash the firmwares independently
    // at hardcoded addresses, instead of baking them into the program with `include_bytes!`:
    //     probe-rs download ../../cyw43-firmware/43439A0.bin --binary-format bin --chip RP2040 --base-address 0x10100000
    //     probe-rs download ../../cyw43-firmware/43439A0_clm.bin --binary-format bin --chip RP2040 --base-address 0x10140000
    //let fw = unsafe { core::slice::from_raw_parts(0x10100000 as *const u8, 230321) };
    //let clm = unsafe { core::slice::from_raw_parts(0x10140000 as *const u8, 4752) };

    let pwr = Output::new(p.PIN_23, Level::Low);
    let cs = Output::new(p.PIN_25, Level::High);
    let mut pio = Pio::new(p.PIO0, Irqs);
    let spi = PioSpi::new(
        &mut pio.common,
        pio.sm0,
        RM2_CLOCK_DIVIDER,
        pio.irq0,
        cs,
        p.PIN_24,
        p.PIN_29,
        p.DMA_CH0,
    );

    static NETWORK_STATE: StaticCell<cyw43::State> = StaticCell::new();
    let network_state = NETWORK_STATE.init(cyw43::State::new());
    let (net_device, mut control, runner) = cyw43::new(network_state, pwr, spi, fw).await;
    unwrap!(spawner.spawn(cyw43_task(runner)));

    control.init(clm).await;
    control
        .set_power_management(cyw43::PowerManagementMode::PowerSave)
        .await;

    let net_config = embassy_net::Config::dhcpv4(Default::default());
    let seed = rng.next_u64();

    info!("Setting up Network");
    static RESOURCES: StaticCell<StackResources<3>> = StaticCell::new();
    let (stack, runner) = embassy_net::new(
        net_device,
        net_config,
        RESOURCES.init(StackResources::new()),
        seed,
    );

    unwrap!(spawner.spawn(net_task(runner)));
    loop {
        match control
            .join(
                CONFIG.wifi.ssid,
                JoinOptions::new(CONFIG.wifi.password.as_bytes()),
            )
            .await
        {
            Ok(()) => break,
            Err(err) => {
                info!("join failed with status={}", err.status);
            }
        }
    }

    unwrap!(spawner.spawn(network_task(
        stack,
        SENSOR_DATA_CHANNEL.receiver(),
        state.clone(),
        p.FLASH,
    )));

    info!("Building display");
    let disp_spi: Spi<'_, _, Async> =
        Spi::new_txonly(p.SPI0, p.PIN_2, p.PIN_3, p.DMA_CH1, spi::Config::default());
    let disp_cs = Output::new(p.PIN_5, Level::High);
    let disp_spi_device = ExclusiveDevice::new(disp_spi, disp_cs, Delay);
    unwrap!(spawner.spawn(display_task(
        disp_spi_device,
        Output::new(p.PIN_4, Level::Low),                // dc
        Input::new(p.PIN_1, embassy_rp::gpio::Pull::Up), // busy
        Output::new(p.PIN_0, Level::Low),                // rst
        SENSOR_DATA_CHANNEL.receiver(),
        state.clone()
    )));

    info!("Init I2c Shared bus");
    let sda = p.PIN_14;
    let scl = p.PIN_15;
    let i2c = i2c::I2c::new_blocking(p.I2C1, scl, sda, i2c::Config::default());
    static I2C_BUS: StaticCell<I2c1Bus> = StaticCell::new();
    let i2c_bus = I2C_BUS.init(Mutex::new(RefCell::new(i2c)));

    unwrap!(spawner.spawn(i2c1_sensor_task(i2c_bus, SENSOR_DATA_CHANNEL.sender())));

    // Blink LED
    let mut led_on = false;
    loop {
        control.gpio_set(0, led_on).await;
        led_on = !led_on;
        Timer::after(Duration::from_millis(1000)).await;
    }
}
