use core::sync::atomic::AtomicBool;

use chlorophyll_protocol::{humidity::RelativeHumidity, light::Lux, temperature::Celsius};
use chlorophyll_ui::display::DisplayState;
use embassy_sync::{blocking_mutex::raw::CriticalSectionRawMutex, signal::Signal};

pub type DisplaySignal = Signal<CriticalSectionRawMutex, DisplayState>;

#[derive(Debug, Default)]
pub struct DeviceState {
    pub was_reset_by_watchdog: AtomicBool,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SensorSnapshot {
    pub temperature: Option<Celsius>,
    pub humidity: Option<RelativeHumidity>,
    pub lux: Option<Lux>,
    /// Visible-spectrum lux approximation (`full - infrared`) for the e-ink display.
    pub visible_lux: Option<Lux>,
}
