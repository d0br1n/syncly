//! The shared timeline: a stereo ring buffer addressed by absolute frame number.
//!
//! One source writes, every speaker reads at its own position. Samples are stored as atomics so
//! audio callbacks never take a lock.

use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};

/// Every source is converted to this rate before it enters the timeline.
pub const RATE: f64 = 48_000.0;

pub struct Ring {
    data: Vec<[AtomicU32; 2]>,
    /// First frame number that has not been written yet.
    end: AtomicI64,
    /// Oldest frame number that may be read.
    start: AtomicI64,
}

impl Ring {
    pub fn new(min_frames: usize) -> Self {
        let len = min_frames.next_power_of_two();
        Self {
            data: (0..len).map(|_| [AtomicU32::new(0), AtomicU32::new(0)]).collect(),
            end: AtomicI64::new(0),
            start: AtomicI64::new(0),
        }
    }

    fn slot(&self, frame: i64) -> &[AtomicU32; 2] {
        &self.data[(frame as usize) & (self.data.len() - 1)]
    }

    pub fn end(&self) -> i64 {
        self.end.load(Ordering::Acquire)
    }

    /// Forget everything and continue writing at `frame`.
    pub fn restart_at(&self, frame: i64) {
        self.start.store(frame, Ordering::Release);
        self.end.store(frame, Ordering::Release);
    }

    pub fn push(&self, left: f32, right: f32) {
        let frame = self.end.load(Ordering::Relaxed);
        let slot = self.slot(frame);
        slot[0].store(left.to_bits(), Ordering::Relaxed);
        slot[1].store(right.to_bits(), Ordering::Relaxed);
        self.end.store(frame + 1, Ordering::Release);
    }

    pub fn push_silence(&self, frames: i64) {
        // Anything longer than the ring only needs to overwrite it once.
        let skip = (frames - self.data.len() as i64).max(0);
        if skip > 0 {
            self.end.fetch_add(skip, Ordering::AcqRel);
        }
        for _ in 0..frames - skip {
            self.push(0.0, 0.0);
        }
    }

    /// The frame, or silence if it is not in the buffer (not written yet, or already overwritten).
    pub fn get(&self, frame: i64) -> [f32; 2] {
        let end = self.end();
        // Keep clear of the slots the writer is about to reuse.
        let oldest = (end - self.data.len() as i64 + 4096).max(self.start.load(Ordering::Acquire));
        if frame < oldest || frame >= end {
            return [0.0; 2];
        }
        let slot = self.slot(frame);
        [
            f32::from_bits(slot[0].load(Ordering::Relaxed)),
            f32::from_bits(slot[1].load(Ordering::Relaxed)),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_back_what_was_written_and_silence_elsewhere() {
        let ring = Ring::new(8192);
        ring.restart_at(1_000_000);
        for i in 0..20_000 {
            ring.push(i as f32, -(i as f32));
        }
        assert_eq!(ring.end(), 1_020_000);
        assert_eq!(ring.get(1_019_999), [19_999.0, -19_999.0]);
        assert_eq!(ring.get(1_020_000), [0.0, 0.0], "not written yet");
        assert_eq!(ring.get(1_000_000), [0.0, 0.0], "overwritten long ago");
    }

    #[test]
    fn a_long_silence_clears_old_audio() {
        let ring = Ring::new(8192);
        ring.push_silence(10);
        for _ in 0..100 {
            ring.push(1.0, 1.0);
        }
        ring.push_silence(1_000_000);
        assert_eq!(ring.end(), 1_000_110);
        for frame in 990_000..1_000_110 {
            assert_eq!(ring.get(frame), [0.0, 0.0]);
        }
    }
}
