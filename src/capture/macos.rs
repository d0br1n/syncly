//! macOS 14.2 and later: a process tap takes the sound of every other app and mutes it at the source.

use std::ffi::{CStr, c_void};
use std::mem::MaybeUninit;
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use anyhow::{Context, Result, bail};
use objc2::AnyThread;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_core_audio::{
    AudioDeviceCreateIOProcID, AudioDeviceDestroyIOProcID, AudioDeviceIOProcID, AudioDeviceStart, AudioDeviceStop,
    AudioHardwareCreateAggregateDevice, AudioHardwareCreateProcessTap, AudioHardwareDestroyAggregateDevice,
    AudioHardwareDestroyProcessTap, AudioObjectGetPropertyData, AudioObjectID, AudioObjectPropertyAddress,
    CATapDescription, CATapMuteBehavior, kAudioAggregateDeviceIsPrivateKey, kAudioAggregateDeviceNameKey,
    kAudioAggregateDeviceTapAutoStartKey, kAudioAggregateDeviceTapListKey, kAudioAggregateDeviceUIDKey,
    kAudioDevicePropertyNominalSampleRate, kAudioHardwarePropertyDefaultOutputDevice,
    kAudioHardwarePropertyTranslatePIDToProcessObject, kAudioObjectPropertyElementMain,
    kAudioObjectPropertyScopeGlobal, kAudioObjectSystemObject, kAudioSubTapDriftCompensationKey, kAudioSubTapUIDKey,
    kAudioTapPropertyFormat,
};
use objc2_core_audio_types::{AudioBufferList, AudioStreamBasicDescription, AudioTimeStamp, kAudioFormatFlagIsFloat};
use objc2_core_foundation::CFDictionary;
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSString};

use super::{Feed, Link, State};
use crate::audio::Device;
use crate::renderer::Shared;

pub struct Capture {
    // Dropped in this order: stop reading, then remove what was being read.
    _reader: Reader,
    _tap: Tap,
    output: Option<(AudioObjectID, u64)>,
}

impl Capture {
    /// The first time, this waits until the user has answered macOS's permission question.
    pub fn start(shared: Arc<Shared>, link: Link) -> Result<Self> {
        let output = default_output();
        let tap = Tap::create()?;
        if link.stopped.load(Ordering::Relaxed) {
            // Somebody pressed Stop before answering.
            bail!("It is not wanted any more");
        }
        let feed = Feed::new(shared, link, tap.sample_rate()?);
        Ok(Self { _reader: Reader::start(tap.device, feed)?, _tap: tap, output })
    }

    /// To be called regularly. A tap does not survive a change of the Mac's own output, which happens
    /// by itself whenever a Bluetooth speaker connects.
    pub fn check(&mut self, _outputs: &[Device], _chosen: &dyn Fn(&str) -> bool) -> State {
        if default_output() == self.output { State::Fine } else { State::Stale }
    }
}

/// The Mac's own output and its sample rate.
fn default_output() -> Option<(AudioObjectID, u64)> {
    let (mut device, mut rate): (AudioObjectID, f64) = (0, 0.0);
    let system = kAudioObjectSystemObject as AudioObjectID;
    get(system, kAudioHardwarePropertyDefaultOutputDevice, None, &mut device).ok()?;
    get(device, kAudioDevicePropertyNominalSampleRate, None, &mut rate).ok()?;
    Some((device, rate as u64))
}

/// Passes what a device records to the feed. The capture device is private, so it is not in the
/// system's list of devices and the ordinary way of recording cannot find it.
struct Reader {
    device: AudioObjectID,
    callback: AudioDeviceIOProcID,
    feed: *mut Feed,
}

// Safety: only the callback uses the pointer until the reader is dropped.
unsafe impl Send for Reader {}

impl Reader {
    fn start(device: AudioObjectID, feed: Feed) -> Result<Self> {
        let mut reader = Self { device, callback: None, feed: Box::into_raw(Box::new(feed)) };
        check("read the captured sound", unsafe {
            AudioDeviceCreateIOProcID(
                device,
                Some(on_captured),
                reader.feed.cast(),
                NonNull::from(&mut reader.callback),
            )
        })?;
        check("start capturing", unsafe { AudioDeviceStart(device, reader.callback) })?;
        Ok(reader)
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        unsafe {
            let stopped = self.callback.is_none() || AudioDeviceStop(self.device, self.callback) == 0;
            if self.callback.is_some() {
                AudioDeviceDestroyIOProcID(self.device, self.callback);
            }
            // If stopping failed the callback may still run once more, so leave it its feed.
            if stopped {
                drop(Box::from_raw(self.feed));
            }
        }
    }
}

unsafe extern "C-unwind" fn on_captured(
    _device: AudioObjectID,
    _now: NonNull<AudioTimeStamp>,
    input: NonNull<AudioBufferList>,
    _input_time: NonNull<AudioTimeStamp>,
    _output: NonNull<AudioBufferList>,
    _output_time: NonNull<AudioTimeStamp>,
    feed: *mut c_void,
) -> i32 {
    // Safety: Core Audio passes valid buffers, and the feed outlives the callback.
    unsafe {
        let input = input.as_ref();
        let buffer = &input.mBuffers[0];
        if input.mNumberBuffers > 0 && !buffer.mData.is_null() && buffer.mNumberChannels > 0 {
            let samples = std::slice::from_raw_parts(buffer.mData.cast::<f32>(), buffer.mDataByteSize as usize / 4);
            (*feed.cast::<Feed>()).block(samples, buffer.mNumberChannels as usize);
        }
    }
    0
}

/// A tap on all other processes, wrapped in a private input device so it can be read like one.
struct Tap {
    tap: AudioObjectID,
    device: AudioObjectID,
}

impl Tap {
    fn create() -> Result<Self> {
        let me = own_process()?;
        let exclude = NSArray::from_retained_slice(&[NSNumber::new_u32(me)]);
        let description =
            unsafe { CATapDescription::initStereoGlobalTapButExcludeProcesses(CATapDescription::alloc(), &exclude) };
        unsafe {
            description.setMuteBehavior(CATapMuteBehavior::MutedWhenTapped);
            description.setPrivate(true);
            description.setName(&NSString::from_str("Syncly"));
        }

        let mut created = Self { tap: 0, device: 0 };
        check("capture the computer's sound", unsafe {
            AudioHardwareCreateProcessTap(Some(&description), &mut created.tap)
        })?;

        let yes = || object(NSNumber::new_bool(true));
        // Another one each time. The last one may not be gone yet, because macOS removes them in its own time, and two
        // of the same name cannot be there at once.
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let uid = format!("app.syncly.capture.{}.{}", std::process::id(), COUNT.fetch_add(1, Ordering::Relaxed));
        let tap_uid = unsafe { description.UUID() }.UUIDString();
        let sub_tap = dictionary(&[(kAudioSubTapUIDKey, object(tap_uid)), (kAudioSubTapDriftCompensationKey, yes())]);
        let aggregate = dictionary(&[
            (kAudioAggregateDeviceNameKey, object(NSString::from_str("Syncly capture"))),
            (kAudioAggregateDeviceUIDKey, object(NSString::from_str(&uid))),
            (kAudioAggregateDeviceTapListKey, object(NSArray::from_retained_slice(&[sub_tap]))),
            // Otherwise it waits for an app to begin playing, which one that already plays never does.
            (kAudioAggregateDeviceTapAutoStartKey, object(NSNumber::new_bool(false))),
            (kAudioAggregateDeviceIsPrivateKey, yes()),
        ]);
        // NSDictionary and CFDictionary are the same object to the system.
        let aggregate: &CFDictionary = unsafe { &*Retained::as_ptr(&aggregate).cast() };
        check("create the capture device", unsafe {
            AudioHardwareCreateAggregateDevice(aggregate, NonNull::from(&mut created.device))
        })?;
        Ok(created)
    }

    fn sample_rate(&self) -> Result<f64> {
        let mut format = MaybeUninit::<AudioStreamBasicDescription>::zeroed();
        get(self.tap, kAudioTapPropertyFormat, None, format.as_mut_ptr()).context("The sound's format is unknown")?;
        // Safety: plain numbers, for which zero is valid, and by now filled in.
        let format = unsafe { format.assume_init() };
        if format.mFormatFlags & kAudioFormatFlagIsFloat == 0 || format.mBitsPerChannel != 32 {
            bail!("macOS captures sound in a format Syncly does not support");
        }
        Ok(format.mSampleRate)
    }
}

impl Drop for Tap {
    fn drop(&mut self) {
        unsafe {
            if self.device != 0 {
                AudioHardwareDestroyAggregateDevice(self.device);
            }
            if self.tap != 0 {
                AudioHardwareDestroyProcessTap(self.tap);
            }
        }
    }
}

fn dictionary(entries: &[(&CStr, Retained<AnyObject>)]) -> Retained<NSDictionary<NSString, AnyObject>> {
    let keys: Vec<_> = entries.iter().map(|(k, _)| NSString::from_str(&k.to_string_lossy())).collect();
    let keys: Vec<&NSString> = keys.iter().map(|k| &**k).collect();
    let values: Vec<_> = entries.iter().map(|(_, v)| v.clone()).collect();
    NSDictionary::from_retained_objects(&keys, &values)
}

fn object<T: objc2::Message>(value: Retained<T>) -> Retained<AnyObject> {
    // Every Objective-C object is an AnyObject.
    unsafe { Retained::cast_unchecked(value) }
}

/// The audio system's own id for this process.
fn own_process() -> Result<AudioObjectID> {
    let pid = std::process::id() as i32;
    let mut id: AudioObjectID = 0;
    let system = kAudioObjectSystemObject as AudioObjectID;
    get(system, kAudioHardwarePropertyTranslatePIDToProcessObject, Some(&pid), &mut id)?;
    if id == 0 {
        // Without this the tap would capture and mute Syncly's own output.
        bail!("macOS does not know Syncly as an audio app yet. Turn on a speaker first");
    }
    Ok(id)
}

/// Read a property into `value`.
fn get<T>(object: AudioObjectID, selector: u32, question: Option<&i32>, value: *mut T) -> Result<()> {
    let address = AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    };
    let mut size = size_of::<T>() as u32;
    check("read the state of the audio system", unsafe {
        AudioObjectGetPropertyData(
            object,
            NonNull::from(&address),
            question.map_or(0, |_| size_of::<i32>() as u32),
            question.map_or(std::ptr::null(), |q| std::ptr::from_ref(q).cast::<c_void>()),
            NonNull::from(&mut size),
            NonNull::new(value).context("nowhere to put it")?.cast(),
        )
    })
}

fn check(what: &str, status: i32) -> Result<()> {
    if status != 0 {
        bail!("macOS would not let Syncly {what} (error {status})");
    }
    Ok(())
}

/// Taps disappear with the process that made them.
pub fn repair() {}

pub fn finish() {}
