//! Takes over the computer's sound: whatever is playing goes onto the timeline, and is no longer
//! heard directly from the computer.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

#[cfg(target_os = "linux")]
use crate::audio;
use crate::audio::Volume;
use crate::clock::{BlockClock, now};
use crate::renderer::Shared;
use crate::resample::StreamResampler;
use crate::ring::RATE;

#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod platform;
#[cfg(target_os = "macos")]
#[path = "macos.rs"]
mod platform;

/// Dropping it gives the computer its sound back.
pub use platform::Capture;
#[cfg(target_os = "linux")]
pub use platform::VIRTUAL_SINK;
/// Gives back what could not be given back before, because the sound system did not answer.
pub use platform::finish;
/// Undoes what a crashed run may have left behind.
pub use platform::repair;

/// What a capture shares with the engine. Each has its own.
#[derive(Clone, Default)]
pub struct Link {
    /// How loud the computer had been set, if this capture goes on for one that ended by itself. Otherwise its sound
    /// is taken in full, because the speakers have volumes of their own. Only Linux knows this.
    pub volume: Option<Volume>,
    /// It is started again because an earlier one ended by itself, and not by a person.
    pub goes_on: bool,
    /// The outputs it plays on.
    pub speakers: Vec<String>,
    /// Set when it is no longer wanted. Ending can take a while, and the timeline belongs to somebody else by then.
    pub stopped: Arc<AtomicBool>,
    /// Set when the capture has stopped by itself.
    pub failed: Arc<AtomicBool>,
    /// Loudest recent sample.
    pub level: Arc<AtomicU32>,
}

/// How a running capture is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Fine,
    /// It has to be started afresh.
    Stale,
    /// Someone chose another output for the computer's sound.
    Unwanted,
}

/// Sound this far from where it belongs is put right at once,
const GAP_FRAMES: f64 = 0.1 * RATE;
/// and a smaller error is if it lasts, because some sound was lost or came twice. Letting the
/// timeline drift there instead would make every speaker skip for many seconds.
const OFFSET_FRAMES: f64 = 0.03 * RATE;
const OFFSET_SECONDS: f64 = 0.2;

/// Puts captured blocks onto the timeline.
pub struct Feed {
    shared: Arc<Shared>,
    link: Link,
    resampler: Option<StreamResampler>,
    ratio: f64,
    clock: BlockClock,
    started: bool,
    /// Skipping old sound that arrives in one go, at the start or after an interruption.
    catching_up: bool,
    off_since: Option<f64>,
}

impl Feed {
    pub fn new(shared: Arc<Shared>, link: Link, rate: f64) -> Self {
        Self {
            shared,
            link,
            resampler: (rate != RATE).then(|| StreamResampler::new(rate, RATE)),
            ratio: RATE / rate,
            clock: BlockClock::new(),
            started: false,
            catching_up: true,
            off_since: None,
        }
    }

    pub fn block(&mut self, samples: &[f32], channels: usize) {
        self.block_at(now(), samples, channels);
    }

    fn block_at(&mut self, time: f64, samples: &[f32], channels: usize) {
        if self.link.stopped.load(Ordering::Relaxed) {
            return;
        }
        let ring = &self.shared.ring;
        let length = (samples.len() / channels) as f64 * self.ratio;
        let due = self.shared.clock.get().frame_at(time);
        if !self.started {
            self.started = true;
            ring.restart_at((due - length) as i64);
        }
        let missing = due - (ring.end() as f64 + length);
        if self.catching_up && missing < -length / 2.0 {
            // Its place has been taken: the backlog is not over yet.
            return;
        }
        self.catching_up = false;
        if missing.abs() < OFFSET_FRAMES {
            self.off_since = None;
        }
        let lasting = time - *self.off_since.get_or_insert(time) > OFFSET_SECONDS;
        if missing.abs() > GAP_FRAMES || (missing.abs() > OFFSET_FRAMES && lasting) {
            self.clock = BlockClock::new();
            self.off_since = None;
            self.catching_up = true;
            if missing < 0.0 {
                return;
            }
            ring.push_silence(missing as i64);
        }

        let mut peak = 0.0f32;
        for frame in samples.chunks_exact(channels) {
            let frame = [frame[0], frame[1.min(channels - 1)]];
            peak = peak.max(frame[0].abs()).max(frame[1].abs());
            match &mut self.resampler {
                Some(resampler) => resampler.push(frame, |f| ring.push(f[0], f[1])),
                None => ring.push(frame[0], frame[1]),
            }
        }
        let faded = f32::from_bits(self.link.level.load(Ordering::Relaxed)) * 0.95;
        self.link.level.store(peak.max(faded).to_bits(), Ordering::Relaxed);

        if let Some(line) = self.clock.block(time, ring.end() as f64) {
            self.shared.clock.follow(line);
        } else {
            self.clock = BlockClock::new();
        }
    }
}

/// Reads an input device into the feed.
#[cfg(target_os = "linux")]
fn feed_from(id: &str, shared: Arc<Shared>, link: Link) -> anyhow::Result<audio::Stream> {
    let failed = link.failed.clone();
    let start = move |rate| {
        let mut feed = Feed::new(shared, link, rate);
        Box::new(move |samples: &[f32], channels| feed.block(samples, channels)) as audio::Receive
    };
    audio::record(id, start, failed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::Line;

    fn feed(rate: f64) -> (Arc<Shared>, Feed) {
        let shared = Arc::new(Shared::new());
        shared.clock.follow(Line { time: 0.0, frame: 0.0, rate: RATE });
        (shared.clone(), Feed::new(shared, Link::default(), rate))
    }

    #[test]
    fn a_capture_that_is_still_ending_leaves_the_timeline_alone() {
        let (shared, mut old) = feed(48_000.0);
        old.block_at(0.01, &[0.5; 960], 2);
        old.link.stopped.store(true, Ordering::Relaxed);
        old.link.level.store(0, Ordering::Relaxed);
        // The next one has begun.
        shared.ring.restart_at(48_000);
        let line = shared.clock.get();
        for i in 101..=110 {
            old.block_at(i as f64 * 0.01, &[0.5; 960], 2);
        }
        assert_eq!(shared.ring.end(), 48_000);
        assert_eq!(shared.clock.get().frame, line.frame);
        assert_eq!(old.link.level.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn silence_from_the_source_leaves_a_gap_not_a_shift() {
        let (shared, mut feed) = feed(48_000.0);
        let block = [0.5f32; 960];
        for i in 1..=100 {
            feed.block_at(i as f64 * 0.01, &block, 2);
        }
        assert!((shared.ring.end() - 48_000).abs() < 10);
        // Three seconds without a single block, then audio again.
        for i in 401..=500 {
            feed.block_at(i as f64 * 0.01, &block, 2);
        }
        assert!((shared.ring.end() - 240_000).abs() < 10, "end {}", shared.ring.end());
        assert_eq!(shared.ring.get(120_000), [0.0, 0.0], "the pause");
        assert_eq!(shared.ring.get(239_000), [0.5, 0.5], "the sound after it");
    }

    /// How far the end of the recorded sound is from where it belongs, in ms.
    fn off(shared: &Shared, time: f64) -> f64 {
        (shared.ring.end() as f64 - shared.clock.get().frame_at(time)) / 48.0
    }

    #[test]
    fn a_backlog_after_a_stall_is_dropped() {
        for stall in [0.12, 0.2, 0.5, 1.0] {
            let (shared, mut feed) = feed(48_000.0);
            let block = [0.5f32; 960];
            for i in 1..=200 {
                feed.block_at(i as f64 * 0.01, &block, 2);
            }
            // Nothing for a while, then all of it at once, then on time again.
            let resumed = 2.0 + stall;
            for _ in 0..(stall * 100.0) as usize {
                feed.block_at(resumed, &block, 2);
            }
            for i in 1..=5 {
                let time = resumed + i as f64 * 0.01;
                feed.block_at(time, &block, 2);
                assert!(off(&shared, time).abs() < 11.0, "{stall} s stall: {} ms off", off(&shared, time));
            }
            // The timeline itself has not been pulled along.
            let drift = shared.clock.get().frame_at(resumed) - resumed * RATE;
            assert!(drift.abs() < 0.002 * RATE, "{stall} s stall moved the timeline by {drift} frames");
        }
    }

    #[test]
    fn a_little_lost_sound_is_made_up_for_quickly() {
        let (shared, mut feed) = feed(48_000.0);
        let block = [0.5f32; 960];
        for i in (1..=200).chain(207..=260) {
            feed.block_at(i as f64 * 0.01, &block, 2);
        }
        assert!(off(&shared, 2.6).abs() < 11.0, "{} ms off", off(&shared, 2.6));
        let drift = shared.clock.get().frame_at(2.6) - 2.6 * RATE;
        assert!(drift.abs() < 0.004 * RATE, "moved the timeline by {drift} frames");
    }

    #[test]
    fn other_sample_rates_keep_time() {
        let (shared, mut feed) = feed(44_100.0);
        let block = [0.5f32; 882];
        for i in 1..=500 {
            feed.block_at(i as f64 * 0.01, &block, 2);
        }
        assert!((shared.ring.end() - 240_000).abs() < 100, "end {}", shared.ring.end());
    }
}
