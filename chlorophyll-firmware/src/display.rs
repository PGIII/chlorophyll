use chlorophyll_ui::display::SensorDisplay;
use chlorophyll_ui::displays::binary_250x122::Display250x122Binary;
use embassy_time::Delay;
use embedded_hal::digital::{InputPin, OutputPin};
use embedded_hal_async::spi::SpiDevice;
use ssd1680::driver::Ssd1680Async;
use ssd1680::graphics::{Display, Display2in13, DisplayRotation};

use crate::{log, state::DisplaySignal};

const WHITE_FRAME: [u8; (ssd1680::WIDTH as usize).div_ceil(8) * ssd1680::HEIGHT as usize] =
    [0xFF; (ssd1680::WIDTH as usize).div_ceil(8) * ssd1680::HEIGHT as usize];

pub async fn run_display<SPI, DC, BSY, RST>(
    spi_device: SPI,
    dc: DC,
    busy: BSY,
    rst: RST,
    signal: &'static DisplaySignal,
) where
    SPI: SpiDevice,
    DC: OutputPin,
    BSY: InputPin,
    RST: OutputPin,
{
    let mut delay = Delay;
    let Ok(mut ssd1680) = Ssd1680Async::new(spi_device, busy, dc, rst, &mut delay).await else {
        log::warn!("SSD1680 init failed; display task exiting");
        return;
    };
    log::info!("SSD1680 initialized");

    let mut display = Display250x122Binary::new(Display2in13::bw());
    display.inner.set_rotation(DisplayRotation::Rotate270);

    let mut last_had_qr: Option<bool> = None;

    loop {
        let state = signal.wait().await;
        if display.render(&state).is_err() {
            log::warn!("Display render failed");
            continue;
        }
        let has_qr = state.pairing_qr.is_some();
        if last_had_qr != Some(has_qr) {
            // Seed both BW and RED RAMs white so the partial-LUT frame drives the transition.
            if ssd1680.full_refresh(&WHITE_FRAME, &mut delay).await.is_err()
                || ssd1680
                    .display_frame(display.inner.buffer(), &mut delay)
                    .await
                    .is_err()
            {
                log::warn!("SSD1680 refresh failed");
            } else {
                last_had_qr = Some(has_qr);
                log::info!("Display mode updated (has_qr={})", has_qr);
            }
        } else if ssd1680
            .display_frame(display.inner.buffer(), &mut delay)
            .await
            .is_err()
        {
            log::warn!("SSD1680 refresh failed");
        }
    }
}
