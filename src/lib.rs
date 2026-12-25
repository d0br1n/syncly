//! Syncly plays what the computer is playing on several Bluetooth speakers at once, in sync, even
//! when the speakers are different brands.

pub mod calibrate;
pub mod capture;
pub mod clock;
pub mod config;
pub mod devices;
pub mod renderer;
pub mod resample;
pub mod ring;
#[cfg(test)]
mod sim;
pub mod streams;
