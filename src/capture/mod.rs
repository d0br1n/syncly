//! Takes over the computer's sound: whatever is playing goes onto the timeline, and is no longer
//! heard directly from the computer.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use crate::audio;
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
#[cfg(target_os = "macos")]
pub use platform::DEVICE_ID;
#[cfg(target_os = "linux")]
pub use platform::VIRTUAL_SINK;
/// Undoes what a crashed run may have left behind.
pub use platform::repair;

/// What a capture shares with the engine.
#[derive(Clone, Default)]
pub struct Link {
    /// Set when the capture has stopped by itself.
    pub failed: Arc<AtomicBool>,
    /// Loudest recent sample.
    pub level: Arc<AtomicU32>,
}

/// Audio further than this from where it belongs means some went missing.
const GAP_FRAMES: f64 = 0.1 * RATE;

/// Puts captured blocks onto the timeline.
pub struct Feed {
    shared: Arc<Shared>,
    link: Link,
    resampler: Option<StreamResampler>,
    ratio: f64,
    clock: BlockClock,
    started: bool,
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
        }
    }

    pub fn block(&mut self, samples: &[f32], channels: usize) {
        self.block_at(now(), samples, channels);
    }

    fn block_at(&mut self, time: f64, samples: &[f32], channels: usize) {
        let ring = &self.shared.ring;
        let length = (samples.len() / channels) as f64 * self.ratio;
        let due = self.shared.clock.get().frame_at(time);
        if !self.started {
            self.started = true;
            ring.restart_at((due - length) as i64);
        }
        let missing = due - (ring.end() as f64 + length);
        if missing > GAP_FRAMES {
            ring.push_silence(missing as i64);
            self.clock = BlockClock::new();
        } else if missing < -GAP_FRAMES {
            // A backlog delivered in one go after a stall. It is too late to play it.
            return;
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

    #[test]
    fn a_backlog_after_a_stall_is_dropped() {
        let (shared, mut feed) = feed(48_000.0);
        let block = [0.5f32; 960];
        for i in 1..=100 {
            feed.block_at(i as f64 * 0.01, &block, 2);
        }
        for _ in 0..200 {
            feed.block_at(1.0, &block, 2);
        }
        assert!(shared.ring.end() < 48_000 + GAP_FRAMES as i64 + 500);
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
