#![no_std]
#![no_main]
#![recursion_limit = "256"]

use core::cell::RefCell;
use core::mem::MaybeUninit;
use core::pin::pin;
use core::ptr::addr_of_mut;
use core::sync::atomic::Ordering;

use chlorophyll_firmware::display::run_display;
use chlorophyll_firmware::matter::{
    BasicInfoConfig, DiscoveryCapabilities, ENDPOINTS_LEN, SensorClusters, build_pairing_qr,
    device_info, is_enrolled, sensor_endpoints, sensor_node,
};
use chlorophyll_firmware::sensors::run_i2c_sensors;
use chlorophyll_firmware::state::{DeviceState, DisplaySignal};
use chlorophyll_ui::display::{DisplayState, PairingQr};
use cyw43::{Aligned, A4, aligned_bytes};
use defmt::{info, unwrap, warn};
#[cfg(feature = "persist")]
use embassy_embedded_hal::adapter::BlockingAsync;
use embassy_embedded_hal::shared_bus::blocking::i2c::I2cDevice;
use embassy_executor::Spawner;
use embassy_rp::clocks::RoscRng;
use embassy_rp::dma;
#[cfg(feature = "persist")]
use embassy_rp::flash::Flash;
use embassy_rp::gpio::{Input, Level, Output, OutputOpenDrain, Pull};
use embassy_rp::i2c;
use embassy_rp::mode::{Async as RpAsync, Blocking as RpBlocking};
use embassy_rp::peripherals::{DMA_CH0, DMA_CH1, DMA_CH2, PIN_14, PIN_15, PIO0};
use embassy_rp::pio::InterruptHandler;
use embassy_rp::spi::{self, Spi};
use embassy_rp::watchdog::{ResetReason, Watchdog};
use embassy_rp::{Peri, bind_interrupts};
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_time::{Delay, Duration, Timer, block_for};
use embedded_alloc::LlffHeap;
use embedded_hal_bus::spi::ExclusiveDevice;
use panic_rtt_target as _;
#[cfg(not(feature = "persist"))]
use rs_matter_embassy::matter::persist::DummyKvBlobStore;
#[cfg(feature = "persist")]
use rs_matter_embassy::persist::SeqMapKvBlobStore;
use rs_matter_embassy::enet::net::StaticPool;
use rs_matter_embassy::matter::Matter;
use rs_matter_embassy::matter::crypto::{Crypto, default_crypto};
use rs_matter_embassy::matter::dm::endpoints::ROOT_ENDPOINT_ID;
use rs_matter_embassy::matter::dm::{Async, EmptyHandler, Endpoint, Node};
use rs_matter_embassy::matter::utils::init::InitMaybeUninit;
use rs_matter_embassy::rand::reseeding_csprng;
use rs_matter_embassy::stack::MatterStack;
use rs_matter_embassy::stack::wireless::BTP_BUMP_SIZE;
use rs_matter_embassy::wireless::rp::RpWifiRadio;
use rs_matter_embassy::wireless::{EmbassyWifi, EmbassyWifiNetwork};
use static_cell::{ConstStaticCell, StaticCell};

type I2c1Bus = Mutex<NoopRawMutex, RefCell<i2c::I2c<'static, RpBlocking>>>;
type DisplaySpiDevice = ExclusiveDevice<Spi<'static, RpAsync>, Output<'static>, Delay>;

static POOL: ConstStaticCell<StaticPool<{ cyw43::RX_BUF_SIZE }, 16, { cyw43::RX_BUF_ALIGN }>> =
    ConstStaticCell::new(StaticPool::new());

static DEVICE_STATE: DeviceState = DeviceState {
    was_reset_by_watchdog: core::sync::atomic::AtomicBool::new(false),
};
static DISPLAY_SIGNAL: DisplaySignal = DisplaySignal::new();

macro_rules! mk_static {
    ($t:ty) => {{
        static STATIC_CELL: static_cell::StaticCell<$t> = static_cell::StaticCell::new();
        STATIC_CELL.uninit()
    }};
    ($t:ty, $val:expr) => {{
        mk_static!($t).write($val)
    }};
}

bind_interrupts!(struct Irqs {
    PIO0_IRQ_0 => InterruptHandler<PIO0>;
    DMA_IRQ_0 => dma::InterruptHandler<DMA_CH0>, dma::InterruptHandler<DMA_CH1>, dma::InterruptHandler<DMA_CH2>;
});

const BUMP_SIZE: usize = 49152 + BTP_BUMP_SIZE;
const LOG_RINGBUF_SIZE: usize = 2048;

#[cfg(feature = "persist")]
const FLASH_SIZE: usize = 2 * 1024 * 1024;
#[cfg(feature = "persist")]
const MATTER_FLASH_START: u32 = 0x1F_0000;
#[cfg(feature = "persist")]
const MATTER_FLASH_END: u32 = 0x20_0000;

#[global_allocator]
static HEAP: LlffHeap = LlffHeap::empty();

const ENDPOINTS: [Endpoint<'static>; ENDPOINTS_LEN] =
    sensor_endpoints(MatterStack::<0, EmbassyWifiNetwork>::wifi_root_endpoint());
const NODE: Node<'static> = sensor_node(&ENDPOINTS);

#[embassy_executor::task]
async fn watchdog_task(mut watchdog: Watchdog<'static>) -> ! {
    loop {
        Timer::after(Duration::from_secs(2)).await;
        watchdog.feed(Duration::from_secs(8));
    }
}

fn recover_i2c_bus(scl: &mut Peri<'static, PIN_15>, sda: &mut Peri<'static, PIN_14>) {
    let mut scl_pin = OutputOpenDrain::new(scl.reborrow(), Level::High);
    let mut sda_pin = OutputOpenDrain::new(sda.reborrow(), Level::High);
    scl_pin.set_pullup(true);
    sda_pin.set_pullup(true);
    block_for(Duration::from_micros(10));

    if sda_pin.is_low() {
        warn!("I2C1 SDA stuck low at boot; clocking bus recovery pulses");
        for _ in 0..9 {
            if sda_pin.is_high() {
                break;
            }
            scl_pin.set_low();
            block_for(Duration::from_micros(10));
            scl_pin.set_high();
            block_for(Duration::from_micros(10));
        }

        // Emit STOP condition to release any target expecting end-of-frame.
        scl_pin.set_low();
        block_for(Duration::from_micros(10));
        sda_pin.set_low();
        block_for(Duration::from_micros(10));
        scl_pin.set_high();
        block_for(Duration::from_micros(10));
        sda_pin.set_high();
        block_for(Duration::from_micros(10));
        info!("I2C1 bus recovery done (sda_high={})", sda_pin.is_high());
    }
}

#[embassy_executor::task]
async fn sensor_task(
    i2c_bus: &'static I2c1Bus,
    clusters: &'static SensorClusters,
    matter: &'static Matter<'static>,
    pairing_qr: Option<PairingQr>,
) {
    run_i2c_sensors(
        || I2cDevice::new(i2c_bus),
        || I2cDevice::new(i2c_bus),
        Duration::from_secs(2),
        Duration::from_secs(10),
        |snapshot| {
            clusters.update(&snapshot);
            let pairing_qr = if is_enrolled(matter) {
                None
            } else {
                pairing_qr.clone()
            };
            DISPLAY_SIGNAL.signal(DisplayState {
                temperature: snapshot.temperature,
                humidity: snapshot.humidity,
                lux: snapshot.visible_lux,
                watchdog_reset: DEVICE_STATE.was_reset_by_watchdog.load(Ordering::Relaxed),
                pairing_qr,
            });
        },
    )
    .await;
}

#[embassy_executor::task]
async fn display_task(
    spi_device: DisplaySpiDevice,
    dc: Output<'static>,
    busy: Input<'static>,
    rst: Output<'static>,
) {
    run_display(spi_device, dc, busy, rst, &DISPLAY_SIGNAL).await;
}

struct DisplayPins {
    spi0: Peri<'static, embassy_rp::peripherals::SPI0>,
    rst: Peri<'static, embassy_rp::peripherals::PIN_0>,
    busy: Peri<'static, embassy_rp::peripherals::PIN_1>,
    clk: Peri<'static, embassy_rp::peripherals::PIN_2>,
    mosi: Peri<'static, embassy_rp::peripherals::PIN_3>,
    dc: Peri<'static, embassy_rp::peripherals::PIN_4>,
    cs: Peri<'static, embassy_rp::peripherals::PIN_5>,
    dma_ch2: Peri<'static, DMA_CH2>,
}

fn spawn_display(spawner: Spawner, pins: DisplayPins) {
    let disp_spi = unwrap!(Spi::new_txonly(
        pins.spi0,
        pins.clk,
        pins.mosi,
        pins.dma_ch2,
        Irqs,
        spi::Config::default(),
    ));
    let disp_cs = Output::new(pins.cs, Level::High);
    let disp_spi_device = ExclusiveDevice::new(disp_spi, disp_cs, Delay);
    spawner.spawn(unwrap!(display_task(
        disp_spi_device,
        Output::new(pins.dc, Level::Low),
        Input::new(pins.busy, Pull::Up),
        Output::new(pins.rst, Level::Low),
    )));
}

#[embassy_executor::main]
async fn main(spawner: Spawner) {
    {
        const HEAP_SIZE: usize = 8192;
        static mut HEAP_MEM: [MaybeUninit<u8>; HEAP_SIZE] = [MaybeUninit::uninit(); HEAP_SIZE];
        unsafe { HEAP.init(addr_of_mut!(HEAP_MEM) as usize, HEAP_SIZE) }
    }

    let p = embassy_rp::init(Default::default());

    rtt_target::rtt_init_defmt!(rtt_target::ChannelMode::NoBlockSkip, LOG_RINGBUF_SIZE);
    info!("Starting Chlorophyll Matter firmware...");

    let mut watchdog = Watchdog::new(p.WATCHDOG);
    let was_reset = watchdog
        .reset_reason()
        .is_some_and(|r| r == ResetReason::TimedOut);
    DEVICE_STATE
        .was_reset_by_watchdog
        .store(was_reset, Ordering::Relaxed);
    if was_reset {
        warn!("Watchdog reset detected");
    }
    watchdog.start(Duration::from_secs(8));
    spawner.spawn(unwrap!(watchdog_task(watchdog)));

    let fw: Option<&Aligned<A4, [u8]>> = Some(aligned_bytes!("../cyw43-firmware/43439A0.bin"));
    let clm: Option<&Aligned<A4, [u8]>> = Some(aligned_bytes!("../cyw43-firmware/43439A0_clm.bin"));
    let btfw: Option<&Aligned<A4, [u8]>> = Some(aligned_bytes!("../cyw43-firmware/43439A0_btfw.bin"));
    let nvram: Option<&Aligned<A4, [u8]>> = Some(aligned_bytes!("../cyw43-firmware/nvram_rp2040.bin"));

    let serial_no = embassy_rp::uid::uid_hex();
    info!("Device serial number: {}", serial_no);
    let dev_info: &'static BasicInfoConfig<'static> =
        mk_static!(BasicInfoConfig<'static>, device_info(serial_no));

    let stack: &'static MatterStack<BUMP_SIZE, EmbassyWifiNetwork> =
        mk_static!(MatterStack<BUMP_SIZE, EmbassyWifiNetwork>).init_with(MatterStack::init(
            dev_info,
            rs_matter_embassy::matter::dm::devices::test::TEST_DEV_COMM,
            &rs_matter_embassy::matter::dm::devices::test::TEST_DEV_ATT,
        ));

    let crypto = default_crypto(
        reseeding_csprng(RoscRng, 1000).unwrap(),
        rs_matter_embassy::matter::dm::devices::test::DAC_PRIVKEY,
    );
    let mut weak_rand = crypto.weak_rand().unwrap();

    let clusters: &'static SensorClusters = mk_static!(SensorClusters, SensorClusters::new(&mut weak_rand));

    let root = EmptyHandler.chain(
        |e, _| e == ROOT_ENDPOINT_ID,
        Async(MatterStack::<0, EmbassyWifiNetwork>::root_handler(
            stack.matter(),
            &(),
            &mut weak_rand,
        )),
    );
    let handler = clusters.chain(root, &mut weak_rand);

    let mut scl = p.PIN_15;
    let mut sda = p.PIN_14;
    recover_i2c_bus(&mut scl, &mut sda);
    let mut i2c_cfg = i2c::Config::default();
    i2c_cfg.timeout = Duration::from_millis(200);
    let i2c = i2c::I2c::new_blocking(p.I2C1, scl, sda, i2c_cfg);
    static I2C_BUS: StaticCell<I2c1Bus> = StaticCell::new();
    let i2c_bus = I2C_BUS.init(Mutex::new(RefCell::new(i2c)));

    spawn_display(
        spawner,
        DisplayPins {
            spi0: p.SPI0,
            rst: p.PIN_0,
            busy: p.PIN_1,
            clk: p.PIN_2,
            mosi: p.PIN_3,
            dc: p.PIN_4,
            cs: p.PIN_5,
            dma_ch2: p.DMA_CH2,
        },
    );

    #[cfg(feature = "persist")]
    let mut store = {
        let flash = Flash::<RpBlocking, FLASH_SIZE>::new_blocking(p.FLASH);
        SeqMapKvBlobStore::new(BlockingAsync::new(flash), MATTER_FLASH_START..MATTER_FLASH_END)
    };
    #[cfg(not(feature = "persist"))]
    let mut store = DummyKvBlobStore;

    stack.startup(&crypto, &mut store).await.unwrap();

    let pairing_qr = build_pairing_qr(stack.matter(), DiscoveryCapabilities::BLE);
    if !is_enrolled(stack.matter())
        && let Some(qr) = pairing_qr.clone()
    {
        DISPLAY_SIGNAL.signal(DisplayState {
            temperature: None,
            humidity: None,
            lux: None,
            watchdog_reset: was_reset,
            pairing_qr: Some(qr),
        });
    }

    spawner.spawn(unwrap!(sensor_task(
        i2c_bus,
        clusters,
        stack.matter(),
        pairing_qr
    )));

    let kv = stack.matter().kv(store);

    let matter = pin!(stack.run_wifi(
        EmbassyWifi::new(
            RpWifiRadio::new(
                p.PIN_23, p.PIN_25, p.PIN_24, p.PIN_29, p.DMA_CH0, p.DMA_CH1, p.PIO0, Irqs, fw,
                clm, btfw, nvram,
            ),
            POOL.take(),
            crypto.rand().unwrap(),
            true,
            stack,
        ),
        &crypto,
        (NODE, handler),
        kv,
        (),
    ));

    unwrap!(matter.await);
}
