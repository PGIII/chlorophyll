use aht20_driver::{AHT20, SENSOR_ADDRESS};
use chlorophyll_protocol::{humidity::RelativeHumidity, light::Lux, temperature::Celsius};
use embassy_time::{Delay, Duration, Timer};
use embedded_hal::i2c::I2c;
use tsl2591_eh_driver::{Driver as Tsl2591Driver, Error as TslError};

use crate::{log, state::SensorSnapshot};

/// Counts-per-lux for the TSL2591 at its default 200ms integration / MED (25x) gain:
/// `(integration_ms * gain) / 408`, matching `tsl2591_eh_driver::calculate_lux`'s internal `cpl`.
const TSL2591_COUNTS_PER_LUX: f32 = (200.0 * 25.0) / 408.0;

#[must_use]
pub fn visible_counts_to_lux(counts: f32) -> f32 {
    counts / TSL2591_COUNTS_PER_LUX
}

fn init_tsl2591<I: I2c>(i2c: I) -> Option<Tsl2591Driver<I>> {
    let Ok(mut drv) = Tsl2591Driver::new(i2c) else {
        log::warn!("TSL2591 init failed; continuing without light sensor");
        return None;
    };
    if drv.enable().is_err() {
        log::warn!("TSL2591 enable failed; continuing without light sensor");
        return None;
    }
    log::info!("TSL2591 initialized");
    Some(drv)
}

/// Polls AHT20 and TSL2591 on `poll_interval`, degrading gracefully if either sensor is absent.
pub async fn run_i2c_sensors<I1, I2, F>(
    aht_i2c: I1,
    tsl_i2c: I2,
    poll_interval: Duration,
    mut on_reading: F,
) where
    I1: I2c,
    I2: I2c,
    F: FnMut(SensorSnapshot),
{
    let mut delay = Delay;
    let mut aht_uninit = AHT20::new(aht_i2c, SENSOR_ADDRESS);
    let mut aht20 = if let Ok(dev) = aht_uninit.init(&mut delay) {
        log::info!("AHT20 initialized");
        Some(dev)
    } else {
        log::warn!("AHT20 init failed; continuing without temperature/humidity sensor");
        None
    };
    let mut tsl2591 = init_tsl2591(tsl_i2c);

    loop {
        let mut snapshot = SensorSnapshot::default();

        if let Some(sensor) = aht20.as_mut() {
            if let Ok(measure) = sensor.measure(&mut delay) {
                snapshot.temperature = Some(Celsius::new(measure.temperature));
                snapshot.humidity = Some(RelativeHumidity::new(measure.humidity));
            } else {
                log::warn!("AHT20 measurement failed");
            }
        }

        if let Some(sensor) = tsl2591.as_mut() {
            match sensor.get_channel_data() {
                Err(_) => log::warn!("TSL2591 I2C error reading channel data"),
                Ok((ch0, ch1)) => {
                    let visible = f32::from(ch0.saturating_sub(ch1));
                    snapshot.visible_lux = Some(Lux::new(visible_counts_to_lux(visible)));

                    match sensor.calculate_lux(ch0, ch1) {
                        Ok(lux) => snapshot.lux = Some(Lux::new(lux)),
                        Err(TslError::SignalOverflow()) => {
                            log::warn!("TSL2591 saturated (signal overflow)");
                        }
                        Err(TslError::InfraredOverflow()) => {
                            log::warn!("TSL2591 infrared overflow");
                        }
                        Err(TslError::IdMismatch(id)) => {
                            log::warn!("TSL2591 ID mismatch: {}", id);
                        }
                        Err(TslError::I2cError(_)) => {
                            log::warn!("TSL2591 I2C error during lux calculation");
                        }
                    }
                }
            }
        }

        on_reading(snapshot);
        Timer::after(poll_interval).await;
    }
}
