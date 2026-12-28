//! Asking the sound server things through its own `pactl` tool.
//!
//! The PulseAudio client library fails a whole list when a single device in it has a state or
//! format it does not know, and one odd HDMI output would then hide every speaker. `pactl` also has
//! JSON output, but that loses every name with an accent in it, so this reads the plain text.

use std::collections::BTreeMap;
use std::process::Command;

use anyhow::{Context, Result, bail};

use super::Volume;

/// 100 % in the sound server's own units.
pub const FULL_VOLUME: f32 = 65_536.0;

pub fn run(args: &[&str]) -> Result<String> {
    let output = Command::new("pactl")
        .args(args)
        // Untranslated, but with names left as they are.
        .env("LC_ALL", "C.UTF-8")
        .env("LANGUAGE", "")
        .output()
        .context("The pactl command is missing. Install the pulseaudio-utils package")?;
    if !output.status.success() {
        let why = String::from_utf8_lossy(&output.stderr);
        if why.contains("Connection failure") {
            bail!("No PulseAudio or PipeWire sound server is running");
        }
        bail!("pactl {}: {}", args.join(" "), why.trim());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim_end().to_owned())
}

/// One device or stream.
#[derive(Debug, Default)]
pub struct Entry {
    pub index: String,
    fields: BTreeMap<String, String>,
}

impl Entry {
    /// A field such as `Name`, or a property such as `application.process.id`.
    pub fn get(&self, key: &str) -> &str {
        self.fields.get(key).map_or("", String::as_str)
    }

    /// From a sample specification such as `s16le 2ch 48000Hz`.
    pub fn rate_and_channels(&self) -> Option<(u32, u8)> {
        let mut parts = self.get("Sample Specification").split(' ').skip(1);
        let channels = parts.next()?.strip_suffix("ch")?.parse().ok()?;
        let rate = parts.next()?.strip_suffix("Hz")?.parse().ok()?;
        Some((rate, channels))
    }

    /// From a volume such as `front-left: 24773 /  38% / -25.35 dB,   front-right: ...`. The loudest
    /// channel is the level, as in the system's own slider.
    pub fn volume(&self) -> Option<Volume> {
        let channels = self.get("Volume").split(',');
        let levels = channels.map(|c| c.split_once(": ")?.1.split(' ').next()?.parse::<u32>().ok());
        let levels: Vec<u32> = levels.collect::<Option<_>>()?;
        let loudest = *levels.iter().max()?;
        let balance = levels.iter().map(|l| if loudest == 0 { 1.0 } else { *l as f32 / loudest as f32 }).collect();
        Some(Volume { level: loudest as f32 / FULL_VOLUME, muted: self.get("Mute") == "yes", balance })
    }
}

/// `what` is `sinks`, `sources` or `sink-inputs`.
pub fn list(what: &str) -> Result<Vec<Entry>> {
    Ok(parse(&run(&["list", what])?))
}

pub fn parse(text: &str) -> Vec<Entry> {
    let mut entries: Vec<Entry> = vec![];
    for line in text.lines() {
        if let Some((_, index)) = line.split_once('#').filter(|_| !line.starts_with(['\t', ' '])) {
            entries.push(Entry { index: index.trim().to_owned(), ..Entry::default() });
        } else if let Some(entry) = entries.last_mut() {
            let property = line.strip_prefix("\t\t").and_then(|l| l.split_once(" = "));
            let field =
                line.strip_prefix('\t').filter(|l| !l.starts_with(['\t', ' '])).and_then(|l| l.split_once(": "));
            if let Some((key, value)) = property {
                entry.fields.insert(key.to_owned(), value.trim_matches('"').to_owned());
            } else if let Some((key, value)) = field {
                entry.fields.insert(key.to_owned(), value.to_owned());
            }
        }
    }
    entries
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn devices_are_read_whatever_they_are_called() {
        let sinks = parse(
            "Sink #3\n\tState: RUNNING\n\tName: bluez_sink.AA_01.a2dp_sink\n\tDescription: Boxă: Küche #2 🎵\n\
             \tSample Specification: s16le 2ch 44100Hz\n\tVolume: front-left: 65536 / 100% / 0.00 dB,   front-right: 65536\n\
             \t        balance 0.00\n\tProperties:\n\t\tdevice.api = \"bluez\"\n\t\tdevice.class = \"sound\"\n\n\
             Sink #40\n\tState: (null)\n\tName: hdmi\n\tDescription: HDMI\n\tSample Specification: float32le 8ch 192000Hz\n",
        );
        assert_eq!(sinks.len(), 2);
        assert_eq!((sinks[0].index.as_str(), sinks[1].index.as_str()), ("3", "40"));
        assert_eq!(sinks[0].get("Description"), "Boxă: Küche #2 🎵");
        assert_eq!(sinks[0].get("device.api"), "bluez");
        assert_eq!(sinks[0].rate_and_channels(), Some((44_100, 2)));
        assert_eq!(sinks[1].rate_and_channels(), Some((192_000, 8)));
        assert_eq!(sinks[1].get("Missing"), "");
    }

    #[test]
    fn volume_and_mute_are_read() {
        let sinks = parse(
            "Sink #1\n\tName: a\n\tMute: no\n\tVolume: front-left: 24773 /  38% / -25.35 dB,   front-right: 24000 /  37% / -26.18 dB\n\
             \t        balance -0.03\n\tBase Volume: 65536 / 100% / 0.00 dB\n\
             Sink #2\n\tName: b\n\tMute: yes\n\tVolume: mono: 98304 / 150% / 10.57 dB\n\
             Sink #3\n\tName: c\n\tMute: no\n\tVolume: (invalid)\n",
        );
        let volume = sinks[0].volume().unwrap();
        assert!((volume.level - 0.378).abs() < 1e-3 && !volume.muted, "{volume:?}");
        assert_eq!(volume.balance, [1.0, 24_000.0 / 24_773.0]);
        assert_eq!(sinks[1].volume(), Some(Volume { level: 1.5, muted: true, balance: vec![1.0] }));
        assert_eq!(sinks[2].volume(), None);
    }
}
