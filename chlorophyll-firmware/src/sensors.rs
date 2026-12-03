use core::cell::RefCell;

use aht20_driver::{AHT20, Error as AhtError, SENSOR_ADDRESS};
use chlorophyll_protocol::{humidity::RelativeHumidity, light::Lux, temperature::Celsius};
use embassy_futures::join::join;
use embassy_time::{Delay, Duration, Timer};
use embedded_hal::i2c::I2c;
use tsl2591_eh_driver::{Driver as Tsl2591Driver, Error as TslError};

use crate::{log, state::SensorSnapshot};

/// Counts-per-lux for the TSL2591 at its default 200ms integration / MED (25x) gain:
/// `(integration_ms * gain) / 408`, matching `tsl2591_eh_driver::calculate_lux`'s internal `cpl`.
const TSL2591_COUNTS_PER_LUX: f32 = (200.0 * 25.0) / 408.0;
const MAX_CONSECUTIVE_ERRORS: u8 = 3;

#[must_use]
pub fn visible_counts_to_lux(counts: f32) -> f32 {
    counts / TSL2591_COUNTS_PER_LUX
}

fn init_tsl2591<I: I2c>(i2c: I, logged_err: &mut bool) -> Option<Tsl2591Driver<I>> {
    let drv = match Tsl2591Driver::new(i2c) {
        Ok(drv) => drv,
        Err(TslError::IdMismatch(id)) => {
            if !*logged_err {
                log::warn!("TSL2591 init failed: unexpected chip ID {}", id);
                *logged_err = true;
            }
            return None;
        }
        Err(_) => {
            if !*logged_err {
                log::warn!("TSL2591 init failed: I2C error");
                *logged_err = true;
            }
            return None;
        }
    };
    let mut drv = drv;
    if drv.enable().is_err() {
        if !*logged_err {
            log::warn!("TSL2591 enable failed: I2C error");
            *logged_err = true;
        }
        return None;
    }
    *logged_err = false;
    log::info!("TSL2591 initialized");
    Some(drv)
}

async fn run_aht20<I, M, P>(
    mut make_i2c: M,
    poll_interval: Duration,
    retry_interval: Duration,
    publish: &P,
) where
    I: I2c,
    M: FnMut() -> I,
    P: Fn(&mut dyn FnMut(&mut SensorSnapshot)),
{
    let mut delay = Delay;
    let mut logged_init_err = false;

    loop {
        let mut aht_uninit = AHT20::new(make_i2c(), SENSOR_ADDRESS);
        match aht_uninit.init(&mut delay) {
            Ok(mut sensor) => {
                logged_init_err = false;
                log::info!("AHT20 initialized");
                let mut consecutive_errors = 0u8;
                let mut logged_first = false;

                loop {
                    if let Ok(measure) = sensor.measure(&mut delay) {
                        consecutive_errors = 0;
                        if !logged_first {
                            log::info!(
                                "AHT20 first reading: {} C, {} %",
                                measure.temperature,
                                measure.humidity
                            );
                            logged_first = true;
                        }
                        publish(&mut |snapshot| {
                            snapshot.temperature = Some(Celsius::new(measure.temperature));
                            snapshot.humidity = Some(RelativeHumidity::new(measure.humidity));
                        });
                    } else {
                        consecutive_errors = consecutive_errors.saturating_add(1);
                        log::warn!("AHT20 measurement failed");
                        if consecutive_errors >= MAX_CONSECUTIVE_ERRORS {
                            publish(&mut |snapshot| {
                                snapshot.temperature = None;
                                snapshot.humidity = None;
                            });
                            log::warn!("AHT20 repeated failures; retrying init");
                            Timer::after(retry_interval).await;
                            break;
                        }
                    }
                    Timer::after(poll_interval).await;
                }
            }
            Err(err) => {
                if !logged_init_err {
                    match err {
                        AhtError::I2c(_) => log::warn!("AHT20 init failed: I2C error"),
                        AhtError::InvalidCrc => log::warn!("AHT20 init failed: invalid CRC"),
                        AhtError::UnexpectedBusy => log::warn!("AHT20 init failed: unexpected busy"),
                        AhtError::Internal => log::warn!("AHT20 init failed: internal error"),
                    }
                    logged_init_err = true;
                }
                Timer::after(retry_interval).await;
            }
        }
    }
}

async fn run_tsl2591<I, M, P>(
    mut make_i2c: M,
    poll_interval: Duration,
    retry_interval: Duration,
    publish: &P,
) where
    I: I2c,
    M: FnMut() -> I,
    P: Fn(&mut dyn FnMut(&mut SensorSnapshot)),
{
    let mut logged_init_err = false;

    loop {
        let Some(mut sensor) = init_tsl2591(make_i2c(), &mut logged_init_err) else {
            Timer::after(retry_interval).await;
            continue;
        };

        let mut consecutive_errors = 0u8;
        let mut logged_first = false;

        loop {
            if let Ok((ch0, ch1)) = sensor.get_channel_data() {
                consecutive_errors = 0;
                let visible = f32::from(ch0.saturating_sub(ch1));
                let vis_lux = visible_counts_to_lux(visible);
                if !logged_first {
                    log::info!(
                        "TSL2591 first reading: ch0={}, ch1={}, vis_lux={}",
                        ch0,
                        ch1,
                        vis_lux
                    );
                    logged_first = true;
                }

                let full_lux = match sensor.calculate_lux(ch0, ch1) {
                    Ok(lux) => Some(Lux::new(lux)),
                    Err(TslError::SignalOverflow()) => {
                        log::warn!("TSL2591 saturated (signal overflow)");
                        None
                    }
                    Err(TslError::InfraredOverflow()) => {
                        log::warn!("TSL2591 infrared overflow");
                        None
                    }
                    Err(TslError::IdMismatch(id)) => {
                        log::warn!("TSL2591 ID mismatch: {}", id);
                        None
                    }
                    Err(TslError::I2cError(_)) => {
                        log::warn!("TSL2591 I2C error during lux calculation");
                        None
                    }
                };

                publish(&mut |snapshot| {
                    snapshot.visible_lux = Some(Lux::new(vis_lux));
                    snapshot.lux = full_lux;
                });
            } else {
                consecutive_errors = consecutive_errors.saturating_add(1);
                log::warn!("TSL2591 I2C error reading channel data");
                if consecutive_errors >= MAX_CONSECUTIVE_ERRORS {
                    publish(&mut |snapshot| {
                        snapshot.lux = None;
                        snapshot.visible_lux = None;
                    });
                    log::warn!("TSL2591 repeated failures; retrying init");
                    Timer::after(retry_interval).await;
                    break;
                }
            }
            Timer::after(poll_interval).await;
        }
    }
}

/// Polls AHT20 and TSL2591 concurrently on `poll_interval`, retrying init on failure every `retry_interval`.
pub async fn run_i2c_sensors<I1, I2, M1, M2, F>(
    make_aht_i2c: M1,
    make_tsl_i2c: M2,
    poll_interval: Duration,
    retry_interval: Duration,
    on_reading: F,
) where
    I1: I2c,
    I2: I2c,
    M1: FnMut() -> I1,
    M2: FnMut() -> I2,
    F: FnMut(SensorSnapshot),
{
    let shared = RefCell::new((SensorSnapshot::default(), on_reading));
    let publish = |update: &mut dyn FnMut(&mut SensorSnapshot)| {
        let mut guard = shared.borrow_mut();
        update(&mut guard.0);
        let snap = guard.0;
        (guard.1)(snap);
    };

    join(
        run_aht20(make_aht_i2c, poll_interval, retry_interval, &publish),
        run_tsl2591(make_tsl_i2c, poll_interval, retry_interval, &publish),
    )
    .await;
}
