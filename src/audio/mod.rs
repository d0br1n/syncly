//! Speakers and microphones, on each system's own terms.
//!
//! Both platforms offer the same things: `System` lists devices, `play` and `record` run a stream
//! for as long as the returned `Stream` is kept. Samples are always interleaved `f32`.

#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod platform;
#[cfg(target_os = "macos")]
#[path = "macos.rs"]
mod platform;

#[cfg(target_os = "linux")]
pub mod pactl;

#[cfg(target_os = "linux")]
pub use platform::streams_elsewhere;
pub use platform::{Stream, System, play, record};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    /// Stays the same when a device is reconnected.
    pub id: String,
    pub name: String,
    pub bluetooth: bool,
}

/// Fills a block of stereo samples, given the time (see `clock::now`) its first frame is heard.
pub type Render = Box<dyn FnMut(&mut [f32], f64) + Send>;

/// Receives a recorded block and its number of channels.
pub type Receive = Box<dyn FnMut(&[f32], usize) + Send>;

/// The more likely choices first, then by name.
fn in_order(mut devices: Vec<Device>, likely: impl Fn(&Device) -> bool) -> Vec<Device> {
    devices.sort_by_key(|d| (!likely(d), d.name.to_lowercase()));
    devices
}
