#![no_std]
#![warn(clippy::pedantic)]

#[cfg(feature = "defmt")]
pub(crate) mod log {
    pub use defmt::{info, warn};
}

#[cfg(not(feature = "defmt"))]
pub(crate) mod log {
    macro_rules! info {
        ($fmt:literal $(, $arg:expr)* $(,)?) => {{
            $(let _ = &$arg;)*
        }};
    }
    macro_rules! log_warn {
        ($fmt:literal $(, $arg:expr)* $(,)?) => {{
            $(let _ = &$arg;)*
        }};
    }
    pub(crate) use info;
    pub(crate) use log_warn as warn;
}

pub mod display;
pub mod matter;
pub mod sensors;
pub mod state;
