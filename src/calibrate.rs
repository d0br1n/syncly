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
use crate::signal::{C, Fourier, Reader, delay_between};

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

/// How many times to play the chirps at the most, until two times agree.
pub const TIMES: usize = 5;
/// The rounds of speakers that keep their timing differ by less than this. In ten line-ups with real Bluetooth
/// speakers it was up to 0.54 ms where the result was right. Of four with 0.64 ms and more, two were 18 and 25 ms off,
/// both within the first minute of a connection.
const CALM_MS: f64 = 0.6;
/// Two times agree if no speaker has moved farther among the others.
const SAME_MS: f64 = 1.5;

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

    /// How many chirps there are.
    pub fn turns(&self) -> usize {
        ROUNDS * self.order.len()
    }

    /// The timeline frame at which the chirp of this turn starts.
    pub fn frame(&self, turn: usize) -> i64 {
        self.first_slot() + Self::slot_frames() * turn as i64
    }

    /// When the chirps should be heard if every speaker is as far behind the timeline as it says.
    pub fn intended(&self, line: Line, headroom: f64) -> Vec<f64> {
        (0..self.turns()).map(|turn| line.time_of(self.frame(turn) as f64 + headroom)).collect()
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

/// A microphone recording, `rate` samples per second. `start` is the time of its first sample, give or take 0.1 s.
#[derive(Clone)]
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

/// Whether the last of these measurements can be relied on. They were made one after another, some time apart.
/// `fresh`: a speaker was opened only lately. Bluetooth speakers creep for some minutes then, some by more than
/// 20 ms, and a few rounds of chirps may agree all the same.
pub fn settled(times: &[Vec<Lag>], fresh: bool) -> bool {
    let measured = |time: &Vec<Lag>| -> Option<Vec<(f64, f64)>> {
        time.iter()
            .map(|lag| if let Lag::Measured { ms, spread_ms } = lag { Some((*ms, *spread_ms)) } else { None })
            .collect()
    };
    let mut latest = times.iter().rev().map(measured);
    let Some(Some(last)) = latest.next() else { return false };
    match latest.next().flatten() {
        Some(before) => {
            // Everything is compared with the fastest, which may be another one now.
            let moved = last.iter().zip(&before).map(|(now, then)| now.0 - then.0);
            let (low, high) = moved.fold((f64::MAX, f64::MIN), |(low, high), ms| (low.min(ms), high.max(ms)));
            high - low <= SAME_MS
        }
        None => !fresh && last.iter().all(|(_, spread_ms)| *spread_ms < CALM_MS),
    }
}

/// For each round and speaker, how late its chirp arrived, in ms. As a clock that runs fast or slow would
/// have it at the first turn of the round.
fn rounds(plan: &Plan, played: &[f64], rec: &Recording) -> Vec<Vec<Option<f64>>> {
    let speakers = plan.order.len();
    let finder = Finder::new(rec.rate);
    // For each round and speaker, how late its chirp arrived, in ms.
    let mut rounds = vec![vec![None; speakers]; ROUNDS];
    for turn in 0..ROUNDS * speakers {
        let due = played[turn] - rec.start;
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
    let limit = SLOT_SECONDS * 1000.0 * CLOCK_LIMIT;
    let drift = steps.get(steps.len() / 2).map_or(0.0, |s| s.clamp(-limit, limit));
    for round in &mut rounds {
        for (turn, lag) in round.iter_mut().enumerate() {
            *lag = lag.map(|ms| ms - drift * turn as f64);
        }
    }
    rounds
}

/// The lag of each speaker in the plan's order. `played`: when the chirp of each turn was played, as
/// `Plan::intended` has it.
pub fn measure(plan: &Plan, played: &[f64], rec: &Recording) -> Vec<Lag> {
    let speakers = plan.order.len();
    let rounds = rounds(plan, played, rec);
    for (n, round) in rounds.iter().enumerate() {
        log::debug!("round {}: {:.2?} ms", n + 1, round.iter().map(|lag| lag.unwrap_or(f64::NAN)).collect::<Vec<_>>());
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

/// How a speaker sounds at the microphone, with all echoes of the room.
pub struct Voice {
    /// How long after its sound was due `response` begins, in ms.
    pub from_ms: f64,
    /// What a single click would turn into, at `RATE`.
    pub response: Vec<f64>,
}

/// What a measurement tells beyond the lags.
pub struct Room {
    /// By how much the microphone's clock runs fast, as a fraction. It keeps this error.
    pub clock_error: f64,
    /// In the plan's order.
    pub voices: Vec<Voice>,
}

/// Echoes are kept for this long.
const VOICE_SECONDS: f64 = 0.45;
/// The arrival that was measured may be a reflection, so begin a little earlier.
const BEFORE_MS: f64 = 25.0;

/// No two sound cards differ by more than this.
const CLOCK_LIMIT: f64 = 5e-4;
/// If all speakers are later or earlier than a round before by more than this, compared with other rounds,
/// some of the recording was lost in between.
const HOLE_MS: f64 = 1.2;

/// The most rounds that agree about when the microphone began, and in which all speakers were heard. After a hole
/// in the recording all are earlier. A round that was disturbed agrees with no other.
fn unbroken(rounds: &[Vec<Option<f64>>]) -> Vec<usize> {
    let mean = |round: &Vec<Option<f64>>| {
        let all: Option<Vec<f64>> = round.iter().copied().collect();
        all.map(|lags| lags.iter().sum::<f64>() / lags.len().max(1) as f64)
    };
    let heard: Vec<(usize, f64)> = rounds.iter().enumerate().filter_map(|(i, r)| Some((i, mean(r)?))).collect();
    // The microphone's clock alone makes little difference from round to round.
    let steps = heard.windows(2).map(|pair| (pair[1].1 - pair[0].1) / (pair[1].0 - pair[0].0) as f64);
    let usual = steps.min_by(|a, b| a.abs().total_cmp(&b.abs())).unwrap_or(0.0);
    let mut groups: Vec<Vec<(usize, f64)>> = vec![];
    for (round, late) in heard {
        let agrees = |group: &&mut Vec<(usize, f64)>| {
            let (before, then) = group[group.len() - 1];
            (late - then - usual * (round - before) as f64).abs() <= HOLE_MS
        };
        match groups.iter_mut().rev().find(agrees) {
            Some(group) => group.push((round, late)),
            None => groups.push(vec![(round, late)]),
        }
    }
    let largest = groups.into_iter().max_by_key(Vec::len).unwrap_or_default();
    largest.into_iter().map(|(round, _)| round).collect()
}

/// Learn the voices of all speakers from a measurement that worked. `None` if it did not, or if too much of
/// the recording was lost. `played` is to be as exact as possible, see `pace::chirps_played`.
pub fn learn(plan: &Plan, played: &[f64], rec: &Recording) -> Option<Room> {
    let speakers = plan.order.len();
    let rounds = rounds(plan, played, rec);
    let all: Vec<usize> = (0..speakers).collect();
    let (late, _) = agree(&rounds, &all)?;
    let good = unbroken(&rounds);
    if good.len() < 3 {
        return None;
    }
    let latest = good[good.len() - 1];
    let last: Option<Vec<f64>> = rounds[latest].iter().copied().collect();
    let together = last?.iter().sum::<f64>() / speakers as f64;
    // At a whole sample at 16 kHz, which is what voices are used at.
    let begin: Vec<f64> = late.iter().map(|ms| ((ms + together - BEFORE_MS) * 16.0).floor() / 16.0).collect();

    let since = played[latest * speakers];
    let hearing = Hearing { since, played, rec, reader: Reader::new(0.49), chirps: chirps(RATE) };
    // The chirps of one speaker come later and later if the microphone's clock runs fast.
    let mut errors = vec![];
    for speaker in 0..speakers {
        let turns: Vec<usize> = good.iter().map(|round| round * speakers + speaker).collect();
        let heard: Vec<_> = turns.iter().map(|t| hearing.response(*t, 0.0, begin[speaker] + 20.0, 4096)).collect();
        for (i, a) in turns.iter().enumerate() {
            // Neighbouring rounds are too close together to tell much.
            for (j, b) in turns.iter().enumerate().skip(i + 2) {
                errors.push(delay_between(&heard[i], &heard[j]) / RATE / (played[*b] - played[*a]));
            }
        }
    }
    errors.sort_by(f64::total_cmp);
    let clock_error = errors[errors.len() / 2];
    if clock_error.abs() > CLOCK_LIMIT {
        return None;
    }

    let length = (VOICE_SECONDS * RATE) as usize;
    let voices = (0..speakers).map(|speaker| {
        let mut response = vec![0.0; length];
        for round in &good {
            let once = hearing.response(round * speakers + speaker, clock_error, begin[speaker], length);
            response.iter_mut().zip(once).for_each(|(sum, v)| *sum += v / good.len() as f64);
        }
        Voice { from_ms: begin[speaker], response }
    });
    Some(Room { clock_error, voices: voices.collect() })
}

/// A recording of the chirps, with what is needed to take it apart.
struct Hearing<'a> {
    /// The first turn of the last round that is used. Lags are as they were then.
    since: f64,
    played: &'a [f64],
    rec: &'a Recording,
    reader: Reader,
    chirps: [Vec<Complex<f64>>; 2],
}

impl Hearing<'_> {
    /// The speaker's response in one turn, from `from_ms` after it was due, at `RATE`.
    fn response(&self, turn: usize, clock_error: f64, from_ms: f64, length: usize) -> Vec<f64> {
        let chirp: Vec<f64> = self.chirps[turn % 2].iter().map(|c| c.re * CHIRP_LEVEL).collect();
        let n = (length + chirp.len() + 1).next_power_of_two();
        let since = self.played[turn] - self.since;
        let first = (self.played[turn] - self.rec.start + from_ms / 1000.0 + since * clock_error) * self.rec.rate;
        let step = self.rec.rate / RATE * (1.0 + clock_error);
        let get = |i: i64| usize::try_from(i).ok().and_then(|i| self.rec.samples.get(i)).copied().unwrap_or(0.0);
        let heard: Vec<f64> = (0..n).map(|i| f64::from(self.reader.at(first + i as f64 * step, get))).collect();
        let fourier = Fourier::new(n);
        let sent = fourier.spectrum(&chirp);
        let top = sent.iter().map(|c| c.norm_sqr()).fold(0.0, f64::max);
        // Divide by the chirp's spectrum, but not where it has next to nothing.
        let ratio: Vec<C> = fourier
            .spectrum(&heard)
            .iter()
            .zip(&sent)
            .map(|(y, x)| (y * x.conj()).scale(1.0 / (x.norm_sqr() + top * 1e-3)))
            .collect();
        let mut response = fourier.signal(&ratio);
        response.truncate(length);
        response
    }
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
    fn listen(room: &mut Room, noise: f64) -> (Arc<Plan>, Vec<f64>, Recording) {
        room.run(8.0, |_, _, _| {});
        let plan = room.play_plan(8.5);
        let end = plan.end() as f64 / RATE + 1.0;
        room.run(end, |_, _, _| {});
        let rec = room.record(RECORDING_START, end - 0.4, 45.0, noise);
        *room.shared.plan.lock().unwrap() = None;
        let intended = room.chirps_intended(&plan);
        (plan, intended, rec)
    }

    fn calibrate(room: &mut Room, noise: f64) -> Vec<Lag> {
        let (plan, played, rec) = listen(room, noise);
        measure(&plan, &played, &rec)
    }

    const RECORDING_START: f64 = 8.1;

    /// Where in the recording this moment is.
    fn sample_at(seconds: f64) -> usize {
        ((seconds - RECORDING_START) * 48_000.0) as usize
    }

    fn truths() -> Vec<f64> {
        mixed_brands().iter().map(|s| (s.hidden - s.jitter / 2.0 - HIDDEN[0] + 0.0015) * 1000.0).collect()
    }

    #[test]
    fn a_device_that_stalls_and_says_so_is_still_measured() {
        // A step in the first minute of a connection, and one during the chirps.
        for (n, (at, by)) in [(5.0, 0.02), (8.0, 0.04), (12.0, 0.08), (28.0, 0.04), (31.0, 0.09)].iter().enumerate() {
            for misreported in [0.0, 0.005] {
                let mut speakers = mixed_brands();
                speakers.iter_mut().for_each(|s| s.misreported = misreported);
                let mut room = Room::new(speakers, 50 + n as u64);
                room.remember = true;
                room.run(f64::min(*at, 20.0), |_, _, _| {});
                if *at < 20.0 {
                    room.speakers[1].0.reported += by;
                    room.run(20.0, |_, _, _| {});
                }
                let plan = room.play_plan(20.5);
                let end = plan.end() as f64 / RATE + 1.0;
                if *at > 20.0 {
                    room.run(*at, |_, _, _| {});
                    room.speakers[1].0.reported += by;
                }
                room.run(end, |_, _, _| {});
                // The microphone does not know about the stall: the speaker is where it was.
                let rec = room.record(20.1, end - 0.4, 45.0, 0.01);
                let lags = measure(&plan, &room.chirps_intended(&plan), &rec);
                println!("{:.0} ms at {at} s: {lags:?}", by * 1000.0);
                for (s, (lag, truth)) in lags.iter().zip(truths()).enumerate() {
                    let Lag::Measured { ms, .. } = lag else { panic!("{lags:?}") };
                    assert!((ms - truth).abs() < 1.6, "speaker {s}: measured {ms}, really {truth}");
                }
            }
        }
    }

    #[test]
    fn a_cough_in_the_middle_of_the_chirps_does_not_spoil_the_voices() {
        let mut room = Room::new(mixed_brands(), 14);
        let (plan, intended, mut rec) = listen(&mut room, 0.002);
        // While the second speaker has its third turn.
        let from = ((intended[2 * 3 + 1] - rec.start) * 48_000.0) as usize;
        let mut rng = crate::sim::Rng::new(3);
        rec.samples[from..from + 50_000].iter_mut().for_each(|s| *s = 0.7 * rng.gauss() as f32);
        assert!(delays(&measure(&plan, &intended, &rec)).is_some(), "it is lined up all the same");
        let learned = learn(&plan, &room.chirps_played(&plan), &rec).expect("four rounds are left");
        let ppm = learned.clock_error * 1e6;
        assert!((ppm - 45.0).abs() < 20.0, "{ppm} ppm");
    }

    #[test]
    fn a_hole_in_the_recording_does_not_bend_the_microphones_clock() {
        for (at, lost_ms) in [(15.0, 5.0), (17.0, 10.0), (20.0, 20.0), (18.0, 50.0), (24.0, 10.0), (11.0, 10.0)] {
            let mut room = Room::new(mixed_brands(), 13);
            let (plan, _, mut rec) = listen(&mut room, 0.002);
            let played = room.chirps_played(&plan);
            let from = sample_at(at);
            rec.samples.drain(from..from + (lost_ms * 48.0) as usize);
            // What is dated is the end: it arrives as promptly as ever.
            rec.start += lost_ms / 1000.0;
            let learned = learn(&plan, &played, &rec);
            let error = learned.map(|l| l.clock_error * 1e6);
            println!("{lost_ms} ms lost at {at} s: {error:?} ppm");
            assert!(error.is_none_or(|ppm| (ppm - 45.0).abs() < 60.0), "{error:?}");
        }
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
        let (plan, played, rec) = listen(&mut room, 0.01);
        for at in [12.0, 14.0, 16.5, 19.0, 21.0, 22.5, 25.5, 28.0] {
            let mut samples = rec.samples.clone();
            samples.drain(sample_at(at)..sample_at(at + 0.25));
            let lost = Recording { samples, ..rec };
            let lags = measure(&plan, &played, &lost);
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
        let (plan, played, before) = listen(&mut room, 0.01);
        // From some moment on, the second speaker is 40 ms later.
        room.speakers[1].0.hidden += 0.04;
        let end = RECORDING_START + before.samples.len() as f64 / 48_000.0;
        let after = room.record(RECORDING_START, end, 45.0, 0.01);
        for at in [14.0, 17.0, 21.0, 25.0, 28.0] {
            let cut = sample_at(at);
            let samples = [&before.samples[..cut], &after.samples[cut..]].concat();
            let changed = Recording { samples, ..before };
            let lags = measure(&plan, &played, &changed);
            match lags[1] {
                // Early changes leave enough rounds to measure the new lag.
                Lag::Measured { ms, .. } => assert!((ms - 215.0).abs() < 1.5, "changed at {at} s: {lags:?}"),
                _ => assert_eq!(lags[1], Lag::Unsteady, "changed at {at} s: {lags:?}"),
            }
        }
    }

    #[test]
    fn what_real_speakers_gave_is_judged_rightly() {
        let time = |ms: f64, spread_ms| vec![Lag::Measured { ms: 0.0, spread_ms }, Lag::Measured { ms, spread_ms }];
        // Settled ones, measured once.
        for (ms, spread) in [(2.7, 0.09), (3.9, 0.46), (6.0, 0.35), (2.9, 0.15), (2.0, 0.06)] {
            assert!(settled(&[time(ms, spread)], false), "{ms} ms, {spread} ms");
            assert!(!settled(&[time(ms, spread)], true), "nobody knows that so soon after connecting");
        }
        // Soon after connecting. A minute or ten later it was 2 ms.
        for (ms, spread) in [(20.1, 0.98), (27.3, 0.64)] {
            assert!(!settled(&[time(ms, spread)], false));
            assert!(!settled(&[time(ms, spread), time(2.0, 0.1)], true), "it has just changed by a lot");
            assert!(settled(&[time(ms, spread), time(2.0, 0.1), time(1.7, 0.1)], true));
        }
        // It is loud in the room, but it comes to the same twice.
        assert!(settled(&[time(5.0, 1.2), time(5.6, 1.1)], false));
        assert!(!settled(&[], false));
    }

    #[test]
    fn only_what_was_heard_twice_counts_as_the_same() {
        let good = vec![Lag::Measured { ms: 0.0, spread_ms: 0.1 }, Lag::Measured { ms: 5.0, spread_ms: 0.1 }];
        for bad in [Lag::Unsteady, Lag::NotHeard] {
            let missed = vec![Lag::Measured { ms: 0.0, spread_ms: 0.1 }, bad];
            assert!(!settled(&[missed.clone()], false));
            assert!(!settled(&[good.clone(), missed.clone()], false));
            assert!(!settled(&[missed.clone(), good.clone()], true));
            assert!(settled(&[missed.clone(), good.clone()], false));
            assert!(settled(&[missed, good.clone(), good.clone()], true));
        }
        // Who is the fastest may change.
        let other = vec![Lag::Measured { ms: 0.4, spread_ms: 0.1 }, Lag::Measured { ms: 0.0, spread_ms: 0.1 }];
        let same = vec![Lag::Measured { ms: 0.0, spread_ms: 0.1 }, Lag::Measured { ms: 0.5, spread_ms: 0.1 }];
        assert!(settled(&[other, same], true));
    }

    /// As the engine does it, as long as everybody is heard: the chirps again and again until they agree. Returns by how much the first and the
    /// last measurement were wrong for the settled speakers, in ms, and whether the last can be relied on.
    fn line_up_while_settling(late: f64, within: f64, seed: u64) -> (f64, f64, bool) {
        let mut speakers = mixed_brands();
        speakers.truncate(2);
        speakers[1].settles = (late, within);
        let mut room = Room::new(speakers, seed);
        let mut times: Vec<Vec<Lag>> = vec![];
        let mut start = 20.0;
        while times.len() < TIMES && !settled(&times, true) {
            room.run(start, |_, _, _| {});
            let plan = room.play_plan(start + 0.5);
            let end = plan.end() as f64 / RATE + 1.0;
            room.run(end, |_, _, _| {});
            let rec = room.record(start + 0.1, end - 0.4, 45.0, 0.01);
            times.push(measure(&plan, &room.chirps_intended(&plan), &rec));
            start = end + 10.0;
        }
        println!("{:.0} ms, {within} s: {} times, until {start:.0} s: {times:?}", late * 1000.0, times.len());
        let wrong = |time: &Vec<Lag>| {
            let [Lag::Measured { ms: a, .. }, Lag::Measured { ms: b, .. }] = time[..] else { return f64::INFINITY };
            (b - a - truths()[1]).abs()
        };
        (wrong(&times[0]), wrong(times.last().unwrap()), settled(&times, true))
    }

    #[test]
    fn a_speaker_that_has_just_connected_is_measured_until_it_has_settled() {
        for (n, (late, within)) in [(0.025, 60.0), (0.04, 30.0), (0.0, 1.0)].into_iter().enumerate() {
            let (first, last, reliable) = line_up_while_settling(late, within, 70 + n as u64);
            assert!(reliable && last < 3.0, "wrong by {first:.1} ms at first and {last:.1} ms in the end");
            assert!(late == 0.0 || first > 5.0, "nothing to see here: {first:.1} ms");
        }
    }

    #[test]
    fn after_five_minutes_one_time_is_enough() {
        let mut speakers = mixed_brands();
        speakers.truncate(2);
        speakers[1].settles = (0.05, 100.0);
        let mut room = Room::new(speakers, 90);
        room.run(300.0, |_, _, _| {});
        let plan = room.play_plan(300.5);
        let end = plan.end() as f64 / RATE + 1.0;
        room.run(end, |_, _, _| {});
        let rec = room.record(300.1, end - 0.4, 45.0, 0.01);
        let lags = measure(&plan, &room.chirps_intended(&plan), &rec);
        assert!(settled(&[lags.clone()], false), "{lags:?}");
        let [Lag::Measured { ms: a, .. }, Lag::Measured { ms: b, .. }] = lags[..] else { panic!("{lags:?}") };
        assert!((b - a - truths()[1]).abs() < 4.0, "{lags:?}");
    }

    #[test]
    fn one_that_takes_very_long_is_not_said_to_be_right() {
        for (n, (late, within)) in [(0.05, 100.0), (0.06, 200.0)].into_iter().enumerate() {
            let (_, last, reliable) = line_up_while_settling(late, within, 80 + n as u64);
            assert!(!reliable || last < 6.0, "wrong by {last:.1} ms and nobody is told");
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
    fn the_voices_are_learned_with_their_echoes() {
        let mut room = Room::new(mixed_brands(), 11);
        let (plan, _, rec) = listen(&mut room, 0.002);
        let played = room.chirps_played(&plan);
        let learned = learn(&plan, &played, &rec).unwrap();
        println!("clock error {:.1} ppm", learned.clock_error * 1e6);
        assert!((learned.clock_error * 1e6 - 45.0).abs() < 5.0);
        // Its arrivals stand out where the simulated room has them, compared with what lies between.
        let first = &learned.voices[0];
        let level = |ms: f64| {
            let at = ((BEFORE_MS + ms) * RATE / 1000.0) as usize;
            first.response[at - 24..at + 24].iter().fold(0.0f64, |top, v| top.max(v.abs()))
        };
        let levels = [0.0, 4.0, 11.0, 23.0, 50.0].map(level);
        println!("begins {:.1} ms after it was due, levels {levels:.3?}", first.from_ms);
        assert!(level(4.0) > 0.4 * level(0.0) && level(11.0) > 0.3 * level(0.0) && level(50.0) < 0.02 * level(0.0));
        let mut speakers = mixed_brands();
        speakers[1].level = 0.0;
        let mut room = Room::new(speakers, 12);
        let (plan, played, rec) = listen(&mut room, 0.002);
        assert!(learn(&plan, &played, &rec).is_none(), "one was not heard");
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
