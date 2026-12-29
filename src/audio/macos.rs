//! Core Audio, through cpal.

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{ErrorKind, SampleFormat};
use objc2::rc::Retained;
use objc2_core_audio::{
    AudioObjectGetPropertyData, AudioObjectID, AudioObjectIsPropertySettable, AudioObjectPropertyAddress,
    AudioObjectSetPropertyData, kAudioDevicePropertyMute, kAudioHardwarePropertyTranslateUIDToDevice,
    kAudioObjectPropertyElementMain, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyScopeOutput,
    kAudioObjectSystemObject,
};
use objc2_foundation::NSString;

use super::{Device, Receive, Render, Volume, in_order};
use crate::clock::now;

const OPEN_TIMEOUT: Option<Duration> = Some(Duration::from_secs(10));
/// `kAudioHardwareServiceDeviceProperty_VirtualMainVolume`: what the system's volume slider moves, also
/// on devices that only have a volume for each channel.
const MAIN_VOLUME: u32 = u32::from_be_bytes(*b"vmvc");

pub struct System(cpal::Host);

impl System {
    pub fn connect() -> Result<Self> {
        Ok(Self(cpal::default_host()))
    }

    pub fn speakers(&self) -> Result<Vec<Device>> {
        let outputs = self.0.output_devices().context("Could not list the speakers")?;
        let outputs = outputs.filter_map(|d| describe(&d)).map(|d| Device { volume: own_volume(&d.id), ..d });
        Ok(in_order(outputs.collect(), |d| d.bluetooth))
    }

    /// A Mac takes as many speakers as its radio can serve.
    pub fn allow_extra_speakers(&self, _allowed: bool) {}

    pub fn set_volume(&self, id: &str, volume: &Volume) -> Result<()> {
        let device = object_id(id).context("The speaker has gone away")?;
        set(device, output_property(MAIN_VOLUME, kAudioObjectPropertyElementMain), volume.level)?;
        for (mute, on) in mutes(device) {
            if on != volume.muted {
                set(device, mute, u32::from(volume.muted))?;
            }
        }
        Ok(())
    }

    /// A Bluetooth speaker's own microphone is left out: opening it switches the speaker to
    /// telephone quality.
    pub fn microphones(&self) -> Result<Vec<Device>> {
        let inputs = self.0.input_devices().context("Could not list the microphones")?;
        let inputs = inputs.filter_map(|d| describe(&d)).filter(|d| !d.bluetooth);
        Ok(in_order(inputs.collect(), |d| d.id == "BuiltInMicrophoneDevice"))
    }

    pub fn default_microphone(&self) -> Option<String> {
        Some(self.0.default_input_device()?.id().ok()?.id().to_owned())
    }

    /// A Mac's volume keys act on its own output, not on what is captured.
    pub fn computers_volume(&self) -> Option<Volume> {
        None
    }

    fn device(&self, id: &str) -> Result<cpal::Device> {
        self.0.device_by_id(&cpal::DeviceId::new(self.0.id(), id)).context("The device has gone away")
    }
}

fn describe(device: &cpal::Device) -> Option<Device> {
    let id = device.id().ok()?.id().to_owned();
    let name = device.description().ok()?.name().trim().to_owned();
    Some(Device { bluetooth: is_bluetooth(&id), id, name, volume: None, direct: false })
}

fn own_volume(id: &str) -> Option<Volume> {
    let device = object_id(id)?;
    let address = output_property(MAIN_VOLUME, kAudioObjectPropertyElementMain);
    let mut settable = 0;
    // Safety: both pointers are valid during the call.
    let status =
        unsafe { AudioObjectIsPropertySettable(device, NonNull::from(&address), NonNull::from(&mut settable)) };
    if status != 0 || settable == 0 {
        return None;
    }
    let level: f32 = get(device, address, None)?;
    let mutes = mutes(device);
    let muted = !mutes.is_empty() && mutes.iter().all(|(_, on)| *on);
    Some(Volume { level: level.clamp(0.0, 1.0), muted, balance: vec![] })
}

/// The device's mute switches and whether they are on: one for all, or else one for each of the first
/// two channels. Not every device has any.
fn mutes(device: AudioObjectID) -> Vec<(AudioObjectPropertyAddress, bool)> {
    let read = |element| {
        let address = output_property(kAudioDevicePropertyMute, element);
        get::<u32>(device, address, None).map(|on| (address, on != 0))
    };
    match read(kAudioObjectPropertyElementMain) {
        Some(all) => vec![all],
        None => [1, 2].into_iter().filter_map(read).collect(),
    }
}

/// The audio system's own number for a device. It changes with every connection.
fn object_id(id: &str) -> Option<AudioObjectID> {
    let address = AudioObjectPropertyAddress {
        mSelector: kAudioHardwarePropertyTranslateUIDToDevice,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    };
    let device = get(kAudioObjectSystemObject as AudioObjectID, address, Some(&NSString::from_str(id)))?;
    (device != 0).then_some(device)
}

fn output_property(selector: u32, element: u32) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress { mSelector: selector, mScope: kAudioObjectPropertyScopeOutput, mElement: element }
}

/// Read a property that is a plain number.
fn get<T: Default>(
    object: AudioObjectID,
    address: AudioObjectPropertyAddress,
    question: Option<&Retained<NSString>>,
) -> Option<T> {
    let mut value = T::default();
    let mut size = size_of::<T>() as u32;
    // The system wants a pointer to the reference. NSString and CFString are the same object to it.
    let question = question.map(Retained::as_ptr);
    // Safety: all pointers are valid during the call, and `size` says how much room there is.
    let status = unsafe {
        AudioObjectGetPropertyData(
            object,
            NonNull::from(&address),
            question.map_or(0, |_| size_of::<*const NSString>() as u32),
            question.as_ref().map_or(std::ptr::null(), |q| std::ptr::from_ref(q).cast::<c_void>()),
            NonNull::from(&mut size),
            NonNull::from(&mut value).cast(),
        )
    };
    (status == 0 && size as usize == size_of::<T>()).then_some(value)
}

fn set<T>(device: AudioObjectID, address: AudioObjectPropertyAddress, value: T) -> Result<()> {
    // Safety: both pointers are valid during the call.
    let status = unsafe {
        AudioObjectSetPropertyData(
            device,
            NonNull::from(&address),
            0,
            std::ptr::null(),
            size_of::<T>() as u32,
            NonNull::from(&value).cast(),
        )
    };
    if status != 0 {
        bail!("macOS would not change it (error {status})");
    }
    Ok(())
}

/// Bluetooth devices are identified by their address: `AA-BB-CC-DD-EE-FF:output`.
fn is_bluetooth(id: &str) -> bool {
    let address = id.split(':').next().unwrap_or_default();
    address.len() == 17
        && address.bytes().enumerate().all(|(i, b)| if i % 3 == 2 { b == b'-' } else { b.is_ascii_hexdigit() })
}

/// Runs until dropped.
pub struct Stream(#[allow(dead_code, reason = "held to keep it running")] Option<cpal::Stream>);

#[cfg(test)]
impl Stream {
    /// Stands in for one in tests.
    pub fn silent() -> Self {
        Self(None)
    }
}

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
                for (out, stereo) in out.chunks_exact_mut(channels).zip(block.as_chunks::<2>().0) {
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
    Ok(Stream(Some(stream)))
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
    Ok(Stream(Some(stream)))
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
