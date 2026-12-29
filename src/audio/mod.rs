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
pub mod sbc;
#[cfg(target_os = "linux")]
pub mod slots;

#[cfg(target_os = "linux")]
pub use platform::streams_elsewhere;
pub use platform::{Stream, System, play, record};

/// Said when the sound system hangs. Whoever hears it had better not ask again at once.
pub const NO_ANSWER: &str = "The sound server does not answer";

pub fn unanswered(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.to_string() == NO_ANSWER)
}

/// A device's own volume, which its buttons and the system's sound settings change too.
#[derive(Clone, Debug, PartialEq)]
pub struct Volume {
    /// 0 to 1, as the system's own slider shows it. Some systems can go beyond 1.
    pub level: f32,
    pub muted: bool,
    /// How loud each channel is compared with the loudest. Empty if the system looks after that.
    pub balance: Vec<f32>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Device {
    /// Stays the same when a device is reconnected.
    pub id: String,
    pub name: String,
    pub bluetooth: bool,
    /// `None` when the system offers no control over it.
    pub volume: Option<Volume>,
    /// Syncly plays to it without going through the sound server.
    pub direct: bool,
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
