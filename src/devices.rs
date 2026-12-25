//! Finds speakers and microphones.

use anyhow::{Context, Result};
use cpal::traits::{DeviceTrait, HostTrait};
use cpal::{Device, Host};

/// The name of the virtual output Syncly creates on Linux.
pub const VIRTUAL_SINK: &str = "syncly";

pub fn host() -> Result<Host> {
    #[cfg(target_os = "linux")]
    return cpal::host_from_id(cpal::HostId::PulseAudio)
        .context("No PulseAudio or PipeWire sound server is running");
    #[cfg(not(target_os = "linux"))]
    Ok(cpal::default_host())
}

pub struct Found {
    pub id: String,
    pub name: String,
    pub bluetooth: bool,
    pub device: Device,
}

fn describe(device: Device) -> Option<Found> {
    let id = device.id().ok()?.id().to_owned();
    let description = device.description().ok()?;
    let bluetooth = looks_bluetooth(&id);
    Some(Found { name: description.name().trim().to_owned(), id, bluetooth, device })
}

/// cpal does not report the connection type on these systems, but the ids give it away:
/// `AA-BB-CC-DD-EE-FF:output` on macOS, `bluez_output.…` or `bluez_sink.…` on Linux.
fn looks_bluetooth(id: &str) -> bool {
    let address = id.split(':').next().unwrap_or_default();
    let mac_address = address.len() == 17
        && address.bytes().enumerate().all(|(i, b)| if i % 3 == 2 { b == b'-' } else { b.is_ascii_hexdigit() });
    mac_address || id.starts_with("bluez_")
}

/// Every output that can be used as a speaker, Bluetooth first.
pub fn speakers(host: &Host) -> Result<Vec<Found>> {
    let mut found: Vec<Found> = host
        .output_devices()
        .context("Could not list the speakers")?
        .filter_map(describe)
        .filter(|d| d.id != VIRTUAL_SINK)
        .collect();
    found.sort_by_key(|d| (!d.bluetooth, d.name.to_lowercase()));
    Ok(found)
}

/// Every microphone. A Bluetooth speaker's own microphone is left out: opening it switches the
/// speaker to telephone quality.
pub fn microphones(host: &Host) -> Result<Vec<Found>> {
    Ok(host
        .input_devices()
        .context("Could not list the microphones")?
        .filter_map(describe)
        .filter(|d| !d.bluetooth && !d.id.ends_with(".monitor"))
        .collect())
}

pub fn by_id(host: &Host, id: &str) -> Option<Device> {
    host.device_by_id(&cpal::DeviceId::new(host.id(), id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bluetooth_is_recognised_from_the_id() {
        assert!(looks_bluetooth("F8-DF-15-01-AB-CD:output"));
        assert!(looks_bluetooth("bluez_output.F8_DF_15_01_AB_CD.1"));
        assert!(looks_bluetooth("bluez_sink.F8_DF_15_01_AB_CD.a2dp_sink"));
        assert!(!looks_bluetooth("BuiltInSpeakerDevice"));
        assert!(!looks_bluetooth("alsa_output.pci-0000_00_1f.3.analog-stereo"));
    }
}
