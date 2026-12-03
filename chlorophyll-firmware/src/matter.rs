use core::sync::atomic::{AtomicI16, AtomicU16, Ordering};

use chlorophyll_protocol::{
    humidity::RelativeHumidity,
    light::{Light as _, Lux},
    temperature::{Celsius, Temperature as _},
};
use chlorophyll_ui::display::PairingQr;
use embassy_sync::{blocking_mutex::raw::CriticalSectionRawMutex, signal::Signal};
use rs_matter::{
    Matter, clusters,
    crypto::Rng,
    devices,
    dm::{
        Async, AsyncHandler, ChainedHandler, Cluster, Dataver, Endpoint, HandlerContext, Node,
        ReadContext,
        clusters::{
            decl::{
                illuminance_measurement, relative_humidity_measurement, temperature_measurement,
            },
            desc::{self, ClusterHandler as _},
        },
        devices::{
            DEV_TYPE_HUMIDITY_SENSOR, DEV_TYPE_LIGHT_SENSOR, DEV_TYPE_TEMPERATURE_SENSOR,
            test::TEST_DEV_DET,
        },
    },
    error::Error,
    pairing::{
        BasicCommData,
        qr::{CommFlowType, NoOptionalData, Qr, QrPayload, no_optional_data},
    },
    tlv::Nullable,
    with,
};

pub use rs_matter::dm::clusters::basic_info::BasicInfoConfig;
pub use rs_matter::pairing::DiscoveryCapabilities;

use crate::state::SensorSnapshot;

pub const TEMP_ENDPOINT_ID: u16 = 1;
pub const HUMIDITY_ENDPOINT_ID: u16 = 2;
pub const LIGHT_ENDPOINT_ID: u16 = 3;
pub const ENDPOINTS_LEN: usize = 4;

const TEMP_MIN: i16 = -4000;
const TEMP_MAX: i16 = 8500;
const TEMP_DEADBAND: u16 = 10;

const HUMIDITY_MIN: u16 = 0;
const HUMIDITY_MAX: u16 = 10000;
const HUMIDITY_DEADBAND: u16 = 50;

const LUX_MIN: u16 = 1;
const LUX_MAX: u16 = 50001;
const LUX_DEADBAND: u16 = 200;

pub const DEVICE_INFO: BasicInfoConfig<'static> = BasicInfoConfig {
    vendor_name: "Chlorophyll",
    product_name: "Chlorophyll Sensor",
    product_label: "Chlorophyll",
    device_name: "Chlorophyll Sensor",
    hw_ver: 1,
    hw_ver_str: "1.0",
    sw_ver: 1,
    sw_ver_str: "0.1.0",
    ..TEST_DEV_DET
};

#[must_use]
pub const fn device_info(serial_no: &'static str) -> BasicInfoConfig<'static> {
    BasicInfoConfig {
        serial_no,
        ..DEVICE_INFO
    }
}

#[must_use]
pub const fn sensor_endpoints(root_endpoint: Endpoint<'static>) -> [Endpoint<'static>; ENDPOINTS_LEN] {
    [
        root_endpoint,
        Endpoint::new(
            TEMP_ENDPOINT_ID,
            devices!(DEV_TYPE_TEMPERATURE_SENSOR),
            clusters!(
                desc::DescHandler::CLUSTER,
                <TemperatureHandler as temperature_measurement::ClusterHandler>::CLUSTER
            ),
        ),
        Endpoint::new(
            HUMIDITY_ENDPOINT_ID,
            devices!(DEV_TYPE_HUMIDITY_SENSOR),
            clusters!(
                desc::DescHandler::CLUSTER,
                <HumidityHandler as relative_humidity_measurement::ClusterHandler>::CLUSTER
            ),
        ),
        Endpoint::new(
            LIGHT_ENDPOINT_ID,
            devices!(DEV_TYPE_LIGHT_SENSOR),
            clusters!(
                desc::DescHandler::CLUSTER,
                <IlluminanceHandler as illuminance_measurement::ClusterHandler>::CLUSTER
            ),
        ),
    ]
}

#[must_use]
pub const fn sensor_node(endpoints: &'static [Endpoint<'static>; ENDPOINTS_LEN]) -> Node<'static> {
    Node { endpoints }
}

#[must_use]
pub fn is_enrolled(matter: &Matter<'_>) -> bool {
    // `has_fabrics()` flips on `AddNOC` before `CommissioningComplete`, while
    // `is_open_on_all_transports()` stays true only during initial commissioning
    // (and not during later admin-opened multi-admin windows).
    matter.has_fabrics() && !matter.comm_window_state().is_open_on_all_transports()
}

#[must_use]
pub fn encode_pairing_qr(
    dev_det: &BasicInfoConfig<'_>,
    comm_data: &BasicCommData,
    disc_caps: DiscoveryCapabilities,
) -> Option<PairingQr> {
    let payload = QrPayload::new(
        disc_caps,
        CommFlowType::Standard,
        comm_data.clone(),
        dev_det.vid,
        dev_det.pid,
        dev_det.serial_no,
        no_optional_data as NoOptionalData,
    );
    let mut text_buf = [0u8; 128];
    let (text, _) = payload.as_str(&mut text_buf).ok()?;
    let mut tmp_buf = [0u8; 256];
    let mut out_buf = [0u8; 256];
    let qr = Qr::compute(text, &mut tmp_buf, &mut out_buf).ok()?;
    let size = u8::try_from(qr.size()).ok()?;
    let pairing_code = comm_data.compute_pretty_pairing_code();
    PairingQr::from_modules(size, pairing_code.as_str(), |x, y| {
        qr.get_module(i32::from(x), i32::from(y))
    })
}

#[must_use]
pub fn build_pairing_qr(
    matter: &Matter<'_>,
    disc_caps: DiscoveryCapabilities,
) -> Option<PairingQr> {
    let comm_data = matter.dev_comm().passcode()?;
    encode_pairing_qr(matter.dev_det(), comm_data, disc_caps)
}

#[must_use]
#[allow(clippy::cast_possible_truncation)]
pub fn celsius_to_matter(c: f32) -> i16 {
    if !c.is_finite() {
        return 0;
    }
    libm::roundf((c * 100.0).clamp(f32::from(TEMP_MIN), f32::from(TEMP_MAX))) as i16
}

#[must_use]
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
pub fn humidity_to_matter(rh: f32) -> u16 {
    if !rh.is_finite() {
        return 0;
    }
    libm::roundf((rh * 100.0).clamp(f32::from(HUMIDITY_MIN), f32::from(HUMIDITY_MAX))) as u16
}

#[must_use]
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
pub fn lux_to_matter(lux: f32) -> u16 {
    if !lux.is_finite() || lux <= 0.0 {
        return 0;
    }
    libm::roundf(10_000.0 * libm::log10f(lux) + 1.0).clamp(1.0, 65_534.0) as u16
}

async fn run_notify_loop(
    changed: &Signal<CriticalSectionRawMutex, ()>,
    dataver: &Dataver,
    endpoint_id: u16,
    cluster_id: u32,
    attr_id: u32,
    ctx: impl HandlerContext,
) -> Result<(), Error> {
    loop {
        changed.wait().await;
        dataver.changed();
        ctx.notify_attr_changed(endpoint_id, cluster_id, attr_id);
    }
}

pub struct TemperatureHandler {
    dataver: Dataver,
    endpoint_id: u16,
    value: AtomicI16,
    changed: Signal<CriticalSectionRawMutex, ()>,
}

impl TemperatureHandler {
    #[must_use]
    pub const fn new(dataver: Dataver, endpoint_id: u16) -> Self {
        Self {
            dataver,
            endpoint_id,
            value: AtomicI16::new(i16::MIN),
            changed: Signal::new(),
        }
    }

    pub fn update(&self, c: Celsius) {
        let next = celsius_to_matter(c.get_as_c());
        let prev = self.value.load(Ordering::Relaxed);
        if prev == i16::MIN || prev.abs_diff(next) >= TEMP_DEADBAND {
            self.value.store(next, Ordering::Relaxed);
            self.changed.signal(());
        }
    }
}

impl temperature_measurement::ClusterHandler for TemperatureHandler {
    const CLUSTER: Cluster<'static> = temperature_measurement::FULL_CLUSTER
        .with_attrs(with!(required))
        .with_cmds(with!());

    fn dataver(&self) -> u32 {
        self.dataver.get()
    }

    fn dataver_changed(&self) {
        self.dataver.changed();
    }

    async fn run(&self, ctx: impl HandlerContext) -> Result<(), Error> {
        run_notify_loop(
            &self.changed,
            &self.dataver,
            self.endpoint_id,
            Self::CLUSTER.id,
            temperature_measurement::AttributeId::MeasuredValue as _,
            ctx,
        )
        .await
    }

    fn measured_value(&self, _ctx: impl ReadContext) -> Result<Nullable<i16>, Error> {
        let v = self.value.load(Ordering::Relaxed);
        Ok(if v == i16::MIN {
            Nullable::none()
        } else {
            Nullable::some(v)
        })
    }

    fn min_measured_value(&self, _ctx: impl ReadContext) -> Result<Nullable<i16>, Error> {
        Ok(Nullable::some(TEMP_MIN))
    }

    fn max_measured_value(&self, _ctx: impl ReadContext) -> Result<Nullable<i16>, Error> {
        Ok(Nullable::some(TEMP_MAX))
    }
}

pub struct HumidityHandler {
    dataver: Dataver,
    endpoint_id: u16,
    value: AtomicU16,
    changed: Signal<CriticalSectionRawMutex, ()>,
}

impl HumidityHandler {
    #[must_use]
    pub const fn new(dataver: Dataver, endpoint_id: u16) -> Self {
        Self {
            dataver,
            endpoint_id,
            value: AtomicU16::new(u16::MAX),
            changed: Signal::new(),
        }
    }

    pub fn update(&self, rh: RelativeHumidity) {
        let next = humidity_to_matter(rh.percent());
        let prev = self.value.load(Ordering::Relaxed);
        if prev == u16::MAX || prev.abs_diff(next) >= HUMIDITY_DEADBAND {
            self.value.store(next, Ordering::Relaxed);
            self.changed.signal(());
        }
    }
}

impl relative_humidity_measurement::ClusterHandler for HumidityHandler {
    const CLUSTER: Cluster<'static> = relative_humidity_measurement::FULL_CLUSTER
        .with_attrs(with!(required))
        .with_cmds(with!());

    fn dataver(&self) -> u32 {
        self.dataver.get()
    }

    fn dataver_changed(&self) {
        self.dataver.changed();
    }

    async fn run(&self, ctx: impl HandlerContext) -> Result<(), Error> {
        run_notify_loop(
            &self.changed,
            &self.dataver,
            self.endpoint_id,
            Self::CLUSTER.id,
            relative_humidity_measurement::AttributeId::MeasuredValue as _,
            ctx,
        )
        .await
    }

    fn measured_value(&self, _ctx: impl ReadContext) -> Result<Nullable<u16>, Error> {
        let v = self.value.load(Ordering::Relaxed);
        Ok(if v == u16::MAX {
            Nullable::none()
        } else {
            Nullable::some(v)
        })
    }

    fn min_measured_value(&self, _ctx: impl ReadContext) -> Result<Nullable<u16>, Error> {
        Ok(Nullable::some(HUMIDITY_MIN))
    }

    fn max_measured_value(&self, _ctx: impl ReadContext) -> Result<Nullable<u16>, Error> {
        Ok(Nullable::some(HUMIDITY_MAX))
    }
}

pub struct IlluminanceHandler {
    dataver: Dataver,
    endpoint_id: u16,
    value: AtomicU16,
    changed: Signal<CriticalSectionRawMutex, ()>,
}

impl IlluminanceHandler {
    #[must_use]
    pub const fn new(dataver: Dataver, endpoint_id: u16) -> Self {
        Self {
            dataver,
            endpoint_id,
            value: AtomicU16::new(u16::MAX),
            changed: Signal::new(),
        }
    }

    pub fn update(&self, lux: Lux) {
        let next = lux_to_matter(lux.get_as_lux());
        let prev = self.value.load(Ordering::Relaxed);
        if prev == u16::MAX || prev.abs_diff(next) >= LUX_DEADBAND {
            self.value.store(next, Ordering::Relaxed);
            self.changed.signal(());
        }
    }
}

impl illuminance_measurement::ClusterHandler for IlluminanceHandler {
    const CLUSTER: Cluster<'static> = illuminance_measurement::FULL_CLUSTER
        .with_attrs(with!(required))
        .with_cmds(with!());

    fn dataver(&self) -> u32 {
        self.dataver.get()
    }

    fn dataver_changed(&self) {
        self.dataver.changed();
    }

    async fn run(&self, ctx: impl HandlerContext) -> Result<(), Error> {
        run_notify_loop(
            &self.changed,
            &self.dataver,
            self.endpoint_id,
            Self::CLUSTER.id,
            illuminance_measurement::AttributeId::MeasuredValue as _,
            ctx,
        )
        .await
    }

    fn measured_value(&self, _ctx: impl ReadContext) -> Result<Nullable<u16>, Error> {
        let v = self.value.load(Ordering::Relaxed);
        Ok(if v == u16::MAX {
            Nullable::none()
        } else {
            Nullable::some(v)
        })
    }

    fn min_measured_value(&self, _ctx: impl ReadContext) -> Result<Nullable<u16>, Error> {
        Ok(Nullable::some(LUX_MIN))
    }

    fn max_measured_value(&self, _ctx: impl ReadContext) -> Result<Nullable<u16>, Error> {
        Ok(Nullable::some(LUX_MAX))
    }
}

pub struct SensorClusters {
    pub temp: TemperatureHandler,
    pub humidity: HumidityHandler,
    pub illuminance: IlluminanceHandler,
}

impl SensorClusters {
    pub fn new<R: Rng>(rand: &mut R) -> Self {
        Self {
            temp: TemperatureHandler::new(Dataver::new_rand(rand), TEMP_ENDPOINT_ID),
            humidity: HumidityHandler::new(Dataver::new_rand(rand), HUMIDITY_ENDPOINT_ID),
            illuminance: IlluminanceHandler::new(Dataver::new_rand(rand), LIGHT_ENDPOINT_ID),
        }
    }

    pub fn update(&self, snapshot: &SensorSnapshot) {
        if let Some(temp) = snapshot.temperature {
            self.temp.update(temp);
        }
        if let Some(rh) = snapshot.humidity {
            self.humidity.update(rh);
        }
        if let Some(lux) = snapshot.lux {
            self.illuminance.update(lux);
        }
    }

    pub fn chain<'a, H, R>(&'a self, handler: H, rand: &mut R) -> impl AsyncHandler + 'a
    where
        H: AsyncHandler + 'a,
        R: Rng,
    {
        let h = ChainedHandler::new(
            |e, c| {
                e == TEMP_ENDPOINT_ID
                    && c == <TemperatureHandler as temperature_measurement::ClusterHandler>::CLUSTER.id
            },
            Async(temperature_measurement::HandlerAdaptor(&self.temp)),
            handler,
        );
        let h = ChainedHandler::new(
            |e, c| e == TEMP_ENDPOINT_ID && c == desc::DescHandler::CLUSTER.id,
            Async(desc::DescHandler::new(Dataver::new_rand(rand)).adapt()),
            h,
        );
        let h = ChainedHandler::new(
            |e, c| {
                e == HUMIDITY_ENDPOINT_ID
                    && c == <HumidityHandler as relative_humidity_measurement::ClusterHandler>::CLUSTER.id
            },
            Async(relative_humidity_measurement::HandlerAdaptor(&self.humidity)),
            h,
        );
        let h = ChainedHandler::new(
            |e, c| e == HUMIDITY_ENDPOINT_ID && c == desc::DescHandler::CLUSTER.id,
            Async(desc::DescHandler::new(Dataver::new_rand(rand)).adapt()),
            h,
        );
        let h = ChainedHandler::new(
            |e, c| {
                e == LIGHT_ENDPOINT_ID
                    && c == <IlluminanceHandler as illuminance_measurement::ClusterHandler>::CLUSTER.id
            },
            Async(illuminance_measurement::HandlerAdaptor(&self.illuminance)),
            h,
        );
        ChainedHandler::new(
            |e, c| e == LIGHT_ENDPOINT_ID && c == desc::DescHandler::CLUSTER.id,
            Async(desc::DescHandler::new(Dataver::new_rand(rand)).adapt()),
            h,
        )
    }
}

#[cfg(test)]
mod tests {
    use rs_matter::dm::devices::test::TEST_DEV_COMM;

    use super::*;

    #[test]
    fn encodes_standard_matter_pairing_qr() {
        let dev_comm = TEST_DEV_COMM;
        let comm_data = dev_comm.passcode().unwrap();
        let qr = encode_pairing_qr(&DEVICE_INFO, comm_data, DiscoveryCapabilities::BLE).unwrap();

        assert_eq!(qr.size(), 29);
        assert_eq!(qr.pairing_code(), "3497-011-2332");
        assert!(qr.module(0, 0));
        assert!(qr.module(6, 0));
        assert!(!qr.module(1, 1));
        assert!(qr.module(2, 2));
        assert!(!qr.module(7, 0));
    }

    #[test]
    fn custom_serial_number_encodes_pairing_qr() {
        let info = device_info("0123456789ABCDEF");
        assert_eq!(info.serial_no, "0123456789ABCDEF");
        let dev_comm = TEST_DEV_COMM;
        let comm_data = dev_comm.passcode().unwrap();
        let qr = encode_pairing_qr(&info, comm_data, DiscoveryCapabilities::BLE).unwrap();
        assert_eq!(qr.size(), 29);
    }

    #[test]
    fn converts_celsius_to_matter() {
        assert_eq!(celsius_to_matter(23.45), 2345);
        assert_eq!(celsius_to_matter(-12.346), -1235);
        assert_eq!(celsius_to_matter(-100.0), -4000);
        assert_eq!(celsius_to_matter(120.0), 8500);
        assert_eq!(celsius_to_matter(f32::NAN), 0);
    }

    #[test]
    fn converts_humidity_to_matter() {
        assert_eq!(humidity_to_matter(50.25), 5025);
        assert_eq!(humidity_to_matter(-5.0), 0);
        assert_eq!(humidity_to_matter(150.0), 10000);
        assert_eq!(humidity_to_matter(f32::INFINITY), 0);
    }

    #[test]
    fn converts_lux_to_matter() {
        assert_eq!(lux_to_matter(0.0), 0);
        assert_eq!(lux_to_matter(-1.0), 0);
        assert_eq!(lux_to_matter(1.0), 1);
        assert_eq!(lux_to_matter(10.0), 10_001);
        assert_eq!(lux_to_matter(100.0), 20_001);
        assert_eq!(lux_to_matter(1000.0), 30_001);
    }
}
