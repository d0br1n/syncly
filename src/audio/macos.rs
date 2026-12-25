//! Core Audio, through cpal.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{ErrorKind, SampleFormat};

use super::{Device, Receive, Render, in_order};
use crate::clock::now;

const OPEN_TIMEOUT: Option<Duration> = Some(Duration::from_secs(10));

pub struct System(cpal::Host);

impl System {
    pub fn connect() -> Result<Self> {
        Ok(Self(cpal::default_host()))
    }

    pub fn speakers(&self) -> Result<Vec<Device>> {
        let outputs = self.0.output_devices().context("Could not list the speakers")?;
        Ok(in_order(outputs.filter_map(|d| describe(&d)).collect()))
    }

    /// A Bluetooth speaker's own microphone is left out: opening it switches the speaker to
    /// telephone quality.
    pub fn microphones(&self) -> Result<Vec<Device>> {
        let inputs = self.0.input_devices().context("Could not list the microphones")?;
        let ours = |d: &Device| d.id.starts_with(crate::capture::DEVICE_ID);
        Ok(in_order(inputs.filter_map(|d| describe(&d)).filter(|d| !d.bluetooth && !ours(d)).collect()))
    }

    pub fn default_microphone(&self) -> Option<String> {
        Some(self.0.default_input_device()?.id().ok()?.id().to_owned())
    }

    fn device(&self, id: &str) -> Result<cpal::Device> {
        self.0.device_by_id(&cpal::DeviceId::new(self.0.id(), id)).context("The device has gone away")
    }
}

fn describe(device: &cpal::Device) -> Option<Device> {
    let id = device.id().ok()?.id().to_owned();
    let name = device.description().ok()?.name().trim().to_owned();
    Some(Device { bluetooth: is_bluetooth(&id), id, name })
}

/// Bluetooth devices are identified by their address: `AA-BB-CC-DD-EE-FF:output`.
fn is_bluetooth(id: &str) -> bool {
    let address = id.split(':').next().unwrap_or_default();
    address.len() == 17
        && address.bytes().enumerate().all(|(i, b)| if i % 3 == 2 { b == b'-' } else { b.is_ascii_hexdigit() })
}

/// Runs until dropped.
pub struct Stream(#[allow(dead_code, reason = "held to keep it running")] cpal::Stream);

fn on_error(failed: Arc<AtomicBool>) -> impl FnMut(cpal::Error) + Send + 'static {
    move |error| match error.kind() {
        ErrorKind::Xrun | ErrorKind::RealtimeDenied | ErrorKind::DeviceChanged => log::debug!("{error}"),
        _ => {
            log::warn!("a stream ended: {error}");
            failed.store(true, Ordering::Relaxed);
        }
    }
}

/// Play on a speaker. `start` gets the sample rate and returns what fills the blocks.
pub fn play(id: &str, start: impl FnOnce(f64) -> Render, failed: Arc<AtomicBool>) -> Result<Stream> {
    let device = System::connect()?.device(id)?;
    let config = device.default_output_config().context("The speaker's format could not be read")?.config();
    let channels = config.channels as usize;
    let mut render = start(config.sample_rate as f64);
    let mut block = Vec::new();
    let stream = device
        .build_output_stream_raw(
            config,
            SampleFormat::F32,
            move |data, info| {
                let Some(out) = data.as_slice_mut::<f32>() else { return };
                let time = info.timestamp();
                let latency = time.playback.saturating_duration_since(time.callback).as_secs_f64();
                block.clear();
                block.resize(out.len() / channels * 2, 0.0f32);
                render(&mut block, now() + latency);
                for (out, stereo) in out.chunks_exact_mut(channels).zip(block.chunks_exact(2)) {
                    out.fill(0.0);
                    match out {
                        [mono] => *mono = (stereo[0] + stereo[1]) * 0.5,
                        [left, right, ..] => (*left, *right) = (stereo[0], stereo[1]),
                        [] => {}
                    }
                }
            },
            on_error(failed),
            OPEN_TIMEOUT,
        )
        .context("The speaker could not be opened")?;
    stream.play()?;
    Ok(Stream(stream))
}

/// Record from a microphone. `start` gets the sample rate and returns what receives the blocks.
pub fn record(id: &str, start: impl FnOnce(f64) -> Receive, failed: Arc<AtomicBool>) -> Result<Stream> {
    let device = System::connect()?.device(id)?;
    let config = device.default_input_config().context("The microphone's format could not be read")?.config();
    let channels = config.channels as usize;
    let mut receive = start(config.sample_rate as f64);
    let stream = device
        .build_input_stream_raw(
            config,
            SampleFormat::F32,
            move |data, _| {
                if let Some(samples) = data.as_slice::<f32>() {
                    receive(samples, channels);
                }
            },
            on_error(failed),
            OPEN_TIMEOUT,
        )
        .context("The microphone could not be opened")?;
    stream.play()?;
    Ok(Stream(stream))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bluetooth_is_recognised_from_the_id() {
        assert!(is_bluetooth("F8-DF-15-01-AB-CD:output"));
        assert!(!is_bluetooth("BuiltInSpeakerDevice"));
        assert!(!is_bluetooth("AppleUSBAudioEngine:Vendor:Model:123:1"));
    }
}
