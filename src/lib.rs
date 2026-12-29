//! Syncly plays what the computer is playing on several Bluetooth speakers at once, in sync, even
//! when the speakers are different brands.

pub mod audio;
pub mod beat;
pub mod calibrate;
pub mod capture;
pub mod clock;
pub mod config;
pub mod engine;
#[cfg(feature = "keep")]
mod keep;
pub mod listen;
pub mod live;
pub mod only_copy;
pub mod pace;
pub mod renderer;
pub mod resample;
pub mod ring;
pub mod signal;
#[cfg(test)]
mod sim;
pub mod ui;
