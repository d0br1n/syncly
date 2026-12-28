//! Turns the shared timeline into the exact samples one speaker needs right now.
//!
//! Each speaker has its own hardware clock. The renderer compares where it is on the timeline with
//! where it should be at the moment its next sample is heard, and nudges its playback rate by a few
//! parts per million to stay there. Known changes, such as moving a delay slider, are applied at
//! once with a short crossfade.

use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use crate::calibrate::Plan;
use crate::clock::{Clock, Line, now};
use crate::live::{GLIDE_MS, GLIDE_MS_PER_SECOND};
use crate::resample::Sinc;
use crate::ring::{RATE, Ring};

/// What all speakers share.
pub struct Shared {
    pub ring: Ring,
    pub clock: Clock,
    /// How far behind the source every speaker plays, in frames, so slow outputs can keep up.
    pub headroom: AtomicI64,
    /// While set, speakers play this instead of the timeline.
    pub plan: Mutex<Option<Arc<Plan>>>,
}

impl Shared {
    pub fn new() -> Self {
        Self {
            // About 10.9 seconds.
            ring: Ring::new(1 << 19),
            clock: Clock::new(),
            headroom: AtomicI64::new((0.15 * RATE) as i64),
            plan: Mutex::new(None),
        }
    }
}

impl Default for Shared {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Channel {
    #[default]
    Stereo,
    Left,
    Right,
    Mono,
}

impl Channel {
    fn from_u8(v: u8) -> Self {
        [Channel::Stereo, Channel::Left, Channel::Right, Channel::Mono][v as usize & 3]
    }
}

/// One speaker's settings and live state, shared between the engine and its audio callback.
#[derive(Default)]
pub struct Control {
    delay_ms: AtomicU32,
    gain: AtomicU32,
    channel: AtomicU8,
    /// Frames the source was late by, the last time this speaker ran dry. The engine clears it.
    pub starved: AtomicI64,
    /// How far ahead of being heard the device asks for sound, in microseconds.
    pub device_latency_us: AtomicI64,
    /// Smoothed distance from the ideal position, in microseconds.
    pub error_us: AtomicI64,
    pub locked: AtomicBool,
    pub failed: AtomicBool,
    /// Corrections made while playing, in ms. They come on top of the delay.
    live_ms: AtomicU32,
    pub trail: Trail,
}

/// More than a minute of blocks, half of which can be read at any time.
const TRAIL: usize = 16_384;

/// One block of sound, as it was handed to the device.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Block {
    /// When its first sample is heard, in seconds, as far as the device can tell. Bluetooth is often wrong
    /// by some milliseconds, and differently every time.
    pub heard_at: f64,
    /// How many samples the speaker had played before.
    pub sample: f64,
    /// Place on the timeline of the first sample, and how much further each next one is.
    pub frame: f64,
    pub step: f64,
    /// The correction made while playing that is in effect at its end, in ms.
    pub live_ms: f64,
}

/// What a speaker has played lately. Written by its audio callback, which never waits, and read by whoever
/// compares it with what the microphone hears.
pub struct Trail {
    blocks: Box<[[AtomicU64; 5]]>,
    written: AtomicUsize,
}

impl Default for Trail {
    fn default() -> Self {
        Self { blocks: (0..TRAIL).map(|_| Default::default()).collect(), written: AtomicUsize::new(0) }
    }
}

impl Trail {
    fn push(&self, block: Block) {
        let n = self.written.load(Ordering::Relaxed);
        let values = [block.heard_at, block.sample, block.frame, block.step, block.live_ms];
        for (slot, value) in self.blocks[n % TRAIL].iter().zip(values) {
            slot.store(value.to_bits(), Ordering::Relaxed);
        }
        self.written.store(n + 1, Ordering::Release);
    }

    /// How many blocks there have been.
    pub fn len(&self) -> usize {
        self.written.load(Ordering::Acquire)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The oldest block that can still be read safely.
    pub fn oldest(&self) -> usize {
        self.len().saturating_sub(TRAIL / 2)
    }

    /// Block number `n`. `None` if it was too long ago or has not been yet.
    pub fn block(&self, n: usize) -> Option<Block> {
        let known = || (self.oldest()..self.len()).contains(&n);
        let read = |i: usize| f64::from_bits(self.blocks[n % TRAIL][i].load(Ordering::Relaxed));
        let block = known().then(|| Block {
            heard_at: read(0),
            sample: read(1),
            frame: read(2),
            step: read(3),
            live_ms: read(4),
        })?;
        // It may have been overwritten meanwhile.
        known().then_some(block)
    }
}

impl Control {
    pub fn set(&self, delay_ms: f32, gain: f32, channel: Channel) {
        self.delay_ms.store(delay_ms.to_bits(), Ordering::Relaxed);
        self.gain.store(gain.to_bits(), Ordering::Relaxed);
        self.channel.store(channel as u8, Ordering::Relaxed);
    }

    pub fn set_live(&self, ms: f32) {
        self.live_ms.store(ms.to_bits(), Ordering::Relaxed);
    }

    pub fn channel(&self) -> Channel {
        Channel::from_u8(self.channel.load(Ordering::Relaxed))
    }
}

/// How long the loop watches the device before it starts playing.
const SETTLE_SECONDS: f64 = 0.4;
/// A step this large between two blocks means the device is not running steadily yet.
const UNSETTLED_FRAMES: f64 = 0.015 * RATE;
const CROSSFADE_FRAMES: u32 = 480;
/// Beyond this the position is corrected with a jump instead of a rate change.
const JUMP_FRAMES: f64 = 0.008 * RATE;
/// Loop tuning: natural frequency about 0.02 Hz, critically damped, behind a 1 s low-pass.
const KP: f64 = 0.25;
const KI: f64 = 0.0158;
const SMOOTHING_SECONDS: f64 = 1.0;
/// 0.2 %: about three cents of pitch, and far more than any real clock is off by.
const MAX_CORRECTION: f64 = 2e-3;
/// About -74 dB: inaudible, but keeps speakers from sleeping, which would change their lag.
const KEEP_AWAKE_LEVEL: f32 = 2e-4;

pub struct Renderer {
    shared: Arc<Shared>,
    control: Arc<Control>,
    index: usize,
    device_rate: f64,
    sinc: Sinc,
    line: Line,
    plan: Option<Arc<Plan>>,
    /// Timeline position of the next output sample.
    pos: f64,
    /// Samples handed to the device so far.
    sample: f64,
    /// `headroom + delay + live` in effect, in frames.
    offset: f64,
    /// How much of `Control::live_ms` is in effect.
    live_ms: f64,
    settle: Option<Settle>,
    started: bool,
    smoothed: f64,
    integral: f64,
    fade: Option<(f64, u32)>,
    gain: f32,
    noise: u32,
}

/// Averages the distance from the target for a moment before acting on it.
#[derive(Default)]
struct Settle {
    seconds: f64,
    sum: f64,
    count: u32,
    /// The latest distance.
    last: f64,
    /// Whether audio keeps playing meanwhile. Not at the start, when the position means nothing.
    audible: bool,
}

impl Renderer {
    pub fn new(shared: Arc<Shared>, control: Arc<Control>, index: usize, device_rate: f64) -> Self {
        let line = shared.clock.get();
        Self {
            shared,
            control,
            index,
            device_rate,
            sinc: Sinc::new(RATE / device_rate),
            line,
            plan: None,
            pos: 0.0,
            sample: 0.0,
            offset: 0.0,
            live_ms: 0.0,
            settle: None,
            started: false,
            smoothed: 0.0,
            integral: 0.0,
            fade: None,
            gain: 0.0,
            noise: 1,
        }
    }

    /// Fill `out` (interleaved stereo). `heard_at` is when its first frame leaves the device.
    pub fn render(&mut self, out: &mut [f32], heard_at: f64) {
        let ahead = ((heard_at - now()) * 1e6) as i64;
        self.control.device_latency_us.store(ahead, Ordering::Relaxed);
        let frames = out.len() / 2;
        let dt = frames as f64 / self.device_rate;
        if let Some(line) = self.shared.clock.try_get() {
            self.line = line;
        }
        if let Ok(plan) = self.shared.plan.try_lock()
            && plan.as_ref().map(Arc::as_ptr) != self.plan.as_ref().map(Arc::as_ptr)
        {
            self.plan = plan.clone();
        }

        // During calibration every speaker plays undelayed, so what the microphone hears is each
        // speaker's own lag.
        let wanted_live = f64::from(f32::from_bits(self.control.live_ms.load(Ordering::Relaxed)));
        let ahead_ms = wanted_live - self.live_ms;
        let mut glided = 0.0;
        if self.plan.is_some() || !self.started || ahead_ms.abs() > GLIDE_MS + 0.01 {
            self.live_ms = wanted_live;
        } else if ahead_ms != 0.0 {
            let most = GLIDE_MS_PER_SECOND * dt;
            glided = ahead_ms.clamp(-most, most) * RATE / 1000.0;
            self.live_ms += ahead_ms.clamp(-most, most);
        }
        let delay_ms = f64::from(f32::from_bits(self.control.delay_ms.load(Ordering::Relaxed))) + self.live_ms;
        let delay = if self.plan.is_some() { 0.0 } else { delay_ms * RATE / 1000.0 };
        let offset = self.shared.headroom.load(Ordering::Relaxed) as f64 + delay;
        // Played a little slower or faster instead of jumping, so this is no news to the loop.
        self.offset += glided;
        let target = self.line.frame_at(heard_at) - offset;
        let playing = self.follow(target, offset, dt);

        let nominal = RATE / self.device_rate;
        let correction = ((KP * self.smoothed + self.integral) / RATE).clamp(-MAX_CORRECTION, MAX_CORRECTION);
        let step = nominal * (1.0 + correction) - glided / frames.max(1) as f64;

        let (wanted_gain, channel) = if self.plan.is_some() {
            (1.0, Channel::Mono)
        } else {
            (
                f32::from_bits(self.control.gain.load(Ordering::Relaxed)),
                Channel::from_u8(self.control.channel.load(Ordering::Relaxed)),
            )
        };
        let wanted_gain = if playing { wanted_gain } else { 0.0 };
        let glide = 1.0 - (-1.0 / (0.01 * self.device_rate)).exp() as f32;

        if playing {
            let (sample, frame, live_ms) = (self.sample, self.pos, self.live_ms);
            self.control.trail.push(Block { heard_at, sample, frame, step, live_ms });
        }
        self.sample += frames as f64;
        for frame in out.as_chunks_mut::<2>().0 {
            self.gain += (wanted_gain - self.gain) * glide;
            let mut s = self.fetch(self.pos);
            if let Some((old, left)) = self.fade {
                let old_sample = self.fetch(old);
                let mix = left as f32 / CROSSFADE_FRAMES as f32;
                s = [0, 1].map(|c| s[c] + (old_sample[c] - s[c]) * mix);
                self.fade = (left > 1).then_some((old + step, left - 1));
            }
            self.pos += step;
            let mono = (s[0] + s[1]) * 0.5;
            let s = match channel {
                Channel::Stereo => s,
                Channel::Left => [s[0]; 2],
                Channel::Right => [s[1]; 2],
                Channel::Mono => [mono; 2],
            };
            self.noise ^= self.noise << 13;
            self.noise ^= self.noise >> 17;
            self.noise ^= self.noise << 5;
            let hiss = (self.noise as i32 as f32 / i32::MAX as f32) * KEEP_AWAKE_LEVEL;
            for (c, sample) in frame.iter_mut().enumerate() {
                *sample = (s[c] * self.gain + hiss).clamp(-1.0, 1.0);
            }
        }

        if self.plan.is_none() {
            let missing = self.pos as i64 + Sinc::LOOKAHEAD - self.shared.ring.end();
            if missing > 0 {
                self.control.starved.fetch_max(missing, Ordering::Relaxed);
            }
        }
        self.control.error_us.store((self.smoothed / RATE * 1e6) as i64, Ordering::Relaxed);
        self.control.locked.store(playing, Ordering::Relaxed);
    }

    /// Update the loop. Returns whether the position is settled enough to be heard.
    fn follow(&mut self, target: f64, offset: f64, dt: f64) -> bool {
        if !self.started {
            self.started = true;
            self.pos = target;
            self.offset = offset;
            self.settle = Some(Settle::default());
        }
        if (self.offset - offset).abs() > 1e-6 {
            // A change we made ourselves is known exactly, so the loop never has to discover it.
            self.jump(self.offset - offset);
            self.offset = offset;
        }

        let error = target - self.pos;
        if let Some(settle) = &mut self.settle {
            if settle.count > 0 && (error - settle.last).abs() > UNSETTLED_FRAMES {
                // Devices ask for the first blocks before they really start, so start over.
                *settle = Settle { audible: settle.audible, ..Settle::default() };
            }
            settle.last = error;
            settle.sum += error;
            settle.count += 1;
            settle.seconds += dt;
            let audible = settle.audible;
            if settle.seconds < SETTLE_SECONDS {
                return audible;
            }
            let distance = settle.sum / settle.count as f64;
            self.settle = None;
            self.smoothed = 0.0;
            self.jump(distance);
            return true;
        }

        self.smoothed += (error - self.smoothed) * (1.0 - (-dt / SMOOTHING_SECONDS).exp());
        if self.smoothed.abs() > JUMP_FRAMES {
            // The device skipped or stalled. Measure where it is now, then jump there.
            self.settle = Some(Settle { audible: true, ..Settle::default() });
            self.smoothed = 0.0;
            return true;
        }
        let limit = MAX_CORRECTION * RATE;
        self.integral = (self.integral + KI * self.smoothed * dt).clamp(-limit, limit);
        true
    }

    fn jump(&mut self, frames: f64) {
        self.fade = Some((self.pos, CROSSFADE_FRAMES));
        self.pos += frames;
    }

    fn fetch(&self, pos: f64) -> [f32; 2] {
        match &self.plan {
            Some(plan) => self.sinc.at(pos, |f| [plan.sample(self.index, f); 2]),
            None => self.sinc.at(pos, |f| self.shared.ring.get(f)),
        }
    }
}

#[cfg(test)]
impl Renderer {
    pub fn position(&self) -> f64 {
        self.pos
    }

    pub fn offset_frames(&self) -> f64 {
        self.offset
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sim::{Room, Speaker};

    #[test]
    fn small_live_corrections_glide_and_large_ones_jump() {
        let mut room = Room::new(vec![Speaker { jitter: 0.0, ..Speaker::default() }], 5);
        room.run(5.0, |_, _, _| {});
        let headroom = room.shared.headroom.load(Ordering::Relaxed) as f64;
        let behind = |room: &Room| (room.speakers[0].2.offset_frames() - headroom) / RATE * 1000.0;
        room.speakers[0].1.set_live(0.8);
        let mut worst = 0.0f64;
        room.run(5.2, |_, _, ms| worst = worst.max(ms.abs()));
        assert!((0.3..0.5).contains(&behind(&room)), "{} ms after 0.2 s at 2 ms/s", behind(&room));
        room.run(6.0, |_, _, ms| worst = worst.max(ms.abs()));
        assert!((behind(&room) - 0.8).abs() < 1e-3 && worst < 0.1, "{} ms, off by {worst} ms", behind(&room));
        room.speakers[0].1.set_live(-14.2);
        room.run(6.02, |_, _, _| {});
        assert!((behind(&room) + 14.2).abs() < 1e-3, "{} ms at once", behind(&room));
        let trail = &room.speakers[0].1.trail;
        let [before, last] = [2, 1].map(|n| trail.block(trail.len() - n).unwrap());
        assert_eq!(last.sample, before.sample + 480.0);
        assert!((last.frame - before.frame - 480.0 * before.step).abs() < 1e-6, "one block follows the other");
        assert!((last.heard_at * RATE - last.frame - headroom + 14.2 * 48.0).abs() < 1.0);
    }

    #[test]
    fn speakers_with_wrong_clocks_stay_together() {
        let mut room = Room::new(
            vec![
                Speaker { ppm: 150.0, jitter: 0.006, ..Speaker::default() },
                Speaker { ppm: -120.0, rate: 44_100.0, reported: 0.18, ..Speaker::default() },
            ],
            1,
        );
        let mut worst = [0.0f64; 2];
        // Uncorrected they would be 81 ms apart by the end.
        room.run(300.0, |i, time, ms| {
            if time > 60.0 {
                worst[i] = worst[i].max(ms.abs());
            }
        });
        println!("worst error after settling: {worst:?} ms");
        assert!(worst.iter().all(|w| *w < 0.5), "{worst:?}");
    }

    #[test]
    fn nothing_is_heard_until_a_device_that_starts_late_is_in_place() {
        let mut room = Room::new(vec![Speaker::default()], 7);
        // The first blocks are requested right away, but sound only starts 0.3 s later.
        room.run(0.1, |_, _, _| {});
        room.speakers[0].0.reported += 0.3;
        let control = room.speakers[0].1.clone();
        room.run(4.0, |_, time, ms| {
            let audible = control.locked.load(Ordering::Relaxed);
            assert!(!audible || ms.abs() < 2.0, "audible {ms} ms out of place at {time} s");
        });
        assert!(control.locked.load(Ordering::Relaxed));
    }

    #[test]
    fn a_delay_change_is_exact_and_immediate() {
        let mut room = Room::new(vec![Speaker::default()], 2);
        room.run(30.0, |_, _, _| {});
        let before = room.speakers[0].2.position();
        room.speakers[0].1.set(137.0, 1.0, Channel::Stereo);
        let mut errors = vec![];
        room.run(30.5, |_, _, ms| errors.push(ms));
        let moved = 0.5 * RATE - (room.speakers[0].2.position() - before);
        assert!((moved / RATE * 1000.0 - 137.0).abs() < 0.5, "moved {moved} frames");
        assert!(errors.iter().all(|e| e.abs() < 1.0), "{errors:?}");
    }

    #[test]
    fn recovers_when_the_device_stalls() {
        let mut room = Room::new(vec![Speaker::default()], 3);
        room.run(20.0, |_, _, _| {});
        // The device loses 100 ms: from now on everything is heard that much later.
        room.speakers[0].0.reported += 0.1;
        let mut last = 0.0f64;
        room.run(25.0, |_, time, ms| {
            if time > 22.0 {
                last = last.max(ms.abs());
            }
        });
        assert!(last < 1.0, "still {last} ms off two seconds later");
    }
}
