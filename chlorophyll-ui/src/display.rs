use chlorophyll_protocol::{humidity::RelativeHumidity, light::Lux, temperature::Celsius};
use heapless::String as HeaplessString;

pub const MAX_QR_SIZE: usize = 37;
const MAX_QR_BYTES: usize = (MAX_QR_SIZE * MAX_QR_SIZE).div_ceil(8);

/// Pre-rendered monochrome QR module bitmap paired with its manual setup code.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PairingQr {
    size: u8,
    modules: [u8; MAX_QR_BYTES],
    pairing_code: HeaplessString<16>,
}

impl PairingQr {
    /// Packs `size x size` QR modules (`true` = dark) and manual pairing code for display.
    #[must_use]
    pub fn from_modules(
        size: u8,
        pairing_code: &str,
        mut module_at: impl FnMut(u8, u8) -> bool,
    ) -> Option<Self> {
        let dim = usize::from(size);
        if size == 0 || dim > MAX_QR_SIZE {
            return None;
        }
        let mut code = HeaplessString::new();
        code.push_str(pairing_code).ok()?;

        let mut modules = [0u8; MAX_QR_BYTES];
        for y in 0..size {
            for x in 0..size {
                if module_at(x, y) {
                    let idx = usize::from(y) * dim + usize::from(x);
                    modules[idx / 8] |= 1 << (idx % 8);
                }
            }
        }

        Some(Self {
            size,
            modules,
            pairing_code: code,
        })
    }

    #[must_use]
    pub const fn size(&self) -> u8 {
        self.size
    }

    #[must_use]
    pub fn pairing_code(&self) -> &str {
        self.pairing_code.as_str()
    }

    #[must_use]
    pub fn module(&self, x: u8, y: u8) -> bool {
        if x >= self.size || y >= self.size {
            return false;
        }
        let idx = usize::from(y) * usize::from(self.size) + usize::from(x);
        (self.modules[idx / 8] & (1 << (idx % 8))) != 0
    }
}

/// Pre-averaged sensor values for one display frame.
pub struct DisplayState {
    pub temperature: Option<Celsius>,
    pub humidity: Option<RelativeHumidity>,
    pub lux: Option<Lux>,
    /// Set to `true` when the device detected it was previously reset by the watchdog.
    pub watchdog_reset: bool,
    pub pairing_qr: Option<PairingQr>,
}

/// Trait implemented by every concrete display type.
///
/// A `SensorDisplay` knows how to render a [`DisplayState`] onto its own
/// hardware or buffer.  Different implementations can vary in resolution,
/// color depth, or layout while sharing the same `DisplayState` input.
pub trait SensorDisplay {
    type Error;
    /// Renders `state` onto the display target.
    ///
    /// # Errors
    /// Returns the underlying draw-target error if rendering fails.
    fn render(&mut self, state: &DisplayState) -> Result<(), Self::Error>;
}
