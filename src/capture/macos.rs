//! macOS 14.2 and later: a process tap takes the sound of every other app and mutes it at the source.

use std::ffi::{CStr, c_void};
use std::ptr::NonNull;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use objc2::AnyThread;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_core_audio::{
    AudioHardwareCreateAggregateDevice, AudioHardwareCreateProcessTap, AudioHardwareDestroyAggregateDevice,
    AudioHardwareDestroyProcessTap, AudioObjectGetPropertyData, AudioObjectID, AudioObjectPropertyAddress,
    CATapDescription, CATapMuteBehavior, kAudioAggregateDeviceIsPrivateKey, kAudioAggregateDeviceNameKey,
    kAudioAggregateDeviceTapAutoStartKey, kAudioAggregateDeviceTapListKey, kAudioAggregateDeviceUIDKey,
    kAudioHardwarePropertyTranslatePIDToProcessObject, kAudioObjectPropertyElementMain,
    kAudioObjectPropertyScopeGlobal, kAudioObjectSystemObject, kAudioSubTapDriftCompensationKey, kAudioSubTapUIDKey,
};
use objc2_core_foundation::CFDictionary;
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSString};

use super::{Link, feed_from};
use crate::audio;
use crate::renderer::Shared;

/// How the private capture device's id begins.
pub const DEVICE_ID: &str = "app.syncly.capture";

pub struct Capture {
    // Dropped in this order: stop reading, then remove what was being read.
    _stream: audio::Stream,
    _tap: Tap,
}

impl Capture {
    pub fn start(shared: Arc<Shared>, link: Link) -> Result<Self> {
        let tap = Tap::create()?;
        let stream = feed_from(&tap.uid, shared, link).context("macOS did not make the captured sound available")?;
        Ok(Self { _stream: stream, _tap: tap })
    }
}

/// A tap on all other processes, wrapped in a private input device so it can be read like one.
struct Tap {
    tap: AudioObjectID,
    device: AudioObjectID,
    uid: String,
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

        let uid = format!("{DEVICE_ID}.{}", std::process::id());
        let mut created = Self { tap: 0, device: 0, uid };
        check("capture the computer's sound", unsafe {
            AudioHardwareCreateProcessTap(Some(&description), &mut created.tap)
        })?;

        let yes = || object(NSNumber::new_bool(true));
        let tap_uid = unsafe { description.UUID() }.UUIDString();
        let sub_tap = dictionary(&[(kAudioSubTapUIDKey, object(tap_uid)), (kAudioSubTapDriftCompensationKey, yes())]);
        let aggregate = dictionary(&[
            (kAudioAggregateDeviceNameKey, object(NSString::from_str("Syncly capture"))),
            (kAudioAggregateDeviceUIDKey, object(NSString::from_str(&created.uid))),
            (kAudioAggregateDeviceTapListKey, object(NSArray::from_retained_slice(&[sub_tap]))),
            (kAudioAggregateDeviceTapAutoStartKey, yes()),
            (kAudioAggregateDeviceIsPrivateKey, yes()),
        ]);
        // NSDictionary and CFDictionary are the same object to the system.
        let aggregate: &CFDictionary = unsafe { &*Retained::as_ptr(&aggregate).cast() };
        check("create the capture device", unsafe {
            AudioHardwareCreateAggregateDevice(aggregate, NonNull::from(&mut created.device))
        })?;
        Ok(created)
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
    let address = AudioObjectPropertyAddress {
        mSelector: kAudioHardwarePropertyTranslatePIDToProcessObject,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    };
    let pid = std::process::id() as i32;
    let mut id: AudioObjectID = 0;
    let mut size = size_of::<AudioObjectID>() as u32;
    check("identify itself to the audio system", unsafe {
        AudioObjectGetPropertyData(
            kAudioObjectSystemObject as AudioObjectID,
            NonNull::from(&address),
            size_of::<i32>() as u32,
            (&raw const pid).cast::<c_void>(),
            NonNull::from(&mut size),
            NonNull::from(&mut id).cast(),
        )
    })?;
    if id == 0 {
        // Without this the tap would capture and mute Syncly's own output.
        bail!("macOS does not know Syncly as an audio app yet. Turn on a speaker first");
    }
    Ok(id)
}

fn check(what: &str, status: i32) -> Result<()> {
    if status != 0 {
        bail!("macOS would not let Syncly {what} (error {status}). This needs macOS 14.2 or later");
    }
    Ok(())
}

/// Taps disappear with the process that made them.
pub fn repair() {}
