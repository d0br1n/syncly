//! Only for developers: writes down everything the follower is told, so that it can be tried again later on the
//! same evening. Not part of a normal build, see the feature `keep` in `Cargo.toml`.
//!
//! This includes what the microphone hears.

use std::fs::File;
use std::io::{BufWriter, Write};

use crate::calibrate::Room;
use crate::live::{Move, Whereabouts};

/// Each entry is a letter, how many numbers follow, and the numbers.
pub struct Tape(BufWriter<File>);

impl Tape {
    /// In the folder named by `SYNCLY_KEEP`, if there is one.
    pub fn begin(room: &Room, which: &[usize], rate: f64, act_ms: f64, corrected: &[f64]) -> Option<Self> {
        let folder = std::path::PathBuf::from(std::env::var_os("SYNCLY_KEEP")?);
        let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
        let path = folder.join(format!("evening-{since}.tape"));
        let file = File::create(&path).inspect_err(|e| log::warn!("could not keep this evening: {e}")).ok()?;
        log::warn!("everything the microphone hears is being written to {}", path.display());
        let mut tape = Self(BufWriter::new(file));
        tape.put(b'R', &[rate, act_ms, room.clock_error, which.len() as f64]);
        for (s, corrected) in which.iter().zip(corrected) {
            let voice = &room.voices[*s];
            tape.put(b'V', &[&[*corrected, voice.from_ms][..], &voice.response].concat());
        }
        Some(tape)
    }

    fn put(&mut self, what: u8, numbers: &[f64]) {
        let mut bytes = vec![what];
        bytes.extend((numbers.len() as u32).to_le_bytes());
        numbers.iter().for_each(|v| bytes.extend((*v as f32).to_le_bytes()));
        let _ = self.0.write_all(&bytes);
    }

    pub fn heard(&mut self, samples: &[f32], time: f64) {
        // Seconds alone would be too coarse.
        self.put(b'T', &[time.floor(), time.fract()]);
        self.put(b'H', &samples.iter().map(|s| f64::from(*s)).collect::<Vec<_>>());
    }

    pub fn played(&mut self, speaker: usize, sound: &[f32]) {
        self.put(b'P', &std::iter::once(speaker as f64).chain(sound.iter().map(|s| f64::from(*s))).collect::<Vec<_>>());
    }

    pub fn made(&mut self, speaker: usize, time: f64) {
        self.put(b'M', &[speaker as f64, time.floor(), time.fract()]);
    }

    pub fn louder(&mut self, speaker: usize, factor: f64) {
        self.put(b'L', &[speaker as f64, factor]);
    }

    pub fn expect(&mut self, before: &Whereabouts) {
        let late = before.late_ms.iter().map(|l| l.unwrap_or(f64::NAN));
        self.put(b'E', &std::iter::once(before.common_ms).chain(late).collect::<Vec<_>>());
    }

    pub fn unsure(&mut self, time: f64) {
        self.put(b'U', &[time.floor(), time.fract()]);
    }

    /// The follower has been asked, and this was its answer.
    pub fn thought(&mut self, change: Option<&Move>) {
        self.put(b'?', &change.map_or(vec![], |c| vec![c.speaker as f64, c.by_ms]));
    }
}
