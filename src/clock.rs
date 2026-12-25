//! Which timeline frame belongs to which moment.

use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use crate::ring::RATE;

/// Seconds since the program started. Every device callback is dated with this one clock.
pub fn now() -> f64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    EPOCH.get_or_init(Instant::now).elapsed().as_secs_f64()
}

/// A straight line from time to timeline frames.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Line {
    pub time: f64,
    pub frame: f64,
    pub rate: f64,
}

impl Line {
    pub fn frame_at(&self, time: f64) -> f64 {
        self.frame + (time - self.time) * self.rate
    }

    pub fn time_of(&self, frame: f64) -> f64 {
        self.time + (frame - self.frame) / self.rate
    }
}

/// The timeline's current line, shared with the audio callbacks.
pub struct Clock(Mutex<State>);

struct State {
    line: Line,
    held: bool,
}

impl Clock {
    pub fn new() -> Self {
        Self(Mutex::new(State { line: Line { time: now(), frame: 0.0, rate: RATE }, held: false }))
    }

    pub fn get(&self) -> Line {
        self.0.lock().unwrap().line
    }

    /// Follow a source that has its own clock. Ignored while held.
    pub fn follow(&self, line: Line) {
        let mut state = self.0.lock().unwrap();
        if !state.held {
            state.line = line;
        }
    }

    /// For audio callbacks: never waits. `None` means "keep using the line you have".
    pub fn try_get(&self) -> Option<Line> {
        self.0.try_lock().ok().map(|state| state.line)
    }

    /// Run on the computer's own clock from here on, without a jump. `held` also keeps sources
    /// from steering it, so a measurement sees one straight line.
    pub fn free_run(&self, held: bool) {
        let time = now();
        let mut state = self.0.lock().unwrap();
        state.line = Line { time, frame: state.line.frame_at(time), rate: RATE };
        state.held = held;
    }
}

impl Default for Clock {
    fn default() -> Self {
        Self::new()
    }
}

/// Recovers a steady line from the jittery arrival times of captured blocks
/// (a second-order delay-locked loop, after F. Adriaensen, "Using a DLL to filter time").
pub struct BlockClock {
    line: Option<Line>,
}

impl BlockClock {
    /// Slow enough to iron out jitter, fast enough to follow a real clock.
    const BANDWIDTH_HZ: f64 = 0.02;

    pub fn new() -> Self {
        Self { line: None }
    }

    /// `end_frame` is the frame number just after the block, `time` when it arrived. Returns
    /// `None` when the block is too far from where it should be, meaning audio went missing.
    pub fn block(&mut self, time: f64, end_frame: f64) -> Option<Line> {
        let Some(line) = &mut self.line else {
            let line = Line { time, frame: end_frame, rate: RATE };
            self.line = Some(line);
            return Some(line);
        };
        let error = end_frame - line.frame_at(time);
        if error.abs() > 0.1 * RATE {
            return None;
        }
        let dt = (time - line.time).clamp(0.0, 0.25);
        let omega = std::f64::consts::TAU * Self::BANDWIDTH_HZ;
        let frame = line.frame_at(time) + (std::f64::consts::SQRT_2 * omega * dt).min(1.0) * error;
        let rate = (line.rate + omega * omega * dt * error).clamp(RATE * 0.998, RATE * 1.002);
        *line = Line { time, frame, rate };
        Some(*line)
    }
}

impl Default for BlockClock {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_clock_irons_out_jitter_and_finds_the_true_rate() {
        let mut clock = BlockClock::new();
        let true_rate = RATE * (1.0 + 120e-6);
        let mut noise = 12345u64;
        let mut worst = 0.0f64;
        for i in 1..12_000 {
            noise = noise.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let jitter = (noise >> 40) as f64 / (1u64 << 24) as f64 * 0.008;
            let time = i as f64 * 0.01;
            let line = clock.block(time + jitter, true_rate * time).unwrap();
            if i > 6000 {
                let ideal = true_rate * (time - 0.004);
                worst = worst.max((line.frame_at(time) - ideal).abs() / RATE * 1000.0);
            }
        }
        // All speakers share this line, so what is left moves them together, not apart.
        assert!(worst < 1.0, "worst error {worst} ms with 8 ms of jitter");
    }

    #[test]
    fn missing_audio_is_reported() {
        let mut clock = BlockClock::new();
        assert!(clock.block(0.0, 480.0).is_some());
        assert!(clock.block(0.01, 960.0).is_some());
        assert!(clock.block(2.0, 1440.0).is_none());
    }
}
