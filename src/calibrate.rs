//! Measures how late each speaker is by playing a chirp through one after another and finding the
//! chirps in a microphone recording.
//!
//! Only the differences between speakers matter, so nothing here depends on the microphone's own
//! latency. Speakers take turns over several rounds and are only ever compared within a round: if the
//! computer stutters or the microphone loses some samples, everything after that shifts, but it
//! shifts for all speakers alike.

use std::f64::consts::TAU;

use rustfft::{FftPlanner, num_complex::Complex};

use crate::clock::Line;
use crate::ring::RATE;

/// Wide enough for a sharp peak, narrow enough for small speakers and lossy Bluetooth codecs.
const LOW_HZ: f64 = 800.0;
const HIGH_HZ: f64 = 8_000.0;
const CHIRP_SECONDS: f64 = 0.15;
const CHIRP_LEVEL: f64 = 0.5;
/// Long enough for the slowest speaker's chirp to die away before the next one plays.
const SLOT_SECONDS: f64 = 1.3;
const ROUNDS: usize = 5;
/// Rounds that have to agree with each other.
const AGREEING: usize = ROUNDS / 2 + 1;
/// Many speakers sleep during silence and swallow the first moments after it.
const WAKE_SECONDS: f64 = 2.0;
const WAKE_GAP_SECONDS: f64 = 0.8;
/// Lags searched, relative to when the chirp should be heard. Below zero because the start of the
/// recording is only known roughly.
const EARLIEST: f64 = -0.2;
const LATEST: f64 = 0.95;
/// A chirp must stand out from the background by this much (20 dB).
const MIN_PEAK_TO_NOISE: f64 = 10.0;
/// A reflection can be louder than the direct sound but never earlier, so an earlier peak wins if
/// it is at least this strong and within the time a room reflection takes.
const DIRECT_RATIO: f64 = 0.35;
const REFLECTION_SECONDS: f64 = 0.02;
/// Rounds agree when no speaker's place among the others differs by more than this.
const TOLERANCE_MS: f64 = 2.0;

/// What to play during a measurement, on every speaker.
pub struct Plan {
    /// Timeline frame at which the wake-up sound starts.
    start: i64,
    /// Speaker index for each turn within a round.
    order: Vec<usize>,
    /// Turns alternate between these, so a very late speaker is not mistaken for the next one.
    chirps: [Vec<f32>; 2],
}

impl Plan {
    pub fn new(start: i64, order: Vec<usize>) -> Self {
        let chirps = chirps(RATE).map(|c| c.iter().map(|c| (c.re * CHIRP_LEVEL) as f32).collect());
        Self { start, order, chirps }
    }

    fn slot_frames() -> i64 {
        (SLOT_SECONDS * RATE) as i64
    }

    fn first_slot(&self) -> i64 {
        self.start + ((WAKE_SECONDS + WAKE_GAP_SECONDS) * RATE) as i64
    }

    /// The first frame after everything has been played.
    pub fn end(&self) -> i64 {
        self.first_slot() + Self::slot_frames() * (ROUNDS * self.order.len()) as i64
    }

    pub fn sample(&self, speaker: usize, frame: i64) -> f32 {
        let since_start = frame - self.start;
        if since_start < 0 || frame >= self.end() {
            return 0.0;
        }
        let t = since_start as f64 / RATE;
        if t < WAKE_SECONDS {
            // A soft chord that fades in and out.
            let swell = (std::f64::consts::PI * t / WAKE_SECONDS).sin();
            let tone = (TAU * 440.0 * t).sin() + (TAU * 554.37 * t).sin() + (TAU * 659.25 * t).sin();
            return (0.05 * swell * tone) as f32;
        }
        let since_slots = frame - self.first_slot();
        if since_slots < 0 {
            return 0.0;
        }
        let turn = (since_slots / Self::slot_frames()) as usize;
        if self.order[turn % self.order.len()] != speaker {
            return 0.0;
        }
        let i = (since_slots % Self::slot_frames()) as usize;
        self.chirps[turn % 2].get(i).copied().unwrap_or(0.0)
    }
}

/// A logarithmic sweep with soft edges, rising and falling. They are analytic signals, so matching
/// them yields an envelope.
fn chirps(rate: f64) -> [Vec<Complex<f64>>; 2] {
    let n = (CHIRP_SECONDS * rate) as usize;
    let ratio = (HIGH_HZ / LOW_HZ).ln();
    let rising: Vec<_> = (0..n)
        .map(|i| {
            let x = i as f64 / n as f64;
            let phase = TAU * LOW_HZ * CHIRP_SECONDS / ratio * ((x * ratio).exp() - 1.0);
            let edge = (x.min(1.0 - x) / 0.15).min(1.0);
            let taper = 0.5 - 0.5 * (std::f64::consts::PI * edge).cos();
            Complex::from_polar(taper, phase)
        })
        .collect();
    let falling = rising.iter().rev().map(|c| c.conj()).collect();
    [rising, falling]
}

/// A microphone recording. `start` is the time of its first sample, give or take 0.1 s.
pub struct Recording {
    pub samples: Vec<f32>,
    pub rate: f64,
    pub start: f64,
}

impl Recording {
    pub fn new(rate: f64) -> Self {
        Self { samples: vec![], rate, start: f64::INFINITY }
    }

    /// Add a block that arrived at `time`. Blocks can be late, for example when a microphone
    /// starts with a backlog, but never early. So the most prompt one dates the recording.
    pub fn add(&mut self, block: impl IntoIterator<Item = f32>, time: f64) {
        self.samples.extend(block);
        self.start = self.start.min(time - self.samples.len() as f64 / self.rate);
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Lag {
    /// Later than the fastest speaker by `ms`, with rounds agreeing to within `spread_ms`.
    Measured {
        ms: f64,
        spread_ms: f64,
    },
    NotHeard,
    /// Heard, but at a different lag each round.
    Unsteady,
}

/// How long to hold each speaker back so that all match the slowest. Delays only mean something
/// together, so there are none unless every speaker was measured.
pub fn delays(lags: &[Lag]) -> Option<Vec<f64>> {
    let late: Option<Vec<f64>> =
        lags.iter().map(|lag| if let Lag::Measured { ms, .. } = lag { Some(*ms) } else { None }).collect();
    let late = late?;
    let slowest = late.iter().copied().fold(0.0, f64::max);
    Some(late.iter().map(|ms| slowest - ms).collect())
}

/// The lag of each speaker in the plan's order. `headroom` is the offset all speakers played with.
pub fn measure(plan: &Plan, line: Line, headroom: f64, rec: &Recording) -> Vec<Lag> {
    let speakers = plan.order.len();
    let finder = Finder::new(rec.rate);
    // For each round and speaker, how late its chirp arrived, in ms.
    let mut rounds = vec![vec![None; speakers]; ROUNDS];
    for turn in 0..ROUNDS * speakers {
        let frame = plan.first_slot() + Plan::slot_frames() * turn as i64;
        let due = line.time_of(frame as f64 + headroom) - rec.start;
        rounds[turn / speakers][turn % speakers] = finder.find(&rec.samples, due, turn).map(|lag| lag * 1000.0);
    }

    // The microphone's clock runs a little fast or slow, which would make later turns in a round look
    // later. The middle value is safe from the odd jump.
    let mut steps: Vec<f64> = rounds
        .windows(2)
        .flat_map(|pair| pair[0].iter().zip(&pair[1]).filter_map(|(a, b)| Some((*b)? - (*a)?)))
        .map(|step| step / speakers as f64)
        .collect();
    steps.sort_by(f64::total_cmp);
    // No two sound cards differ by more than a few hundred parts per million.
    let limit = SLOT_SECONDS * 1000.0 * 5e-4;
    let drift = steps.get(steps.len() / 2).map_or(0.0, |s| s.clamp(-limit, limit));
    for round in &mut rounds {
        for (turn, lag) in round.iter_mut().enumerate() {
            *lag = lag.map(|ms| ms - drift * turn as f64);
        }
    }

    let heard = |s: usize| rounds.iter().filter(|r| r[s].is_some()).count() >= AGREEING;
    let all_heard: Vec<usize> = (0..speakers).filter(|s| heard(*s)).collect();
    // Two that agree with each other are both steady. One that agrees with nobody is not.
    let steady: Vec<usize> = all_heard
        .iter()
        .copied()
        .filter(|a| all_heard.len() == 1 || all_heard.iter().any(|b| a != b && agree(&rounds, &[*a, *b]).is_some()))
        .collect();
    let result = agree(&rounds, &steady);
    (0..speakers)
        .map(|s| match (heard(s), &result, steady.iter().position(|m| *m == s)) {
            (false, ..) => Lag::NotHeard,
            (true, Some((late, spread)), Some(i)) => {
                let fastest = late.iter().copied().fold(f64::INFINITY, f64::min);
                Lag::Measured { ms: late[i] - fastest, spread_ms: spread[i] }
            }
            _ => Lag::Unsteady,
        })
        .collect()
}

/// How late each member is compared with the others, and by how much the rounds differ about it.
/// `None` unless most rounds tell the same story, the last one included: a lag that changed on the
/// way is no longer the lag they have.
fn agree(rounds: &[Vec<Option<f64>>], members: &[usize]) -> Option<(Vec<f64>, Vec<f64>)> {
    let relative = |round: &Vec<Option<f64>>| {
        let late: Option<Vec<f64>> = members.iter().map(|m| round[*m]).collect();
        let late = late?;
        let mean = late.iter().sum::<f64>() / late.len().max(1) as f64;
        Some(late.iter().map(|ms| ms - mean).collect::<Vec<f64>>())
    };
    let last = relative(rounds.last()?)?;
    let same = |r: &Vec<f64>| r.iter().zip(&last).all(|(a, b)| (a - b).abs() <= TOLERANCE_MS);
    let agreeing: Vec<Vec<f64>> = rounds.iter().filter_map(relative).filter(same).collect();
    if agreeing.len() < AGREEING {
        return None;
    }
    let mean = |i: usize| agreeing.iter().map(|r| r[i]).sum::<f64>() / agreeing.len() as f64;
    let late: Vec<f64> = (0..members.len()).map(mean).collect();
    let spread = (0..members.len()).map(|i| agreeing.iter().map(|r| (r[i] - late[i]).abs()).fold(0.0, f64::max));
    let spread = spread.collect();
    Some((late, spread))
}

/// Matched filter for the chirps.
struct Finder {
    rate: f64,
    size: usize,
    templates: [Vec<Complex<f64>>; 2],
}

impl Finder {
    fn new(rate: f64) -> Self {
        let size = (((LATEST - EARLIEST + CHIRP_SECONDS) * rate) as usize + 1).next_power_of_two();
        let templates = chirps(rate).map(|mut chirp| {
            chirp.resize(size, Complex::default());
            FftPlanner::new().plan_fft_forward(size).process(&mut chirp);
            chirp
        });
        Self { rate, size, templates }
    }

    /// How long after `due` (seconds into the recording) this turn's chirp arrives.
    fn find(&self, samples: &[f32], due: f64, turn: usize) -> Option<f64> {
        let first = ((due + EARLIEST) * self.rate).round() as i64;
        let lags = ((LATEST - EARLIEST) * self.rate) as usize;
        let span = lags + (CHIRP_SECONDS * self.rate) as usize;
        let mut buf: Vec<Complex<f64>> = (0..self.size as i64)
            .map(|i| {
                let inside = i < span as i64;
                let s = usize::try_from(first + i).ok().filter(|_| inside).and_then(|i| samples.get(i));
                Complex::new(s.copied().unwrap_or(0.0) as f64, 0.0)
            })
            .collect();
        let mut planner = FftPlanner::new();
        planner.plan_fft_forward(self.size).process(&mut buf);
        for (b, t) in buf.iter_mut().zip(&self.templates[turn % 2]) {
            *b *= t.conj();
        }
        planner.plan_fft_inverse(self.size).process(&mut buf);
        let env: Vec<f64> = buf[..lags].iter().map(|c| c.norm()).collect();

        let (top, &peak) = env.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1))?;
        let mut sorted = env.clone();
        let noise = *sorted.select_nth_unstable_by(lags / 2, f64::total_cmp).1;
        if peak <= 0.0 || peak < noise * MIN_PEAK_TO_NOISE {
            return None;
        }
        let from = top.saturating_sub((REFLECTION_SECONDS * self.rate) as usize).max(1);
        let floor = (peak * DIRECT_RATIO).max(noise * MIN_PEAK_TO_NOISE * 0.5);
        let direct =
            (from..top).find(|&i| env[i] >= floor && env[i] >= env[i - 1] && env[i] >= env[i + 1]).unwrap_or(top);
        Some((first + direct as i64) as f64 / self.rate - due)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::sim::{Room, Speaker};

    const HIDDEN: [f64; 3] = [0.040, 0.215, 0.330];

    fn mixed_brands() -> Vec<Speaker> {
        vec![
            Speaker {
                hidden: HIDDEN[0],
                ppm: 80.0,
                echoes: vec![(0.004, 0.6), (0.011, 0.5), (0.023, 0.3)],
                ..Speaker::default()
            },
            Speaker {
                hidden: HIDDEN[1],
                ppm: -60.0,
                rate: 44_100.0,
                reported: 0.12,
                level: 0.4,
                // Facing the wall: the reflection is louder than the direct sound.
                echoes: vec![(0.006, 1.6), (0.017, 0.7)],
                ..Speaker::default()
            },
            Speaker { hidden: HIDDEN[2], jitter: 0.006, level: 0.7, echoes: vec![(0.009, 0.9)], ..Speaker::default() },
        ]
    }

    /// Plays the chirps and returns what the microphone recorded, with what is needed to measure it.
    fn listen(room: &mut Room, noise: f64) -> (Arc<Plan>, f64, Recording) {
        room.run(8.0, |_, _, _| {});
        let plan = room.play_plan(8.5);
        let headroom = room.shared.headroom.load(std::sync::atomic::Ordering::Relaxed) as f64;
        let end = plan.end() as f64 / RATE + 1.0;
        room.run(end, |_, _, _| {});
        let rec = room.record(RECORDING_START, end - 0.4, 45.0, noise);
        *room.shared.plan.lock().unwrap() = None;
        (plan, headroom, rec)
    }

    fn calibrate(room: &mut Room, noise: f64) -> Vec<Lag> {
        let (plan, headroom, rec) = listen(room, noise);
        measure(&plan, room.shared.clock.get(), headroom, &rec)
    }

    const RECORDING_START: f64 = 8.1;

    /// Where in the recording this moment is.
    fn sample_at(seconds: f64) -> usize {
        ((seconds - RECORDING_START) * 48_000.0) as usize
    }

    #[test]
    fn finds_each_speakers_lag_despite_echoes_and_noise() {
        for (seed, noise) in [(1, 0.002), (2, 0.02), (3, 0.06)] {
            let mut room = Room::new(mixed_brands(), seed);
            let lags = calibrate(&mut room, noise);
            println!("noise {noise}: {lags:?}");
            // Late callbacks look like device latency, so on average they are compensated for.
            let truths = mixed_brands().iter().map(|s| s.hidden - s.jitter / 2.0).collect::<Vec<_>>();
            for (lag, truth) in lags.iter().zip(&truths) {
                let Lag::Measured { ms, .. } = lag else { panic!("{lags:?}") };
                let truth = (truth - truths[0]) * 1000.0;
                assert!((ms - truth).abs() < 1.0, "measured {ms}, really {truth}");
            }
        }
    }

    #[test]
    fn delays_are_all_or_nothing() {
        let late = |ms| Lag::Measured { ms, spread_ms: 0.1 };
        assert_eq!(delays(&[late(0.0), late(185.0), late(70.0)]), Some(vec![185.0, 0.0, 115.0]));
        // Otherwise the speakers that were heard would lose the delay that matched the other one.
        assert_eq!(delays(&[late(0.0), Lag::NotHeard, late(70.0)]), None);
        assert_eq!(delays(&[late(0.0), Lag::Unsteady]), None);
    }

    #[test]
    fn a_backlog_does_not_shift_the_recording() {
        let mut recording = Recording::new(1000.0);
        // One second of old sound arrives at once, then blocks arrive on time or a little late.
        for _ in 0..10 {
            recording.add([0.0; 100], 6.0);
        }
        for i in 1..=20 {
            recording.add([0.0; 100], 6.0 + i as f64 * 0.1 + if i % 3 == 0 { 0.0 } else { 0.02 });
        }
        assert!((recording.start - 5.0).abs() < 1e-9, "{}", recording.start);
    }

    // In the next two tests chirps start 11.3 s in, a round takes 3.9 s, and the fifth and last one
    // starts at 26.9 s.

    #[test]
    fn a_stutter_while_measuring_does_not_shift_one_speaker_against_another() {
        let mut room = Room::new(mixed_brands(), 9);
        let (plan, headroom, rec) = listen(&mut room, 0.01);
        for at in [12.0, 14.0, 16.5, 19.0, 21.0, 22.5, 25.5, 28.0] {
            let mut samples = rec.samples.clone();
            samples.drain(sample_at(at)..sample_at(at + 0.25));
            let lost = Recording { samples, ..rec };
            let lags = measure(&plan, room.shared.clock.get(), headroom, &lost);
            let measured = delays(&lags);
            // In the last round it has to be measured again. Being wrong is never an option.
            assert!(measured.is_some() || at > 26.9, "250 ms lost at {at} s: {lags:?}");
            for (delay, truth) in measured.iter().flatten().zip([288.5, 113.5, 0.0]) {
                assert!((delay - truth).abs() < 1.5, "250 ms lost at {at} s: {lags:?}");
            }
        }
    }

    #[test]
    fn a_speaker_whose_lag_changes_meanwhile_is_never_measured_wrong() {
        let mut room = Room::new(mixed_brands(), 10);
        let (plan, headroom, before) = listen(&mut room, 0.01);
        // From some moment on, the second speaker is 40 ms later.
        room.speakers[1].0.hidden += 0.04;
        let end = RECORDING_START + before.samples.len() as f64 / 48_000.0;
        let after = room.record(RECORDING_START, end, 45.0, 0.01);
        for at in [14.0, 17.0, 21.0, 25.0, 28.0] {
            let cut = sample_at(at);
            let samples = [&before.samples[..cut], &after.samples[cut..]].concat();
            let changed = Recording { samples, ..before };
            let lags = measure(&plan, room.shared.clock.get(), headroom, &changed);
            match lags[1] {
                // Early changes leave enough rounds to measure the new lag.
                Lag::Measured { ms, .. } => assert!((ms - 215.0).abs() < 1.5, "changed at {at} s: {lags:?}"),
                _ => assert_eq!(lags[1], Lag::Unsteady, "changed at {at} s: {lags:?}"),
            }
        }
    }

    #[test]
    fn a_silent_speaker_is_reported_not_guessed() {
        let mut speakers = mixed_brands();
        speakers[1].level = 0.0;
        let lags = calibrate(&mut Room::new(speakers, 4), 0.02);
        assert_eq!(lags[1], Lag::NotHeard);
        assert!(matches!(lags[0], Lag::Measured { .. }) && matches!(lags[2], Lag::Measured { .. }), "{lags:?}");
    }

    #[test]
    fn a_speaker_later_than_a_whole_turn_is_not_mistaken_for_another() {
        for late in [1.2, 1.4, 2.0] {
            let mut speakers = mixed_brands();
            speakers[1].hidden = late;
            let lags = calibrate(&mut Room::new(speakers, 8), 0.01);
            assert!(matches!(lags[1], Lag::NotHeard | Lag::Unsteady), "{late} s late: {lags:?}");
            let Lag::Measured { ms, .. } = lags[2] else { panic!("{late} s late: {lags:?}") };
            assert!((ms - 288.5).abs() < 1.0, "{late} s late: {lags:?}");
        }
    }

    #[test]
    fn a_silent_room_measures_nothing() {
        let mut speakers = mixed_brands();
        speakers.iter_mut().for_each(|s| s.level = 0.0);
        let lags = calibrate(&mut Room::new(speakers, 5), 0.02);
        assert_eq!(lags, vec![Lag::NotHeard; 3]);
    }

    /// The whole promise: measure, apply, and one click is then heard once.
    #[test]
    fn after_calibration_a_click_arrives_from_all_speakers_together() {
        let mut room = Room::new(mixed_brands(), 6);
        let spread = |room: &mut Room, at: f64| {
            let click = (at * RATE) as i64;
            room.shared.ring.restart_at(click - 48_000);
            for f in click - 48_000..click + 96_000 {
                let s = if (click..click + 24).contains(&f) { 0.9 } else { 0.0 };
                room.shared.ring.push(s, s);
            }
            room.run(at + 1.5, |_, _, _| {});
            let arrivals: Vec<f64> = (0..3)
                .map(|i| {
                    let levels: Vec<f64> = room.speakers.iter().map(|s| s.0.level).collect();
                    let echoes = std::mem::take(&mut room.speakers[i].0.echoes);
                    (0..3).filter(|j| *j != i).for_each(|j| room.speakers[j].0.level = 0.0);
                    let rec = room.record(at, at + 1.4, 0.0, 0.0);
                    levels.iter().enumerate().for_each(|(j, l)| room.speakers[j].0.level = *l);
                    room.speakers[i].0.echoes = echoes;
                    let top = rec.samples.iter().fold(0.0f32, |m, s| m.max(s.abs()));
                    rec.samples.iter().position(|s| s.abs() > top / 2.0).unwrap() as f64 / 48.0
                })
                .collect();
            arrivals.iter().fold(f64::MIN, |a, b| a.max(*b)) - arrivals.iter().fold(f64::MAX, |a, b| a.min(*b))
        };

        let lags = calibrate(&mut room, 0.02);
        let before = spread(&mut room, 32.0);
        let slowest = 290.0;
        for (s, lag) in room.speakers.iter().zip(&lags) {
            let Lag::Measured { ms, .. } = lag else { panic!("{lags:?}") };
            s.1.set((slowest - ms) as f32, 1.0, Default::default());
        }
        let after = spread(&mut room, 60.0);
        println!("clicks spread over {before:.1} ms before, {after:.2} ms after");
        assert!((before - 290.0).abs() < 2.0, "before: {before} ms");
        assert!(after < 1.0, "after: {after} ms");
    }
}
