//! Keeps speakers together while music plays.
//!
//! The music itself is the test signal. What should arrive from each speaker is computed from the music
//! and that speaker's voice, learned during the line-up. An FFT compares the microphone with each of
//! these, in pieces of half a second that are added up over 2 to 3 s. "All in place", "this speaker moved
//! by so much" and "all moved by so much" are weighed against each other by how much of what was heard
//! they leave unexplained.
//!
//! If one speaker clearly seems to have moved, it is first shifted by 1.2 ms, which nobody hears. Only if
//! new sound then says the same again is it moved all the way. That is checked as well, and undone if it
//! was wrong. When unsure, or when all moved alike, nothing is done.

use std::collections::VecDeque;
use std::f64::consts::PI;

use crate::calibrate::Room;
use crate::ring::RATE;
use crate::signal::{C, Echoes, Fourier, Reader};

/// More speakers than this are not followed.
pub const MOST: usize = 4;

/// Everything is done at 16 kHz.
pub const DOWN: usize = 3;
pub const SLOW_RATE: f64 = RATE / DOWN as f64;
const FS: f64 = SLOW_RATE;
/// New evidence comes in pieces of half a second, which overlap by a soft edge.
const HOP: usize = 8_000;
const EDGE: usize = 800;
const GATE: usize = HOP + EDGE;
const N: usize = 16_384;
/// Comparisons are kept on a grid of 1/32 ms, this far to both sides.
const GRID: f64 = 32.0;
const REACH: usize = 6_240;
/// The pitches used. The chirps that the voices come from cover 0.8 to 8 kHz.
const LOW_HZ: f64 = 850.0;
const HIGH_HZ: f64 = 6_800.0;
/// How much of each voice is used, at 16 kHz.
const RESPONSE: usize = 7_200;
/// Sound older than this is forgotten.
const MEMORY_SECONDS: f64 = 30.0;

/// By speaker, on the grid or as loudness.
type Each = [f64; MOST];
type Pairs = [[f64; MOST]; MOST];

/// A signal that grows at the end and is forgotten at the beginning.
#[derive(Default)]
struct Tape {
    forgotten: usize,
    kept: Vec<f32>,
}

impl Tape {
    fn end(&self) -> usize {
        self.forgotten + self.kept.len()
    }

    fn get(&self, i: i64) -> f32 {
        let i = i - self.forgotten as i64;
        usize::try_from(i).ok().and_then(|i| self.kept.get(i)).copied().unwrap_or(0.0)
    }

    fn keep_from(&mut self, first: usize) {
        // Now and then is enough, and moving the rest takes time.
        let old = first.saturating_sub(self.forgotten).min(self.kept.len());
        if old > self.kept.len() / 2 {
            self.kept.drain(..old);
            self.forgotten += old;
        }
    }
}

/// A stretch of the recording without losses.
struct Piece {
    first: usize,
    len: usize,
    /// Time of its first sample. Blocks are only ever late, so the earliest is right.
    start: f64,
    /// When its first block arrived.
    since: f64,
    /// Whether `start` has been worked out from enough blocks. From then on it only changes slowly, or the
    /// sound would be torn apart.
    dated: bool,
    /// Where the blocks of the last seconds would have it, and those since `looked`.
    wanted: f64,
    earliest: f64,
    looked: f64,
}

impl Piece {
    fn new(first: usize, len: usize, start: f64, since: f64) -> Self {
        Self { first, len, start, since, dated: false, wanted: start, earliest: f64::INFINITY, looked: since }
    }
}

/// These are by the clock, not by the sound: a busy computer hands over seconds of sound in one go.
const DATING_SECONDS: f64 = 1.0;
/// Blocks later than this mean that sound before them was lost, if they stay that late.
const LOST_SECONDS: f64 = 0.01;
const STAY_SECONDS: f64 = 0.4;
/// A block cannot come before its sound was made. If it seems to, by this much, the date was wrong.
const EARLY_SECONDS: f64 = 0.1;
/// The microphone's clock is not known exactly. With real Bluetooth speakers five line-ups in a row had it wrong
/// by -86 to +136 millionths, though no two clocks in a computer differ by much. So that is only believed in
/// part, the date is looked at this often, and moved by at most this much in a second.
const CLOCK_TRUST: f64 = 0.5;
const LOOK_SECONDS: f64 = 5.0;
const SLOWLY: f64 = 1.5e-4;

/// Late blocks: since which sample, when that was heard judging by them, and when the first arrived.
#[derive(Clone, Copy)]
struct Late {
    since: usize,
    at: f64,
    arrived: f64,
}

/// The microphone's sound by the computer's clock.
struct Heard {
    reader: Reader,
    raw: Tape,
    pieces: VecDeque<Piece>,
    late: Option<Late>,
    /// When sound was last lost or dated anew, and by how much lately, in seconds. All speakers may seem to have
    /// shifted by about that much.
    redated: (f64, f64),
    /// Samples per second.
    rate: f64,
    /// At 16 kHz.
    sound: Tape,
    /// 1 where there was sound to read, 0 where it was lost.
    valid: Tape,
}

impl Heard {
    /// A block of samples that arrived at `time`.
    fn take(&mut self, samples: &[f32], time: f64) {
        let begin = self.raw.end();
        self.raw.kept.extend_from_slice(samples);
        let end = self.raw.end();
        let heard_at = |sample: usize| time - (end - sample) as f64 / self.rate;
        let Some(piece) = self.pieces.back_mut() else {
            self.pieces.push_back(Piece::new(begin, end - begin, heard_at(begin), time));
            return;
        };
        piece.len = end - piece.first;
        let start = heard_at(piece.first);
        if start > piece.start + LOST_SECONDS {
            let mut late = self.late.unwrap_or(Late { since: begin, at: f64::INFINITY, arrived: time });
            late.at = late.at.min(heard_at(late.since));
            self.late = Some(late);
            if time - late.arrived >= STAY_SECONDS {
                let by = late.at - (piece.start + (late.since - piece.first) as f64 / self.rate);
                piece.len = late.since - piece.first;
                self.pieces.push_back(Piece::new(late.since, end - late.since, late.at, late.arrived));
                self.late = None;
                self.dated_anew(time, by);
            }
        } else if piece.dated && start < piece.start - EARLY_SECONDS {
            self.late = None;
            piece.len = begin - piece.first;
            let by = piece.start - start;
            self.pieces.push_back(Piece::new(begin, end - begin, heard_at(begin), time));
            self.dated_anew(time, by);
        } else {
            self.late = None;
            if !piece.dated {
                piece.start = piece.start.min(start);
                piece.wanted = piece.start;
                piece.dated = time - piece.since >= DATING_SECONDS;
            }
            piece.earliest = piece.earliest.min(start);
            if time - piece.looked >= LOOK_SECONDS {
                piece.wanted = piece.earliest;
                (piece.earliest, piece.looked) = (f64::INFINITY, time);
            }
            let most = SLOWLY * (end - begin) as f64 / self.rate;
            piece.start += (piece.wanted - piece.start).clamp(-most, most);
        }
        self.read();
    }

    fn dated_anew(&mut self, time: f64, by: f64) {
        self.redated = (time, self.dated_lately(time).max(by.abs()));
    }

    /// By how much sound was dated anew lately, in seconds. Each time by itself, or a microphone that hiccups
    /// now and then would be an excuse for anything.
    fn dated_lately(&self, now: f64) -> f64 {
        if now - self.redated.0 < REDATED_SECONDS { self.redated.1 } else { 0.0 }
    }

    fn read(&mut self) {
        if self.pieces.back().is_none_or(|piece| !piece.dated) {
            return;
        }
        loop {
            let t = self.sound.end() as f64 / FS;
            // The piece this moment falls into.
            let k = (0..self.pieces.len()).rev().find(|k| t >= self.pieces[*k].start).unwrap_or(0);
            let piece = &self.pieces[k];
            // Not beyond where it may turn out that sound was lost.
            let last = k + 1 == self.pieces.len();
            let len = self.late.filter(|_| last).map_or(piece.len, |late| late.since - piece.first);
            let at = (t - piece.start) * self.rate;
            let reach = Reader::REACH as f64;
            if last && at + reach >= len as f64 {
                return;
            }
            let inside = at >= reach && at + reach < len as f64;
            let first = piece.first as f64;
            self.sound.kept.push(if inside { self.reader.at(first + at, |i| self.raw.get(i)) } else { 0.0 });
            self.valid.kept.push(f32::from(u8::from(inside)));
        }
    }

    fn forget_before(&mut self, sample: usize) {
        self.sound.keep_from(sample);
        self.valid.keep_from(sample);
        let time = self.sound.end() as f64 / FS - 1.0;
        while self.pieces.len() > 1 && self.pieces[1].start < time {
            self.pieces.pop_front();
        }
        if let Some(piece) = self.pieces.front() {
            let needed = ((time - piece.start) * self.rate).max(0.0) as usize;
            self.raw.keep_from(piece.first + needed.min(piece.len));
        }
    }
}

/// Half a second of evidence: correlations of what was heard with what each speaker should have
/// contributed, and of those contributions with each other, for all shifts.
struct Seg {
    /// First sample at 16 kHz.
    from: usize,
    /// Middle, in seconds of app time.
    time: f64,
    /// Shift 0 of each speaker's correlation, on the grid.
    centre: Vec<i64>,
    /// Where the speakers were at that time as far as known, on the grid.
    path: Vec<f64>,
    heard: Vec<Vec<f32>>,
    between: Vec<Vec<f32>>,
    total: f64,
}

/// Small shifts are up to this far, on the grid.
const SMALL: usize = 800;
/// For how many pieces those are kept: a minute. All shifts are kept for half as long.
const KEPT: usize = 120;
const KEPT_WHOLE: usize = 60;

impl Seg {
    /// The same, but only for small shifts.
    fn shortened(&self) -> Self {
        let near = |v: &Vec<f32>| v[REACH - SMALL..=REACH + SMALL].to_vec();
        Self {
            from: self.from,
            time: self.time,
            centre: self.centre.clone(),
            path: self.path.clone(),
            heard: self.heard.iter().map(near).collect(),
            between: self.between.iter().map(near).collect(),
            total: self.total,
        }
    }

    /// Where the speakers were as far as known.
    fn there(&self) -> Each {
        std::array::from_fn(|s| self.path.get(s).copied().unwrap_or(0.0))
    }

    /// How much is explained by speakers at these places.
    fn explain(&self, at: &Each, usual: &Each) -> f64 {
        let n = self.heard.len();
        let x: Each = std::array::from_fn(|s| if s < n { at[s] - self.centre[s] as f64 } else { 0.0 });
        let mut b = [0.0; MOST];
        let mut a = [[0.0; MOST]; MOST];
        for s in 0..n {
            b[s] = near(&self.heard[s], x[s]);
            for t in s..n {
                a[s][t] = near(&self.between[pair(n, s, t)], x[t] - x[s]);
                a[t][s] = a[s][t];
            }
        }
        explain(n, &b, &a, usual, HOLD).0
    }
}

/// By how much one explanation is better than another, piece by piece.
#[derive(Clone, Copy, Debug, Default)]
struct Verdict {
    /// By how much less it leaves unexplained, on average.
    gain: f64,
    /// How many times larger that is than chance would make it.
    sure: f64,
}

/// Ways an explanation can be meant, for a piece. In every opinion the best of them counts.
type Ways<'a> = &'a dyn Fn(&Seg) -> Vec<Each>;

/// Pieces that follow each other share notes, so this many count as one opinion.
const OPINION: usize = 4;

impl Verdict {
    fn new(pieces: &[&Seg], usual: &Each, ours: Ways, theirs: Ways) -> Self {
        Self::of(&Self::opinions(pieces, usual, ours, theirs))
    }

    /// By how much less our explanation leaves unexplained than theirs, for a few pieces at a time.
    fn opinions(pieces: &[&Seg], usual: &Each, ours: Ways, theirs: Ways) -> Vec<f64> {
        let gain = |pieces: &[&Seg]| {
            let total = pieces.iter().map(|p| p.total).sum();
            less_left(total, Self::best(pieces, usual, theirs), Self::best(pieces, usual, ours))
        };
        pieces.chunks_exact(OPINION).map(gain).collect()
    }

    /// How much of a few pieces is explained if the best of these ways is meant.
    fn best(pieces: &[&Seg], usual: &Each, ways: Ways) -> f64 {
        let mut sums: Vec<f64> = vec![];
        for piece in pieces {
            for (i, at) in ways(piece).iter().enumerate() {
                if sums.len() <= i {
                    sums.push(0.0);
                }
                sums[i] += piece.explain(at, usual);
            }
        }
        sums.into_iter().fold(f64::MIN, f64::max)
    }

    fn of(gains: &[f64]) -> Self {
        let n = gains.len() as f64;
        if n < 2.0 {
            return Self::default();
        }
        let gain = gains.iter().sum::<f64>() / n;
        let spread = (gains.iter().map(|g| (g - gain).powi(2)).sum::<f64>() / (n - 1.0)).sqrt();
        // A few opinions that happen to agree are not that sure.
        Self { gain, sure: gain / ((spread + 0.002) / n.sqrt()) }
    }
}

fn pair(n: usize, s: usize, t: usize) -> usize {
    s * n - s * (s + 1) / 2 + t
}

#[inline]
fn near(v: &[f32], x: f64) -> f64 {
    let x = x + (v.len() / 2) as f64;
    let i = x.floor();
    if i < 1.0 || i as usize + 2 >= v.len() {
        return 0.0;
    }
    let u = x - i;
    let i = i as usize;
    let [a, b, c, d] = [v[i - 1] as f64, v[i] as f64, v[i + 1] as f64, v[i + 2] as f64];
    b + 0.5 * u * (c - a + u * (2.0 * a - 5.0 * b + 4.0 * c - d + u * (3.0 * (b - c) + d - a)))
}

/// How much of what was heard is explained by speakers that compare like this, and how loud they are.
/// Loudness is held near `usual`.
fn explain(n: usize, heard: &Each, between: &Pairs, usual: &Each, hold: f64) -> (f64, Each) {
    let mut on = [true; MOST];
    loop {
        // One equation for each speaker, its right side in the last column.
        let mut m = [[0.0f64; MOST + 1]; MOST];
        let mut fixed = 0.0;
        for s in 0..n {
            if !on[s] {
                m[s][s] = 1.0;
                fixed += hold * between[s][s] * usual[s] * usual[s];
                continue;
            }
            for t in 0..n {
                m[s][t] = if on[t] { between[s][t] } else { 0.0 };
            }
            let k = hold * between[s][s];
            m[s][s] += k + 1e-3 * between[s][s] + 1e-9;
            m[s][MOST] = heard[s] + k * usual[s];
            fixed += k * usual[s] * usual[s];
        }
        let right: Each = std::array::from_fn(|s| m[s][MOST]);
        for i in 0..n {
            for r in i + 1..n {
                let f = m[r][i] / m[i][i];
                for c in i..=MOST {
                    m[r][c] -= f * m[i][c];
                }
            }
        }
        let mut loud = [0.0; MOST];
        for i in (0..n).rev() {
            let others: f64 = (i + 1..n).map(|c| m[i][c] * loud[c]).sum();
            loud[i] = (m[i][MOST] - others) / m[i][i];
        }
        // Nobody can be quieter than silent.
        match (0..n).find(|s| loud[*s] < 0.0) {
            Some(s) => on[s] = false,
            None => return ((0..n).map(|s| loud[s] * right[s]).sum::<f64>() - fixed, loud),
        }
    }
}

/// Where every speaker is: position on the grid at a moment, and how fast it moves.
#[derive(Clone, Debug, Default)]
struct Place {
    at: Vec<f64>,
    rate: Vec<f64>,
    time: f64,
}

impl Place {
    fn get(&self, s: usize, time: f64) -> f64 {
        self.at[s] + self.rate[s] * (time - self.time)
    }
}

/// Averages over 300 Hz.
fn smooth(p: &[f64]) -> Vec<f64> {
    let half = (150.0 * N as f64 / FS) as usize;
    let mut sum = vec![0.0; p.len() + 1];
    for (i, v) in p.iter().enumerate() {
        sum[i + 1] = sum[i] + v;
    }
    (0..p.len())
        .map(|k| {
            let (a, b) = (k.saturating_sub(half), (k + half + 1).min(p.len()));
            (sum[b] - sum[a]) / (b - a) as f64
        })
        .collect()
}

/// A voice as it was learned contains some of the microphone's noise, which would be taken for echoes. Its
/// end is hardly anything else. So every moment counts by how much it stands out from that.
fn without_noise(response: &[f64]) -> Vec<f64> {
    const BLOCK: usize = 80;
    let power: Vec<f64> =
        response.chunks(BLOCK).map(|b| b.iter().map(|v| v * v).sum::<f64>() / b.len() as f64).collect();
    let last = &power[power.len() * 9 / 10..];
    let noise = last.iter().sum::<f64>() / last.len() as f64;
    let around = |i: usize| {
        let near = &power[i.saturating_sub(1)..(i + 2).min(power.len())];
        near.iter().sum::<f64>() / near.len() as f64
    };
    let share: Vec<f64> = (0..power.len()).map(|i| (1.0 - noise / around(i).max(1e-30)).max(0.0)).collect();
    let at = |i: usize| {
        // Changes gradually from the middle of one block to the next.
        let x = (i as f64 / BLOCK as f64 - 0.5).clamp(0.0, share.len() as f64 - 1.0);
        let (k, part) = (x as usize, x.fract());
        share[k] * (1.0 - part) + share[(k + 1).min(share.len() - 1)] * part
    };
    response.iter().enumerate().map(|(i, v)| v * at(i)).collect()
}

struct Ear {
    n: usize,
    fourier: Fourier,
    /// For comparisons on a grid twice as fine as the samples.
    fine: Fourier,
    heard: Heard,
    voices: Vec<Echoes>,
    /// The lag at which each voice begins, in samples.
    offsets: Vec<i64>,
    /// What each speaker played and has not been turned into `model` yet.
    played: Vec<Vec<f64>>,
    /// What each speaker should contribute at the microphone.
    model: Vec<Tape>,
    segs: VecDeque<Seg>,
    past: VecDeque<Seg>,
    next: usize,
    /// Pieces that begin before this sample are of no use.
    skip_until: usize,
    /// How many pieces in a row had nothing to compare.
    silent: usize,
    gate: Vec<f64>,
}

impl Ear {
    fn new(room: &Room, which: &[usize], rate: f64) -> Self {
        let n = which.len();
        let fourier = Fourier::new(N);
        let mut voices = vec![];
        let mut offsets = vec![];
        for s in which {
            let voice = &room.voices[*s];
            // The voice begins at a whole sample. What is left over is the same for all at most by a
            // thirtieth of a millisecond.
            offsets.push((voice.from_ms * FS / 1000.0).round() as i64);
            let sample = |i: usize| voice.response.get(i * DOWN).copied().unwrap_or(0.0) * DOWN as f64;
            let fade = |i: usize| ((RESPONSE - i) as f64 / (RESPONSE / 5) as f64).min(1.0);
            let response: Vec<f64> = (0..RESPONSE).map(sample).collect();
            let response: Vec<f64> = without_noise(&response).iter().enumerate().map(|(i, v)| v * fade(i)).collect();
            voices.push(Echoes::new(&fourier, &response, HOP));
        }
        let gate = (0..GATE)
            .map(|i| {
                let edge = (i as f64 + 0.5).min(GATE as f64 - i as f64 - 0.5) / EDGE as f64;
                (0.5 * PI * edge.min(1.0)).sin().powi(2)
            })
            .collect();
        let heard = Heard {
            reader: Reader::new(7_500.0 / rate),
            raw: Tape::default(),
            pieces: VecDeque::new(),
            late: None,
            redated: (f64::NEG_INFINITY, 0.0),
            rate: rate * (1.0 + CLOCK_TRUST * room.clock_error),
            sound: Tape::default(),
            valid: Tape::default(),
        };
        Self {
            n,
            fourier,
            fine: Fourier::new(2 * N),
            heard,
            voices,
            offsets,
            played: vec![vec![]; n],
            model: (0..n).map(|_| Tape::default()).collect(),
            segs: VecDeque::new(),
            past: VecDeque::new(),
            next: 0,
            skip_until: 0,
            silent: 0,
            gate,
        }
    }

    fn played(&mut self, speaker: usize, sound: impl IntoIterator<Item = f32>) {
        let waiting = &mut self.played[speaker];
        waiting.extend(sound.into_iter().map(f64::from));
        while waiting.len() >= HOP {
            let block = self.voices[speaker].run(&self.fourier, &waiting[..HOP]);
            self.model[speaker].kept.extend(block.iter().map(|v| *v as f32));
            waiting.drain(..HOP);
        }
    }

    fn forget(&mut self) {
        let first = (self.next * HOP).saturating_sub((MEMORY_SECONDS * FS) as usize);
        self.heard.forget_before(first);
        self.model.iter_mut().for_each(|model| model.keep_from(first));
    }

    fn gate_at(&self, from: usize) -> Vec<f64> {
        self.gate.iter().enumerate().map(|(i, g)| g * f64::from(self.heard.valid.get((from + i) as i64))).collect()
    }

    /// Make the next piece of evidence if there is enough sound, with correlations centred on
    /// where the speakers are thought to be.
    fn next_seg(&mut self, place: &Place, loud: &Each) -> bool {
        let from = self.next * HOP;
        if self.heard.sound.end() < from + GATE {
            return false;
        }
        let n = self.n;
        let time = (from + GATE / 2) as f64 / FS;
        // On the grid, but in whole samples of 16 kHz.
        let centre: Vec<i64> = (0..n).map(|s| (place.get(s, time) / 2.0).round() as i64 * 2).collect();
        let reach = REACH as i64 / 2;
        let model = |s: usize, i: i64| {
            let i = from as i64 - self.offsets[s] - centre[s] / 2 + i;
            f64::from(self.model[s].get(i))
        };
        for s in 0..n {
            let last = from as i64 - self.offsets[s] - centre[s] / 2 + GATE as i64 + reach;
            if last > self.model[s].end() as i64 {
                return false;
            }
        }
        self.next += 1;
        if from < self.skip_until {
            return true;
        }
        let gate = self.gate_at(from);
        if gate.iter().sum::<f64>() < HOP as f64 * 0.4 {
            return true;
        }
        let sound = |i: usize| f64::from(self.heard.sound.get((from + i) as i64));
        let y: Vec<f64> = (0..GATE).map(|i| sound(i) * gate[i]).collect();
        let y = self.fourier.spectrum(&y);
        let wide: Vec<Vec<C>> = (0..n)
            .map(|s| {
                self.fourier.spectrum(&(0..GATE as i64 + 2 * reach).map(|i| model(s, i - reach)).collect::<Vec<_>>())
            })
            .collect();
        let gated: Vec<Vec<C>> = (0..n)
            .map(|s| self.fourier.spectrum(&(0..GATE).map(|i| model(s, i as i64) * gate[i]).collect::<Vec<_>>()))
            .collect();
        let hz = FS / N as f64;
        // In a pause there is nothing to compare. Music that begins right after it would seem to be
        // enormously loud.
        let power =
            |x: &[C]| x[(LOW_HZ / hz) as usize..(HIGH_HZ / hz) as usize].iter().map(|c| c.norm_sqr()).sum::<f64>();
        if gated.iter().zip(&wide).any(|(now, around)| power(now) <= SILENT * power(around)) {
            self.silent += 1;
            if self.silent >= PAUSE {
                self.segs.clear();
            }
            return true;
        }
        self.silent = 0;
        // What is left when the speakers are where they are thought to be, and what they give.
        let mut rest = vec![0.0; N / 2 + 1];
        let mut give = vec![0.0; N / 2 + 1];
        for k in 0..=N / 2 {
            let mut m = C::ZERO;
            for s in 0..n {
                let shift = (place.get(s, time) - centre[s] as f64) / 2.0;
                let turn = C::from_polar(loud[s], -2.0 * PI * k as f64 * shift / N as f64);
                m = m + gated[s][k] * turn;
            }
            rest[k] = (y[k] - m).norm_sqr();
            give[k] = m.norm_sqr();
        }
        let (rest, give) = (smooth(&rest), smooth(&give));
        let share = GATE as f64 / N as f64;
        let weight: Vec<f64> = (0..=N / 2)
            .map(|k| {
                let inside = (LOW_HZ..HIGH_HZ).contains(&(k as f64 * hz));
                if inside { share / (rest[k].max(0.1 * give[k]) + 1e-12) } else { 0.0 }
            })
            .collect();
        let total = y.iter().zip(&weight).map(|(y, w)| y.norm_sqr() * w).sum();
        let correlate = |a: &[C], b: &[C]| -> Vec<f32> {
            let mut spectrum = vec![C::ZERO; N + 1];
            for (k, w) in weight.iter().enumerate().filter(|(_, w)| **w > 0.0) {
                spectrum[k] = (a[k].conj() * b[k]).scale(w * N as f64);
            }
            let q = self.fine.signal(&spectrum);
            (0..=2 * REACH).map(|i| q[2 * REACH - i] as f32).collect()
        };
        let heard = (0..n).map(|s| correlate(&y, &wide[s])).collect();
        let mut between = vec![];
        for s in 0..n {
            for t in s..n {
                between.push(correlate(&gated[s], &wide[t]));
            }
        }
        let path = (0..n).map(|s| place.get(s, time)).collect();
        let seg = Seg { from, time, centre, path, heard, between, total };
        self.past.push_back(seg.shortened());
        if self.past.len() > KEPT {
            self.past.pop_front();
        }
        self.segs.push_back(seg);
        if self.segs.len() > KEPT_WHOLE {
            self.segs.pop_front();
        }
        true
    }
}

impl Ear {
    /// It is known better now where the speakers were in the last pieces.
    fn correct_paths(&mut self, place: &Place, last: usize) {
        for seg in self.segs.iter_mut().rev().take(last) {
            seg.path = (0..self.n).map(|s| place.get(s, seg.time)).collect();
        }
        for past in self.past.iter_mut().rev().take(last) {
            past.path = (0..self.n).map(|s| place.get(s, past.time)).collect();
        }
    }

    /// The same evidence as in a `Seg`, but exact, for a few arrangements only: how far each
    /// speaker is from its path in each of them. Returns what each explains, and the total.
    fn compare(&self, segs: &[&Seg], shifts: &[Each], loud: &Each, hold: f64) -> (Vec<f64>, f64) {
        let n = self.n;
        let bins = N / 2 + 1;
        let hz = FS / N as f64;
        let share = GATE as f64 / N as f64;
        let mut heard = vec![[0.0; MOST]; shifts.len()];
        let mut between = vec![[[0.0; MOST]; MOST]; shifts.len()];
        let mut total = 0.0;
        for seg in segs {
            let gate = self.gate_at(seg.from);
            let sound = |i: usize| f64::from(self.heard.sound.get((seg.from + i) as i64));
            let y: Vec<f64> = (0..GATE).map(|i| sound(i) * gate[i]).collect();
            let y = self.fourier.spectrum(&y);
            let mut made: Vec<(usize, f64, Vec<C>)> = vec![];
            for shift in shifts {
                for s in 0..n {
                    if made.iter().any(|m| m.0 == s && m.1 == shift[s]) {
                        continue;
                    }
                    let place = (seg.path[s] + shift[s]) / 2.0;
                    let whole = place.round();
                    let first = seg.from as i64 - self.offsets[s] - whole as i64;
                    let x: Vec<f64> =
                        (0..GATE).map(|i| f64::from(self.model[s].get(first + i as i64)) * gate[i]).collect();
                    let turn = -2.0 * PI * (place - whole) / N as f64;
                    let x = self
                        .fourier
                        .spectrum(&x)
                        .iter()
                        .enumerate()
                        .map(|(k, c)| *c * C::from_polar(1.0, turn * k as f64))
                        .collect();
                    made.push((s, shift[s], x));
                }
            }
            let parts: Vec<Vec<&Vec<C>>> = shifts
                .iter()
                .map(|h| (0..n).map(|s| &made.iter().find(|m| m.0 == s && m.1 == h[s]).expect("made").2).collect())
                .collect();
            // The noise is what the better arrangement leaves over, the same for all.
            let mut noise = vec![f64::INFINITY; bins];
            for part in &parts {
                let (mut rest, mut give) = (vec![0.0; bins], vec![0.0; bins]);
                for k in 0..bins {
                    let m = (0..n).fold(C::ZERO, |m, s| m + part[s][k].scale(loud[s]));
                    rest[k] = (y[k] - m).norm_sqr();
                    give[k] = m.norm_sqr();
                }
                for ((o, r), g) in noise.iter_mut().zip(smooth(&rest)).zip(smooth(&give)) {
                    *o = o.min(r.max(0.1 * g));
                }
            }
            for k in (LOW_HZ / hz) as usize..(HIGH_HZ / hz) as usize {
                let w = share / (noise[k] + 1e-12);
                total += w * y[k].norm_sqr();
                for (j, part) in parts.iter().enumerate() {
                    for s in 0..n {
                        let x = part[s][k];
                        heard[j][s] += w * (x.re * y[k].re + x.im * y[k].im);
                        for t in s..n {
                            let z = part[t][k];
                            between[j][s][t] += w * (x.re * z.re + x.im * z.im);
                        }
                    }
                }
            }
        }
        for m in &mut between {
            for s in 0..n {
                for t in 0..s {
                    m[s][t] = m[t][s];
                }
            }
        }
        let explained = heard.iter().zip(&between).map(|(b, a)| explain(n, b, a, loud, hold).0).collect();
        (explained, total)
    }
}

/// Several pieces of evidence added up along the speakers' paths. Shift 0 is on the path.
struct Sum {
    n: usize,
    heard: Vec<Vec<f32>>,
    between: Vec<Vec<f32>>,
    total: f64,
}

impl Sum {
    fn new<'a>(n: usize, segs: impl Iterator<Item = &'a Seg>) -> Self {
        Self::along(n, segs, |seg, s| seg.path[s])
    }

    /// Along other paths than those they are thought to have taken.
    fn along<'a>(n: usize, segs: impl Iterator<Item = &'a Seg>, path: impl Fn(&Seg, usize) -> f64) -> Self {
        let size = 2 * REACH + 1;
        let mut heard = vec![vec![0.0f32; size]; n];
        let mut between = vec![vec![0.0f32; size]; n * (n + 1) / 2];
        let mut total = 0.0;
        let add = |into: &mut Vec<f32>, from: &Vec<f32>, by: f64| {
            // into[i] += from[i + by]
            let by = by.round() as i64;
            if by.unsigned_abs() as usize >= size {
                return;
            }
            let a = (-by).clamp(0, size as i64) as usize;
            let b = (size as i64 - by.max(0)).max(a as i64) as usize;
            for (x, y) in into[a..b].iter_mut().zip(&from[(a as i64 + by) as usize..]) {
                *x += y;
            }
        };
        for seg in segs {
            total += seg.total;
            for s in 0..n {
                let off = |s: usize| path(seg, s) - seg.centre[s] as f64;
                add(&mut heard[s], &seg.heard[s], off(s));
                for t in s..n {
                    add(&mut between[pair(n, s, t)], &seg.between[pair(n, s, t)], off(t) - off(s));
                }
            }
        }
        Self { n, heard, between, total }
    }

    /// With the speakers this far from their paths.
    fn explain(&self, at: &Each, usual: &Each, hold: f64) -> (f64, Each) {
        let mut b = [0.0; MOST];
        let mut a = [[0.0; MOST]; MOST];
        for s in 0..self.n {
            b[s] = near(&self.heard[s], at[s]);
            for t in s..self.n {
                a[s][t] = near(&self.between[pair(self.n, s, t)], at[t] - at[s]);
                a[t][s] = a[s][t];
            }
        }
        explain(self.n, &b, &a, usual, hold)
    }
}

fn explain_moving(n: usize, segs: &[&Seg], place: &Place, usual: &Each, hold: f64) -> (f64, Each) {
    let mut b = [0.0; MOST];
    let mut a = [[0.0; MOST]; MOST];
    for seg in segs {
        let x: Each = std::array::from_fn(|s| if s < n { place.get(s, seg.time) - seg.centre[s] as f64 } else { 0.0 });
        for s in 0..n {
            b[s] += near(&seg.heard[s], x[s]);
            for t in s..n {
                a[s][t] += near(&seg.between[pair(n, s, t)], x[t] - x[s]);
            }
        }
    }
    for s in 0..n {
        for t in 0..s {
            a[s][t] = a[t][s];
        }
    }
    explain(n, &b, &a, usual, hold)
}

/// Less power than this, compared with a moment before or after, is silence.
const SILENT: f64 = 1e-3;
/// After this many silent pieces, what was heard before counts no longer.
const PAUSE: usize = 4;
/// If not all have been heard where they should be for this long, look for them afresh.
const LOOK_AGAIN_SECONDS: f64 = 40.0;
/// How much later or earlier than during the line-up all speakers together may seem, on the grid.
const COMMON: i64 = 3_200;
/// By how much each may differ from that by itself, for a start.
const NEARBY: i64 = 24;
/// Once they have been heard for sure, they are looked for within this again.
const NEAR_MS: f64 = 25.0;
/// Within this of where all were before, less is needed to believe it.
const LIKELY_MS: f64 = 12.0;
/// How many places are looked at closely when the speakers are being recognised, and by how much one has to
/// be better than all others.
const CANDIDATES: usize = 10;
const CERTAIN: f64 = 0.05;
/// Drifts that are tried when it takes longer, and how far apart they are.
const DRIFTS: i32 = 3;
const DRIFT_MS_PER_SECOND: f64 = 0.008;
/// How firmly loudness is held where it was.
const HOLD: f64 = 0.3;
const MS: f64 = GRID;
/// The farthest slip looked for, on the grid.
const FAR: i64 = 5_300;
/// Evidence is weighed in windows of 3 s, or 2 s if it is overwhelming.
const WINDOW: usize = 6;
/// Pieces of half a second until everybody counts as in place.
const IN_PLACE: u32 = 10;
const SHORT: usize = 4;
const STRONG: f64 = 0.15;
/// Slow movements are followed in windows of 2.5 s.
const FOLLOW: usize = 5;
/// What it costs, in units of evidence per half second, to assume that a speaker moves by 0.125 ms
/// per second. Half a second of pure noise is worth about 3300 units.
const EFFORT: f64 = 4.0;
/// A speaker heard at less than this share of its usual loudness is not where it is thought to be.
const MISSING: f64 = 0.4;
/// What is weighed over a longer time needs this many pieces, has to be better by this much on average, and
/// this many times more than chance would make it: before a trial, and to confirm it.
const ENOUGH: usize = 24;
const PATIENT: f64 = 0.005;
const SURE: f64 = 4.0;
const FAIRLY: f64 = 2.5;
/// A speaker this close to its old place is back there.
const HOME_MS: f64 = 1.0;
/// Further than this all speakers hardly ever move at once, so that needs to be this much surer.
///
/// When hardly anything is heard of one speaker, "the other has slipped" and "both have" explain the sound
/// equally well. A real slip of 40 ms was recognised for minutes and not corrected because of that.
///
/// It has to be more than `LOST_SECONDS`: when less is lost, nobody notices that all seem to be early.
const ALL_ALIKE_MS: f64 = 12.0;
/// Sound that was lost or dated anew this lately may have shifted all of them by as much.
const REDATED_SECONDS: f64 = 60.0;
const UNLIKELY: f64 = 2.5;
const UNLIKELY_GAIN: f64 = 0.05;
const CLEARLY: f64 = 1.5;
/// The best of thousands of guesses looks good by chance alone.
const SURE_AMONG_MANY: f64 = 6.0;
/// Down to this it may have been turned down, if that explains what is heard.
const TURNED_DOWN: f64 = 0.15;
/// Below this share of the sound explained, nobody is heard at all.
const HEARD: f64 = 0.01;
/// How much less must be left unexplained (as a logarithm) to suspect, to believe, and to prefer
/// one explanation to another.
const SUSPECT: f64 = 0.02;
const CHASED: f64 = 0.05;
const BELIEVE: f64 = 0.02;
/// Besides, a slip must be clearly better than one of the two, nothing having happened or somebody
/// else having slipped. When the room no longer sounds as it did during the line-up, false guesses
/// pass the limits above every few minutes, but hardly ever this one.
const CLEAR: f64 = 0.1;
/// A quarter less left unexplained than by any other guess.
const OVERWHELMING: f64 = 0.3;
/// Changes up to this size glide, larger ones are made at once.
pub const GLIDE_MS: f64 = 3.0;
pub const GLIDE_MS_PER_SECOND: f64 = 2.0;
/// The trial move. It does no harm if the guess was wrong, turns the phase of everything above 1 kHz by
/// more than a circle, and is more than twice what the times of a Bluetooth speaker are wrong by.
const TRIAL_MS: f64 = 1.2;
/// A creeping speaker is brought back in steps of at most this size.
const NUDGE_MS: f64 = 1.5;
/// No speaker is taken to creep faster than this, in ms per second.
const CREEPING: f64 = 0.1;
/// Seconds of rest after a guess that was not confirmed, twice as long each time in a row.
const REST: f64 = 8.0;
const LONGEST_REST: f64 = 64.0;
/// Guesses that failed longer ago than this do not count. In a room that has changed they come every few
/// minutes.
const FORGIVEN_SECONDS: f64 = 600.0;

/// A place where the speakers may be: each on the grid, how loud they are compared with the line-up, and how
/// much of what was heard this explains.
#[derive(Clone, Copy, Debug)]
struct Found {
    at: Each,
    scale: f64,
    value: f64,
}

/// "Speaker `who` is `by` away from its path", or all of them (`who == n`).
#[derive(Clone, Copy, Debug, PartialEq)]
struct Guess {
    who: usize,
    by: f64,
    /// By how much less is left unexplained than without.
    gain: f64,
}

impl Guess {
    fn shift(&self, n: usize) -> Each {
        std::array::from_fn(|s| if s < n && (s == self.who || self.who == n) { self.by } else { 0.0 })
    }

    /// The same speaker, but where it belongs.
    fn at_home(&self) -> Guess {
        Guess { by: 0.0, ..*self }
    }

    fn like(&self, other: &Guess) -> bool {
        self.who == other.who && (self.by - other.by).abs() < 0.5 * TRIAL_MS * MS
    }
}

#[derive(Clone, Debug)]
enum State {
    Listen,
    /// Trying whether it is this speaker by moving it a little. `after`: when the trial has been
    /// heard in full, see `made`. `since`: evidence from before this is from before the slip.
    Trying {
        guess: Guess,
        trial_ms: f64,
        since: f64,
        after: f64,
    },
    /// A correction was made. `back`: how to undo it. `old`: the guess that it is wrong.
    Checking {
        who: usize,
        change_ms: f64,
        old: Guess,
        /// Whether it was not known where the speaker was.
        was_lost: bool,
        after: f64,
    },
}

/// Change one speaker's delay.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Move {
    /// Position in the list the follower was made with.
    pub speaker: usize,
    /// Positive makes it later.
    pub by_ms: f64,
    pub why: Why,
}

/// A creeping speaker that is being brought back in small steps.
#[derive(Clone, Copy, Debug)]
struct Nudged {
    who: usize,
    /// How late it was before the first step, and all steps so far.
    at_first: f64,
    total: f64,
    /// The last step, how late the speaker was before, and how fast it was creeping, in ms per second.
    step: f64,
    before: f64,
    creeping: f64,
    /// When it was asked for, and when it had been heard in full.
    began: f64,
    after: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// To see whether it is this speaker. Too small to be noticed.
    Trial,
    /// It had slipped.
    Slipped,
    /// It has crept away and is brought back in several steps that nobody notices.
    Crept,
    /// Taking back a trial or a correction that proved wrong.
    Undo,
}

/// Where the speakers are, to begin the next session with.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Whereabouts {
    /// How much later than during the line-up the microphone seems to answer, in ms.
    pub common_ms: f64,
    /// How much later each speaker is by itself than after the line-up, in ms, without corrections. `None` if
    /// it has reconnected since and can be anywhere.
    pub late_ms: Vec<Option<f64>>,
}

pub struct Follower {
    ear: Ear,
    /// Slips smaller than this are left alone, in ms.
    act_ms: f64,
    place: Option<Place>,
    /// How loud each speaker is, compared with its voice.
    loud: Each,
    /// How much louder each speaker was made since the line-up.
    turned: Each,
    before: Whereabouts,
    /// Where they were when all were last heard in place in this session.
    good: Option<Whereabouts>,
    state: State,
    /// The last guess that was good enough to suspect something, and when.
    last: Option<(f64, Guess)>,
    /// Until when speakers are not followed, because a better explanation than everybody being in
    /// place was found.
    doubt_until: f64,
    rest_until: f64,
    /// Guesses in a row that were not confirmed.
    failed: u32,
    /// A creeping speaker that is being brought back.
    nudged: Option<Nudged>,
    /// How much of the sound is usually explained.
    usual: f64,
    /// Where each speaker was at first, but for shifts they had in common.
    origin: Vec<f64>,
    /// By speaker: all changes of delay so far, in ms.
    moved: Vec<f64>,
    /// For how many pieces in a row every speaker has been heard where it should be.
    in_place: u32,
    /// Since when that has not been so.
    lost_since: Option<f64>,
    /// How fast all speakers have seemed to drift lately, on the grid per second.
    drift: f64,
    alike: Alike,
}

/// Whether all have moved or only one may show only as long as the others can be made out, and then only by a
/// little each time. So it is added up for as long as the same is suspected.
#[derive(Clone, Copy, Debug, Default)]
struct Alike {
    /// By how much somebody seems to have moved, on the grid.
    by: f64,
    /// How much has spoken for all of them lately, and how much for only one.
    all: f64,
    one: f64,
    /// Whether it was enough for all. It stays so unless enough speaks for one: once the others can no longer be
    /// made out, nothing more is learned.
    sure: bool,
}

/// Chance speaks for either by about this much each time, so this much does not count,
const BY_CHANCE: f64 = 0.01;
/// nor does more than this, or a single piece with a disturbance in it would decide.
const AT_ONCE: f64 = 0.06;
/// So much together is enough. Worked out from what was logged in a few dozen simulated rooms with speakers that are
/// hardly heard. It does not catch every case: when all jump just before the others can no longer be made out, the
/// loudest is still moved wrongly now and then.
const TOGETHER: f64 = 0.15;

impl Alike {
    /// `over`: by how much the best guess is better than each of the others.
    fn remember(&mut self, n: usize, best: &Guess, others: &[Guess], over: &[f64]) {
        let rival = |g: &Guess| (g.who == n) != (best.who == n) && (g.by - best.by).abs() < MS;
        let Some((_, over)) = others.iter().zip(over).find(|(g, _)| rival(g)) else { return };
        if (self.by - best.by).abs() > 2.0 * MS {
            *self = Self::default();
        }
        self.by = best.by;
        let for_all = if best.who == n { *over } else { -over };
        self.all = (self.all + for_all.min(AT_ONCE) - BY_CHANCE).max(0.0);
        self.one = (self.one + (-for_all).min(AT_ONCE) - BY_CHANCE).max(0.0);
        if self.all.max(self.one) > TOGETHER {
            self.sure = self.all > self.one;
        }
        log::debug!(
            "by {:+.2} ms: {for_all:+.3} for all, together {:.3} for all and {:.3} for one",
            best.by / MS,
            self.all,
            self.one
        );
    }

    fn speaks_for_all(&self, by: f64) -> bool {
        self.sure && (self.by - by).abs() < 2.0 * MS
    }
}

/// Good enough to act on, given by how much a guess is better than nothing and than all others. If another
/// guess gets half as far, too, there is no telling them apart, unless the difference is overwhelming by
/// itself: listening on until one of them happens to pass the limits would only make mistakes.
fn firm(gain: f64, lead: f64) -> bool {
    gain.min(lead) > BELIEVE && gain.max(lead) > CLEAR && lead > 0.5 * gain.min(2.0 * OVERWHELMING)
}

fn less_left(total: f64, base: f64, value: f64) -> f64 {
    ((total - base).max(1e-3 * total) / (total - value).max(1e-3 * total)).ln()
}

impl Follower {
    /// Follow these voices of the room, at most `MOST`. `rate`: the microphone's samples per second. `corrected`: by how much each speaker's delay has been corrected since the line-up, in ms.
    /// All times are in seconds, from any common start.
    pub fn new(room: &Room, which: &[usize], rate: f64, act_ms: f64, corrected: &[f64]) -> Self {
        assert!((2..=MOST).contains(&which.len()) && corrected.len() == which.len());
        Self {
            ear: Ear::new(room, which, rate),
            act_ms,
            place: None,
            loud: [0.0; MOST],
            turned: [1.0; MOST],
            before: Whereabouts { common_ms: 0.0, late_ms: vec![Some(0.0); which.len()] },
            good: None,
            state: State::Listen,
            last: None,
            doubt_until: 0.0,
            rest_until: 0.0,
            failed: 0,
            nudged: None,
            usual: 0.0,
            origin: vec![],
            moved: corrected.to_vec(),
            in_place: 0,
            lost_since: None,
            drift: 0.0,
            alike: Alike::default(),
        }
    }

    /// A block from the microphone that arrived at `time`.
    pub fn heard(&mut self, samples: &[f32], time: f64) {
        self.ear.heard.take(samples, time);
    }

    /// Until when the microphone's sound could be put in order.
    pub fn heard_until(&self) -> f64 {
        self.ear.heard.sound.end() as f64 / FS
    }

    /// The next sound a speaker played, at 16 kHz, without gaps from time 0.
    pub fn played(&mut self, speaker: usize, sound: impl IntoIterator<Item = f32>) {
        self.ear.played(speaker, sound);
    }

    /// What is known from before, if it is not that everybody is where the line-up left them.
    pub fn expect(&mut self, before: Whereabouts) {
        assert_eq!(before.late_ms.len(), self.ear.n);
        self.before = before;
    }

    /// Where the speakers are, once they have been recognised. While something is being tried it is not known.
    pub fn whereabouts(&self) -> Option<Whereabouts> {
        let (known, unproven) = match self.state {
            State::Listen => (self.last.is_none(), None),
            State::Trying { .. } => (false, None),
            State::Checking { who, was_lost, .. } => (true, Some(who).filter(|_| was_lost)),
        };
        let place = self.place.as_ref().filter(|_| known)?;
        let now = self.ear.segs.back()?.time;
        let n = self.ear.n;
        let known = |s: usize| !self.is_lost(s) && unproven != Some(s);
        let late = |s: usize| known(s).then(|| place.get(s, now) / MS + self.moved[s]);
        let late: Vec<Option<f64>> = (0..n).map(late).collect();
        let common_ms = late.iter().flatten().sum::<f64>() / late.iter().flatten().count().max(1) as f64;
        Some(Whereabouts { common_ms, late_ms: late.iter().map(|l| l.map(|l| l - common_ms)).collect() })
    }

    /// Whether the speakers have been recognised, so that slips will be noticed.
    pub fn found(&self) -> bool {
        self.place.is_some()
    }

    /// Whether every speaker has been heard in its place for a while.
    pub fn all_in_place(&self) -> bool {
        self.in_place >= IN_PLACE && (0..self.ear.n).all(|s| !self.is_lost(s))
    }

    /// Guesses in a row that did not prove right. Many mean that the room has changed.
    pub fn failed(&self) -> u32 {
        self.failed
    }

    /// Leave slips smaller than this alone, in ms.
    pub fn act_from(&mut self, ms: f64) {
        self.act_ms = ms;
    }

    /// A speaker was made louder or quieter by this factor.
    pub fn louder(&mut self, speaker: usize, factor: f64) {
        self.loud[speaker] *= factor;
        self.turned[speaker] *= factor;
    }

    /// The last move of this speaker was complete in what it played at `time`. Until then nothing that is
    /// heard says anything about it.
    pub fn made(&mut self, speaker: usize, time: f64) {
        let heard = time + self.ear.offsets[speaker] as f64 / FS + 0.08;
        if let State::Trying { after, .. } | State::Checking { after, .. } = &mut self.state
            && after.is_infinite()
        {
            *after = heard;
        }
        if let Some(nudged) = self.nudged.as_mut().filter(|n| n.after.is_infinite()) {
            nudged.after = heard;
        }
    }

    /// It is not known well when the speakers played what they did, up to `time`. So nothing that was heard
    /// of it counts. A trial that is under way is taken back.
    pub fn unsure(&mut self, time: f64) -> Option<Move> {
        let ear = &mut self.ear;
        let latest = ear.offsets.iter().copied().max().unwrap_or(0).max(0) as usize + RESPONSE;
        ear.skip_until = ear.skip_until.max((time * FS) as usize + latest);
        ear.segs.clear();
        ear.past.clear();
        self.nudged = None;
        self.last = None;
        self.in_place = 0;
        match std::mem::replace(&mut self.state, State::Listen) {
            State::Trying { guess, trial_ms, .. } => Some(self.shift(guess.who, -trial_ms, Why::Undo)),
            State::Listen | State::Checking { .. } => None,
        }
    }

    /// What to do about everything heard so far, if anything.
    pub fn think(&mut self) -> Option<Move> {
        loop {
            let nowhere = || Place { at: vec![0.0; self.ear.n], rate: vec![0.0; self.ear.n], time: 0.0 };
            let place = self.place.clone().unwrap_or_else(nowhere);
            if !self.ear.next_seg(&place, &self.loud) {
                self.ear.forget();
                return None;
            }
            if !self.ear.segs.is_empty()
                && let Some(change) = self.weigh_up()
            {
                return Some(change);
            }
        }
    }

    /// Find all speakers where the line-up left them, but for a shift they have in common.
    fn acquire(&mut self) {
        let ear = &self.ear;
        let n = ear.n;
        let count = ear.segs.len();
        if count < 8 {
            return;
        }
        let sum = Sum::new(n, ear.segs.iter().rev().take(WINDOW));
        let Some((best, lead)) = self.recognise(&sum).and_then(|found| Self::lead(n, &sum, &found)) else { return };
        log::debug!(
            "acquire {:?} ms explains {:.3}, lead {lead:.3}",
            best.at[..n].iter().map(|a| (a / MS * 100.0).round() / 100.0).collect::<Vec<_>>(),
            best.value / sum.total,
        );
        // If another place would do almost as well, wait for music that tells them apart.
        let (enough, certain) = if self.likely(&best) { (0.02, 0.5 * CERTAIN) } else { (0.05, 2.0 * CERTAIN) };
        if best.value > enough * sum.total && lead > certain {
            self.start(&sum, &best, 0.0, WINDOW);
        } else if count >= ENOUGH && ear.next % 8 == 0 {
            self.acquire_patiently();
            if self.place.is_none() && count == KEPT_WHOLE {
                self.go_back();
            }
        }
    }

    /// They are not found, all of them where they were but for a shift in common.
    fn go_back(&mut self) {
        let Some(good) = &self.good else {
            // Perhaps what was known from before is wrong.
            self.before.late_ms.iter_mut().flatten().for_each(|late| *late = 0.0);
            return;
        };
        // They have been heard for sure in this session. So most likely it was too loud in the room, or one of them
        // has slipped, which is only noticed from where they were.
        log::debug!("going on from where they were");
        let n = self.ear.n;
        let (common, slipped) = (good.common_ms * MS, self.slipped());
        self.origin = vec![common; n];
        let time = self.ear.segs.back().expect("some").time;
        let place = Place { at: (0..n).map(|s| common + slipped[s]).collect(), rate: vec![0.0; n], time };
        self.ear.correct_paths(&place, usize::MAX);
        self.place = Some(place);
    }

    /// The same by everything heard in up to half a minute. The microphone's clock is not known exactly, so
    /// that all speakers may seem to drift.
    fn acquire_patiently(&mut self) {
        let ear = &self.ear;
        let n = ear.n;
        let pieces: Vec<&Seg> = ear.segs.iter().collect();
        let end = pieces[pieces.len() - 1].time;
        let mut tried: Vec<(Found, f64)> = vec![];
        for step in -DRIFTS..=DRIFTS {
            let rate = f64::from(step) * DRIFT_MS_PER_SECOND * MS;
            let sum = Sum::along(n, pieces.iter().copied(), |seg, _| rate * (seg.time - end));
            tried.extend(self.recognise(&sum).unwrap_or_default().into_iter().map(|found| (found, rate)));
        }
        tried.sort_by(|a, b| b.0.value.total_cmp(&a.0.value));
        let Some((best, rate)) = tried.first() else { return };
        let along = |found: &Found, rate: f64| {
            let at = found.at;
            move |seg: &Seg| vec![std::array::from_fn(|s| at[s] + rate * (seg.time - end))]
        };
        let expected = self.expected();
        let usual: Each = std::array::from_fn(|s| best.scale * expected[s]);
        let mut rivals: Vec<&(Found, f64)> = vec![];
        for other in &tried[1..] {
            let apart = |f: &Found| (0..n).any(|s| (other.0.at[s] - f.at[s]).abs() > MS);
            if rivals.len() < 4 && apart(best) && rivals.iter().all(|rival| apart(&rival.0)) {
                rivals.push(other);
            }
        }
        let against =
            |rival: &&(Found, f64)| Verdict::new(&pieces, &usual, &along(best, *rate), &along(&rival.0, rival.1));
        let lead = rivals.iter().map(against).min_by(|a, b| a.sure.total_cmp(&b.sure)).unwrap_or_default();
        log::debug!(
            "acquire {:?} ms, drifting by {:+.3} ms/s, from {} pieces: lead {:+.4} sure {:+.1}",
            best.at[..n].iter().map(|a| (a / MS * 100.0).round() / 100.0).collect::<Vec<_>>(),
            rate / MS,
            pieces.len(),
            lead.gain,
            lead.sure
        );
        let sure = if self.likely(best) { SURE - 0.5 * UNLIKELY } else { SURE + 1.0 };
        if lead.sure > sure && lead.gain > 0.5 * PATIENT {
            let (best, rate, count) = (*best, *rate, pieces.len());
            let sum = Sum::along(n, self.ear.segs.iter(), |seg, _| rate * (seg.time - end));
            self.start(&sum, &best, rate, count);
        }
    }

    /// The likeliest places, best first.
    fn recognise(&self, sum: &Sum) -> Option<Vec<Found>> {
        let n = sum.n;
        if sum.total <= 0.0 {
            return None;
        }
        // Whoever was corrected had slipped by as much the other way.
        let (slipped, expected) = (self.slipped(), self.expected());
        // The microphone may take longer or shorter to answer than it did during the line-up. Besides, when
        // each speaker plays what is not known exactly, so take the best nearby for each.
        let nearby = |c: i64| -> f64 {
            let best = |s: usize| {
                let around = (c - NEARBY..=c + NEARBY).map(|c| near(&sum.heard[s], c as f64 + slipped[s]));
                around.fold(0.0, f64::max)
            };
            (0..n).map(|s| expected[s] * best(s)).sum()
        };
        // They have been heard for sure in this session, and all together they hardly ever move far.
        let middle = self.good.as_ref().map(|good| (good.common_ms * MS) as i64);
        let within = middle.map_or(-COMMON..=COMMON, |c| c - (NEAR_MS * MS) as i64..=c + (NEAR_MS * MS) as i64);
        let mut left: Vec<(i64, f64)> = within.step_by(4).map(|c| (c, nearby(c))).collect();
        let mut tried: Vec<Found> = vec![];
        while tried.len() < CANDIDATES
            && let Some((c, _)) = left.iter().copied().max_by(|a, b| a.1.total_cmp(&b.1))
        {
            left.retain(|(other, _)| (other - c).abs() > NEARBY);
            tried.push(self.settle(sum, c as f64, &slipped));
        }
        tried.sort_by(|a, b| b.value.total_cmp(&a.value));
        Some(tried)
    }

    /// Where each speaker is expected, but for what they have in common. Whoever was corrected had slipped by
    /// as much the other way.
    fn slipped(&self) -> Each {
        let late = |s: usize| self.before.late_ms[s].unwrap_or(0.0);
        std::array::from_fn(|s| self.moved.get(s).map_or(0.0, |ms| (late(s) - ms) * MS))
    }

    /// How loud each speaker is expected. One that can be anywhere is no help in finding the others.
    fn expected(&self) -> Each {
        // Unless all have reconnected. Then the one that is heard best has to do.
        let astray = self.astray();
        std::array::from_fn(|s| if astray[s] { 0.0 } else { self.turned[s] })
    }

    /// Whether this is about where all should be. The microphone hardly ever answers much later or earlier
    /// than before.
    fn likely(&self, found: &Found) -> bool {
        let slipped = self.slipped();
        let n = self.ear.n;
        let common = (0..n).map(|s| found.at[s] - slipped[s]).sum::<f64>() / n as f64;
        (common / MS - self.before.common_ms).abs() < LIKELY_MS
    }

    /// The likeliest place and by how much it is better than all others.
    fn lead(n: usize, sum: &Sum, found: &[Found]) -> Option<(Found, f64)> {
        let best = *found.first()?;
        let apart = |other: &&Found| (0..n).any(|s| (other.at[s] - best.at[s]).abs() > MS);
        let rival = found.iter().skip(1).find(apart).map_or(0.0, |r| r.value);
        Some((best, less_left(sum.total, rival.max(0.0), best.value)))
    }

    /// They have been recognised by the last pieces, drifting together at this rate.
    fn start(&mut self, sum: &Sum, found: &Found, rate: f64, pieces: usize) {
        let n = sum.n;
        let slipped = self.slipped();
        let (at, scale) = (found.at, found.scale);
        self.origin = vec![(0..n).map(|s| at[s] - slipped[s]).sum::<f64>() / n as f64; n];
        // Somebody who is not in place seems quiet, but is not. Without this the place it has slipped to
        // would not count for much.
        let expected: Each = std::array::from_fn(|s| scale * self.turned[s]);
        let loud = sum.explain(&at, &expected, 1.0).1;
        let believed = |s: usize| if loud[s] < MISSING * expected[s] { expected[s] } else { loud[s] };
        self.loud = std::array::from_fn(|s| if s < n { believed(s) } else { 0.0 });
        let ear = &mut self.ear;
        let time = ear.segs.back().expect("some").time;
        let place = Place { at: at[..n].to_vec(), rate: vec![rate; n], time };
        let from = ear.segs[ear.segs.len() - pieces].time;
        ear.past.retain(|p| p.time >= from);
        ear.correct_paths(&place, usize::MAX);
        self.place = Some(place);
    }

    /// Where exactly each speaker is, if all are later by about `common` than during the line-up.
    fn settle(&self, sum: &Sum, common: f64, slipped: &Each) -> Found {
        let n = sum.n;
        let start: Each = std::array::from_fn(|s| if s < n { common + slipped[s] } else { 0.0 });
        // As loud as in the calibration, compared with each other, or the others would be thought quiet.
        let expected = self.expected();
        let usual = |scale: f64| -> Each { std::array::from_fn(|s| scale * expected[s]) };
        // How loud the speakers are that are where they should be.
        let level = |at: &Each, scale: f64| -> f64 {
            let loud = sum.explain(at, &usual(scale), 0.1).1;
            let level: Vec<f64> =
                (0..n).filter(|s| expected[*s] > 0.0).map(|s| loud[s] / expected[s].max(1e-9)).collect();
            let top = level.iter().copied().fold(0.0, f64::max);
            let there: Vec<f64> = level.into_iter().filter(|l| *l > MISSING * top).collect();
            there.iter().sum::<f64>() / there.len().max(1) as f64
        };
        let mut at = start;
        // Without knowing how loud they are at first.
        for s in 0..n {
            let best = (-NEARBY..=NEARBY).map(|k| start[s] + k as f64);
            at[s] = best.max_by(|a, b| near(&sum.heard[s], *a).total_cmp(&near(&sum.heard[s], *b))).unwrap_or(start[s]);
        }
        let mut scale = level(&at, 0.0);
        let effort = |at: &Each| -> f64 {
            // Only what they do not have in common.
            let off: Vec<f64> = (0..n).map(|s| at[s] - start[s]).collect();
            let mean = off.iter().sum::<f64>() / n as f64;
            off.iter().map(|o| EFFORT * WINDOW as f64 * ((o - mean) / MS / 0.5).powi(2)).sum()
        };
        for _ in 0..3 {
            for s in 0..n {
                let value = |k: i32| {
                    let mut at = at;
                    at[s] += k as f64;
                    sum.explain(&at, &usual(scale), 1.0).0 - effort(&at)
                };
                at[s] += (-48..=48).max_by(|a, b| value(*a).total_cmp(&value(*b))).unwrap_or(0) as f64;
            }
            scale = level(&at, scale);
        }
        let value = sum.explain(&at, &usual(scale), 1.0).0 - effort(&at);
        Found { at, scale, value }
    }

    /// Follow slow movements, up to half a millisecond per second.
    fn follow(&mut self) {
        // During a trial everybody is followed as if the guess were right.
        let guess = match self.state {
            State::Trying { guess, .. } => Some(guess),
            _ => None,
        };
        let ear = &mut self.ear;
        let n = ear.n;
        let place = self.place.as_mut().expect("known");
        let segs: Vec<&Seg> = ear.segs.iter().rev().take(FOLLOW).collect();
        let time = segs.iter().map(|s| s.time).sum::<f64>() / segs.len() as f64;
        let shift = guess.map_or([0.0; MOST], |g| g.shift(n));
        let from =
            Place { at: (0..n).map(|s| place.get(s, time) + shift[s]).collect(), rate: place.rate.clone(), time };
        // Speakers seldom move, but the microphone's clock may take them all along.
        let value = |p: &Place| {
            let common = (0..n).map(|s| p.at[s] - from.at[s]).sum::<f64>() / n as f64;
            let effort: f64 = (0..n)
                .map(|s| (p.rate[s] / MS / 0.125).powi(2) + ((p.at[s] - from.at[s] - common) / MS / 0.1).powi(2))
                .sum();
            let effort = effort + 0.25 * (common / MS / 0.1).powi(2);
            explain_moving(n, &segs, p, &self.loud, HOLD).0 - EFFORT * segs.len() as f64 * effort
        };
        let mut best = from.clone();
        let mut top = value(&best);
        for k in -40..=40 {
            let mut p = from.clone();
            p.at.iter_mut().for_each(|a| *a += k as f64);
            let e = value(&p);
            if e > top {
                (top, best) = (e, p);
            }
        }
        for pass in 0..2 {
            for s in 0..n {
                let start = best.clone();
                let (wide, step) = if pass == 0 { (12, 1.0) } else { (4, 0.25) };
                for rate in -4..=4 {
                    for k in -wide..=wide {
                        let mut p = start.clone();
                        p.at[s] = start.at[s] + k as f64 * step;
                        p.rate[s] =
                            if pass == 0 { rate as f64 * 0.125 * MS } else { start.rate[s] + rate as f64 * 0.03 * MS };
                        let e = value(&p);
                        if e > top {
                            (top, best) = (e, p);
                        }
                    }
                }
            }
        }
        // Believed only if every speaker is heard there about as loudly as usual, compared with the
        // others. If one is missing, the others would be drawn to its sound: better wait until it
        // is found.
        let (value, g) = explain_moving(n, &segs, &best, &self.loud, 0.0);
        let total: f64 = segs.iter().map(|s| s.total).sum();
        let level = |s: usize| g[s] / self.loud[s].max(1e-9);
        let mut levels: Vec<f64> = (0..n).map(level).collect();
        levels.sort_by(|a, b| b.total_cmp(a));
        // Not compared with the loudest: when somebody turns one up, the others are not missing.
        let missing = levels[n - 1] < f64::max(0.5 * levels[1], 0.3);
        if value < HEARD * total || time < self.doubt_until && guess.is_none() || missing {
            // Until it is known better, they drift on together as they did lately.
            best = Place { rate: vec![self.drift; n], ..from.clone() };
        } else {
            let common = best.rate.iter().sum::<f64>() / n as f64;
            self.drift += 0.03 * (common.clamp(-0.1 * MS, 0.1 * MS) - self.drift);
        }
        best.at.iter_mut().zip(shift).for_each(|(a, s)| *a -= s);
        *place = best;
        let place = place.clone();
        ear.correct_paths(&place, 4);
    }

    /// The best explanation for each speaker having jumped, and for all together, best first.
    fn guesses(&self, sum: &Sum) -> Vec<Guess> {
        self.guesses_but(sum, None)
    }

    /// The same, but none like this one.
    fn guesses_but(&self, sum: &Sum, not: Option<Guess>) -> Vec<Guess> {
        let n = sum.n;
        let base = sum.explain(&[0.0; MOST], &self.loud, HOLD).0;
        let mut guesses: Vec<Guess> = (0..=n)
            .map(|who| {
                let mut best = Guess { who, by: 0.0, gain: f64::MIN };
                // Only what changes with this speaker's shift is looked up again.
                let mut heard: Each = std::array::from_fn(|s| if s < n { sum.heard[s][REACH] as f64 } else { 0.0 });
                let mut between = [[0.0; MOST]; MOST];
                for s in 0..n {
                    for t in 0..n {
                        between[s][t] = sum.between[pair(n, s.min(t), s.max(t))][REACH] as f64;
                    }
                }
                let known = |k: i64| not.is_some_and(|g| g.who == who && (g.by - k as f64).abs() < MS);
                // When exactly a speaker plays is not known, and very high notes tell tenths of a millisecond. A
                // guess chooses its place that exactly, so being in place has to be allowed the same.
                let mut home = base;
                for k in (-FAR..=FAR).filter(|k| !known(*k)) {
                    let at = (REACH as i64 + k) as usize;
                    let back = (REACH as i64 - k) as usize;
                    for s in (0..n).filter(|s| *s == who || who == n) {
                        heard[s] = sum.heard[s][at] as f64;
                    }
                    for t in (0..n).filter(|t| who < n && *t != who) {
                        let v =
                            if who < t { sum.between[pair(n, who, t)][back] } else { sum.between[pair(n, t, who)][at] };
                        between[who][t] = v as f64;
                        between[t][who] = v as f64;
                    }
                    let value = explain(n, &heard, &between, &self.loud, HOLD).0;
                    if k.abs() <= NEARBY {
                        home = home.max(value);
                    } else if value > best.gain {
                        best = Guess { who, by: k as f64, gain: value };
                    }
                }
                let gain = less_left(sum.total, home, best.gain);
                Guess { gain: if self.unlikely(&best) { gain - UNLIKELY_GAIN } else { gain }, ..best }
            })
            .collect();
        guesses.sort_by(|a, b| b.gain.total_cmp(&a.gain));
        guesses
    }

    /// Weigh a guess against everybody being in place and against the other guesses, exactly.
    /// Returns by how much it is better than nothing, and than the best of the others.
    fn weigh(&self, segs: &[&Seg], guess: &Guess, others: &[Guess]) -> (f64, f64) {
        let (gain, over) = self.weigh_each(segs, guess, others);
        (gain, over.into_iter().reduce(f64::min).unwrap_or(gain))
    }

    /// The same, but by how much it is better than each of the others.
    fn weigh_each(&self, segs: &[&Seg], guess: &Guess, others: &[Guess]) -> (f64, Vec<f64>) {
        let ear = &self.ear;
        let sum = Sum::new(ear.n, segs.iter().copied());
        let near = |by: f64| {
            let around = (-NEARBY..=NEARBY).map(|k| Guess { by: by + k as f64, ..*guess }.shift(ear.n));
            let best = around.max_by(|a, b| {
                let value = |at: &Each| sum.explain(at, &self.loud, HOLD).0;
                value(a).total_cmp(&value(b))
            });
            best.expect("some")
        };
        // With others to compare it with, the guess is the best of its kind already.
        let mut shifts = vec![near(0.0), if others.is_empty() { near(guess.by) } else { guess.shift(ear.n) }];
        shifts.extend(others.iter().map(|o| o.shift(ear.n)));
        let (values, total) = ear.compare(segs, &shifts, &self.loud, HOLD);
        let gain = less_left(total, values[0], values[1]);
        // This is about a few seconds. In music with a strict beat, a shift by a sixteenth note can fit better than
        // the truth for that long, and then it hardly matters whether it is one speaker or all. So here even
        // unlikely guesses count in full.
        (gain, values[2..].iter().map(|other| less_left(total, *other, values[1])).collect())
    }

    /// Whether this speaker is heard about as loudly as usual if the guess is right.
    fn is_there(&self, segs: &[&Seg], guess: &Guess) -> bool {
        let sum = Sum::new(self.ear.n, segs.iter().copied());
        let loud = sum.explain(&guess.shift(self.ear.n), &self.loud, 0.0).1;
        loud[guess.who] > MISSING * self.loud[guess.who]
    }

    /// Whether this speaker and another to compare it with are heard about as loudly as usual if the guess is
    /// right. If not, something else has happened, and nothing is certain.
    fn enough_there(&self, segs: &[&Seg], guess: &Guess) -> bool {
        let sum = Sum::new(self.ear.n, segs.iter().copied());
        let loud = sum.explain(&guess.shift(self.ear.n), &self.loud, 0.0).1;
        log::debug!(
            "then as loud as usual: {:.2?}",
            (0..self.ear.n).map(|s| loud[s] / self.loud[s]).collect::<Vec<_>>()
        );
        let there = |s: usize| loud[s] > MISSING * self.loud[s];
        there(guess.who) && (0..self.ear.n).filter(|s| there(*s)).count() >= 2
    }

    /// How late each speaker is, corrections included, compared with the others' middle.
    fn late(&self) -> Vec<f64> {
        let ear = &self.ear;
        let n = ear.n;
        let place = self.place.as_ref().expect("known");
        let now = ear.segs.back().expect("some").time;
        let late: Vec<f64> = (0..n).map(|s| place.get(s, now) / MS + self.moved[s]).collect();
        (0..n)
            .map(|s| late[s] - (0..n).filter(|t| *t != s).map(|t| late[t]).sum::<f64>() / (n - 1).max(1) as f64)
            .collect()
    }

    fn shift(&mut self, speaker: usize, by_ms: f64, why: Why) -> Move {
        self.moved[speaker] += by_ms;
        Move { speaker, by_ms, why }
    }

    fn rest(&mut self, now: f64) {
        self.rest_until = now + (REST * f64::from(1 << self.failed.min(8))).min(LONGEST_REST);
        self.failed += 1;
    }

    /// Put a speaker back that is where the guess says since then. `trial_ms`: what it was moved already.
    fn correct(&mut self, guess: Guess, since: f64, trial_ms: f64) -> Move {
        let who = guess.who;
        let late = self.late()[who] + guess.by / MS;
        let was_lost = self.is_lost(who);
        self.accept(guess, since);
        self.in_place = 0;
        let old = Guess { by: -guess.by, ..guess };
        self.state = State::Checking { who, change_ms: trial_ms - late, old, was_lost, after: f64::INFINITY };
        self.shift(who, -late, Why::Slipped)
    }

    /// Whether it is not certain yet that they were recognised in the right place: all of them have never been
    /// heard there. Then it is more likely that this was wrong than that one has slipped just now.
    fn doubtful(&self, who: usize) -> bool {
        self.good.is_none() && !self.is_lost(who)
    }

    /// Whether this speaker has reconnected and has not been found yet. Then it is most likely the one that is
    /// elsewhere, and as it can be anywhere, a wrong guess does little harm.
    fn is_lost(&self, who: usize) -> bool {
        self.before.late_ms.get(who) == Some(&None)
    }

    /// The speakers that are lost, unless all are.
    fn astray(&self) -> [bool; MOST] {
        let all = (0..self.ear.n).all(|s| self.is_lost(s));
        std::array::from_fn(|s| self.is_lost(s) && !all)
    }

    fn accept(&mut self, guess: Guess, since: f64) {
        self.nudged = None;
        self.alike = Alike::default();
        if self.is_lost(guess.who) {
            self.before.late_ms[guess.who] = Some(0.0);
        }
        let ear = &mut self.ear;
        ear.segs.retain(|s| s.time > since);
        let shift = guess.shift(ear.n);
        let place = self.place.as_mut().expect("known");
        for s in 0..ear.n {
            place.at[s] += shift[s];
            if guess.who == ear.n {
                self.origin[s] += shift[s];
            }
            ear.segs.iter_mut().for_each(|seg| seg.path[s] += shift[s]);
            ear.past.iter_mut().filter(|p| p.time > since).for_each(|p| p.path[s] += shift[s]);
        }
        self.last = None;
        self.doubt_until = 0.0;
    }

    fn weigh_up(&mut self) -> Option<Move> {
        if self.place.is_none() {
            self.acquire();
            return None;
        }
        self.follow();
        let ear = &self.ear;
        let n = ear.n;
        let now = ear.segs.back().expect("some").time;
        match self.state.clone() {
            State::Listen => {
                let change = self.listen(now);
                // It may just have given up where the speakers were.
                if change.is_some() || self.place.is_none() { change } else { self.listen_patiently(now) }
            }
            State::Trying { guess, trial_ms, since, after } => {
                let segs: Vec<&Seg> = ear.segs.iter().filter(|s| s.from as f64 / FS > after).collect();
                if segs.len() < SHORT || segs.len() % 2 != 0 {
                    return None;
                }
                let sum = Sum::new(n, segs.iter().copied());
                let guesses = self.guesses(&sum);
                let same = guesses[0].like(&guess);
                let others: Vec<Guess> = guesses.iter().filter(|g| !g.like(&guess)).copied().collect();
                let sharper = if same { guesses[0] } else { guess };
                // In simulated rooms, right guesses were confirmed by 0.17 and more, wrong ones by up to 0.11.
                // Listening on until chance confirms it would only make mistakes.
                let quick = segs.len() <= 2 * WINDOW;
                let (gain, lead) = if quick { self.weigh(&segs, &sharper, &others) } else { (0.0, 0.0) };
                log::debug!(
                    "tried {} {:+.2} ms: gain {gain:.3} lead {lead:.3} over {} {:+.2} ms, {} pieces",
                    guess.who,
                    guess.by / MS,
                    others[0].who,
                    others[0].by / MS,
                    segs.len()
                );
                let enough = quick && gain.min(lead) > STRONG && (segs.len() < WINDOW || firm(gain, lead));
                // Asked too often, chance would say yes at some time.
                let patient = segs.len() >= ENOUGH / 2 && segs.len() % (2 * OPINION) == 0 && {
                    let ours = |p: &Seg| self.shifted(p, &guess, 0.0);
                    let than_nothing =
                        Verdict::new(&segs, &self.loud, &ours, &|p| self.shifted(p, &guess.at_home(), 0.0));
                    // If it is somebody else's sound, it has stayed where it was.
                    let stayed = |p: &Seg| self.shifted(p, &guess, -trial_ms * MS);
                    let than_stayed = Verdict::new(&segs, &self.loud, &ours, &stayed);
                    let lead = self.lead_over(&segs, &sum, &guess, &others);
                    let least = [than_nothing, than_stayed, lead].map(|v| v.sure).into_iter().fold(f64::MAX, f64::min);
                    log::debug!(
                        "tried {} for long: better {:+.1}, moved along {:+.1}, lead {:+.1}",
                        guess.who,
                        than_nothing.sure,
                        than_stayed.sure,
                        lead.sure
                    );
                    // Music with a strict beat may fit as well elsewhere, but for a little of being out of place.
                    let better = guesses.iter().any(|g| g.like(&guess) && g.gain > 0.0);
                    let yes = least > FAIRLY && better && self.is_there(&segs, if same { &sharper } else { &guess });
                    if least < -FAIRLY || !yes && segs.len() >= KEPT_WHOLE - 4 {
                        self.state = State::Listen;
                        self.rest(now);
                        return Some(self.shift(guess.who, -trial_ms, Why::Undo));
                    }
                    yes
                };
                let sharper = if patient && !same { guess } else { sharper };
                let there = || self.enough_there(&segs, &sharper);
                if same && enough && there() || patient {
                    return Some(self.correct(sharper, since, trial_ms));
                }
                None
            }
            State::Checking { who, change_ms, old, was_lost, after } => {
                let segs: Vec<&Seg> = ear.segs.iter().filter(|s| s.from as f64 / FS > after).collect();
                if segs.len() < WINDOW {
                    return None;
                }
                let (gain, _) = self.weigh(&segs, &old, &[]);
                let home = old.at_home();
                let long =
                    Verdict::new(&segs, &self.loud, &|p| self.shifted(p, &old, 0.0), &|p| self.shifted(p, &home, 0.0));
                log::debug!(
                    "check {who}: without it {gain:+.3}, for long sure {:+.1}, {} pieces",
                    long.sure,
                    segs.len()
                );
                let wrong = gain > STRONG || segs.len() >= ENOUGH / 2 && long.sure > FAIRLY;
                let right = gain < -STRONG || segs.len() >= ENOUGH / 2 && long.sure < -FAIRLY;
                if !wrong && !right && segs.len() < 2 * ENOUGH {
                    return None;
                }
                self.state = State::Listen;
                if wrong {
                    self.accept(old, now - 0.5 * WINDOW as f64);
                    if was_lost {
                        self.before.late_ms[who] = None;
                    }
                    self.rest(now);
                    return Some(self.shift(who, -change_ms, Why::Undo));
                }
                self.failed = 0;
                None
            }
        }
    }

    fn listen(&mut self, now: f64) -> Option<Move> {
        let ear = &self.ear;
        let n = ear.n;
        if ear.segs.len() < WINDOW {
            return None;
        }
        let sum = Sum::new(n, ear.segs.iter().rev().take(WINDOW));
        let (value, loud) = sum.explain(&[0.0; MOST], &self.loud, HOLD);
        let alone = sum.explain(&[0.0; MOST], &self.loud, 0.0).1;
        let present = (0..n).all(|s| alone[s] > MISSING * self.loud[s]);
        self.in_place = if present && self.last.is_none() { self.in_place + 1 } else { 0 };
        if self.in_place >= IN_PLACE && now > self.rest_until + FORGIVEN_SECONDS {
            self.failed = 0;
        }
        if self.all_in_place() {
            self.good = self.whereabouts().or(self.good.take());
        }
        if self.in_place > 0 {
            self.lost_since = None;
            self.alike = Alike::default();
        } else if now - *self.lost_since.get_or_insert(now)
            > if self.good.is_none() { 0.5 * LOOK_AGAIN_SECONDS } else { LOOK_AGAIN_SECONDS }
        {
            // Perhaps they are not where they were thought to be at first, or the microphone answers
            // later than it did.
            self.lost_since = None;
            self.last = None;
            self.nudged = None;
            self.place = None;
            self.before = self.good.clone().unwrap_or(self.before.clone());
            let nowhere = Place { at: vec![0.0; self.ear.n], rate: vec![0.0; self.ear.n], time: 0.0 };
            self.ear.correct_paths(&nowhere, usize::MAX);
            return None;
        }
        let share = value / sum.total;
        if !share.is_finite() || share > 1.5 {
            // The microphone gives nothing but zeros, or a loud beat fell on the soft edge of a piece.
            // There is nothing to be learned from that.
            self.last = None;
            return None;
        }
        let odd = share < 0.9 * self.usual || self.last.is_some();
        if !odd {
            self.usual += 0.1 * (share - self.usual);
            // Automatic gain and volume knobs, slowly, and never down to nothing.
            for (usual, now) in self.loud.iter_mut().zip(loud) {
                *usual += 0.05 * (now.max(0.3 * *usual) - *usual);
            }
        }
        // The wide search is the most work. While all looks well, once a second is enough.
        if !odd && (now * 2.0) as usize % 2 == 0 {
            return self.creep(now);
        }
        let mut size = WINDOW;
        let mut guesses = self.guesses(&sum);
        if odd {
            let short = Sum::new(n, ear.segs.iter().rev().take(SHORT));
            let quick = self.guesses(&short);
            if quick[0].gain > STRONG && !quick[0].like(&guesses[0]) {
                (guesses, size) = (quick, SHORT);
            }
        }
        let best = guesses[0];
        // Somebody may have turned a speaker up or down with its own buttons.
        let quieter = (0..n).all(|s| alone[s] > TURNED_DOWN * self.loud[s]);
        let louder = less_left(sum.total, value, sum.explain(&[0.0; MOST], &self.loud, 0.0).0);
        if quieter && louder > SUSPECT && louder > 0.5 * best.gain {
            for (usual, now) in self.loud.iter_mut().zip(alone) {
                *usual += 0.5 * (now - *usual);
            }
            self.last = None;
            return None;
        }
        if odd && best.gain < STRONG {
            self.chase();
        }
        if best.gain < SUSPECT || now < self.rest_until {
            self.last = None;
            return self.creep(now);
        }
        let before = self.last.replace((now, best));
        let again = before.is_some_and(|(_, b)| b.like(&best));
        if !again && best.gain < STRONG {
            return None;
        }
        let ear = &self.ear;
        let segs: Vec<&Seg> = ear.segs.iter().rev().take(size).collect();
        let since = segs.last().expect("some").time - 0.6;
        let (gain, over) = self.weigh_each(&segs, &best, &guesses[1..]);
        let lead = over.iter().copied().fold(f64::MAX, f64::min);
        self.alike.remember(n, &best, &guesses[1..], &over);
        if gain > CLEAR {
            self.doubt_until = now + 3.0;
        }
        log::debug!(
            "suspect {} by {:+.2} ms: gain {gain:.3} lead {lead:.3} (coarse {:.3}, {size} pieces)",
            best.who,
            best.by / MS,
            best.gain
        );
        if best.who == n {
            // Everybody alike: nothing to correct. If it was not everybody, whoever stayed behind is
            // looked for next. Even if it is unlikely, it should not take long to believe it: when the others can
            // no longer be made out, it would seem to be the loudest that has slipped.
            let believed = !self.unlikely(&best) || firm(gain, lead) || again && lead > STRONG;
            if gain > CLEAR && lead > 0.5 * CLEAR && believed {
                self.accept(best, since);
            }
            return None;
        }
        if !firm(gain, lead) || size == SHORT && gain.min(lead) < STRONG || !self.enough_there(&segs, &best) {
            return None;
        }
        let late = self.late()[best.who] + best.by / MS;
        if late.abs() < self.act_ms {
            self.accept(best, since);
            return None;
        }
        if self.is_lost(best.who) && gain.min(lead) > STRONG {
            return Some(self.correct(best, since, 0.0));
        }
        if self.doubtful(best.who) {
            return None;
        }
        let trial_ms = -TRIAL_MS * late.signum();
        self.state = State::Trying { guess: best, trial_ms, since, after: f64::INFINITY };
        self.last = None;
        Some(self.shift(best.who, trial_ms, Why::Trial))
    }

    /// Look for a speaker that has slipped in all that was heard in up to half a minute. With real microphones
    /// a few seconds of music seldom tell, but they add up.
    fn listen_patiently(&mut self, now: f64) -> Option<Move> {
        let ear = &self.ear;
        let (n, count) = (ear.n, ear.segs.len());
        if now < self.rest_until || count < ENOUGH || (now * 2.0) as usize % OPINION != 0 {
            return None;
        }
        self.find_the_lost();
        for length in [ENOUGH, KEPT_WHOLE] {
            if length > ENOUGH && count < ENOUGH + 8 {
                break;
            }
            let pieces: Vec<&Seg> = self.ear.segs.range(count.saturating_sub(length)..).collect();
            let sum = Sum::new(n, pieces.iter().copied());
            let guesses = self.guesses(&sum);
            let best = guesses[0];
            if best.gain < PATIENT {
                continue;
            }
            let home = best.at_home();
            let ours = |p: &Seg| self.shifted(p, &best, 0.0);
            let gains = Verdict::opinions(&pieces, &self.loud, &ours, &|p| self.shifted(p, &home, 0.0));
            let better = Verdict::of(&gains);
            if better.sure < if self.is_lost(best.who) { SURE } else { SURE_AMONG_MANY } {
                continue;
            }
            if best.who < n && self.good.is_some() && self.unlikely(&Guess { who: n, ..best }) {
                // One is seen elsewhere from where they are thought to be. Looking for all of them again would
                // only find the one, and take it for all.
                self.lost_since = None;
            }
            let lead = self.lead_over(&pieces, &sum, &best, &guesses[1..]);
            log::debug!(
                "patiently suspect {} by {:+.2} ms: gain {:+.4} sure {:+.1}, lead {:+.4} sure {:+.1}, {} pieces",
                best.who,
                best.by / MS,
                better.gain,
                better.sure,
                lead.gain,
                lead.sure,
                pieces.len()
            );
            if lead.sure < if self.unlikely(&best) { SURE + UNLIKELY } else { SURE } {
                continue;
            }
            // It is where it is since the moment from which on this explains the most.
            let mut sum = 0.0;
            let sums = gains.iter().rev().map(|g| {
                sum += g;
                sum
            });
            let later = sums.enumerate().max_by(|a, b| a.1.total_cmp(&b.1)).map_or(0, |(i, _)| i + 1);
            let since = pieces[(gains.len() - later) * OPINION].time - 0.1;
            let late = self.late().get(best.who).map(|late| late + best.by / MS);
            match late.filter(|late| late.abs() >= self.act_ms) {
                Some(_) if self.is_lost(best.who) && lead.sure > SURE_AMONG_MANY => {
                    return Some(self.correct(best, since, 0.0));
                }
                Some(_) if self.doubtful(best.who) && lead.sure < SURE_AMONG_MANY => {}
                Some(late) if self.is_there(&pieces, &best) => {
                    let trial_ms = -TRIAL_MS * late.signum();
                    self.state = State::Trying { guess: best, trial_ms, since, after: f64::INFINITY };
                    self.last = None;
                    return Some(self.shift(best.who, trial_ms, Why::Trial));
                }
                Some(_) => {}
                None => {
                    self.accept(best, since);
                    return None;
                }
            }
        }
        None
    }

    /// Shifts that all have in common come from the microphone: from its clock, which only does a little at a
    /// time, or from lost sound, and how much was lost is known by when the rest arrived.
    fn unlikely(&self, guess: &Guess) -> bool {
        if guess.who < self.ear.n || self.place.is_none() {
            return false;
        }
        let now = self.ear.segs.back().map_or(0.0, |s| s.time);
        let limit = ALL_ALIKE_MS + 1000.0 * self.ear.heard.dated_lately(now);
        let by = guess.by / MS;
        // Whoever is heard elsewhere may have been followed there for a part of the way.
        let most = self.late().iter().map(|late| (late + by).abs()).fold(by.abs(), f64::max);
        by.abs() > 0.5 * limit && most > limit && !self.alike.speaks_for_all(guess.by)
    }

    /// A speaker that has reconnected may be back where it was.
    fn find_the_lost(&mut self) {
        for who in 0..self.ear.n {
            // It may have been followed to somebody else's sound.
            let home = |p: &&Seg| self.late_then(p, who).abs() < HOME_MS;
            let pieces: Vec<&Seg> = self.ear.past.iter().rev().take_while(home).collect();
            if !self.is_lost(who) || pieces.len() < ENOUGH {
                continue;
            }
            // Noise would fit as well anywhere around it, and just as well if it could choose exactly where, as
            // whoever follows a speaker does.
            let around = |p: &Seg| {
                let ways = [-19.0, -13.0, -7.0, 7.0, 13.0, 19.0].iter();
                let ways = ways.flat_map(|ms| (-4..=4).map(move |step| ms * MS + 4.0 * f64::from(step)));
                ways.map(|by| {
                    let mut at = p.there();
                    at[who] += by;
                    at
                })
                .collect()
            };
            let here = Verdict::new(&pieces, &self.loud, &|p| vec![p.there()], &around);
            // Nor may it be heard better anywhere else, an echo of it could be here.
            let elsewhere = || {
                let segs = self.ear.segs.range(self.ear.segs.len().saturating_sub(pieces.len())..);
                let guesses = self.guesses(&Sum::new(self.ear.n, segs));
                guesses.iter().find(|g| g.who == who).map_or(0.0, |g| g.gain)
            };
            log::debug!("lost {who} here: gain {:+.4} sure {:+.1}", here.gain, here.sure);
            if here.sure > SURE && here.gain > 3.0 * PATIENT && elsewhere() < 0.2 * here.gain {
                log::debug!("speaker {who} is back where it was: gain {:+.4} sure {:+.1}", here.gain, here.sure);
                self.before.late_ms[who] = Some(0.0);
                return;
            }
        }
    }

    /// Everybody where they are followed to, but for a guess, give or take a little, and `by` later.
    fn shifted(&self, seg: &Seg, guess: &Guess, by: f64) -> Vec<Each> {
        let (at, shift) = (seg.there(), guess.shift(self.ear.n));
        let moves = |s: usize| s == guess.who || guess.who == self.ear.n;
        let ways = (-5..=5).map(|step| 3.0 * f64::from(step));
        ways.map(|slack| std::array::from_fn(|s| if moves(s) { at[s] + shift[s] + by + slack } else { at[s] }))
            .collect()
    }

    /// How much better a guess is than the best of all others.
    fn lead_over(&self, pieces: &[&Seg], sum: &Sum, guess: &Guess, others: &[Guess]) -> Verdict {
        let mut others = others.to_vec();
        others.extend(self.guesses_but(sum, Some(*guess)).into_iter().find(|g| g.who == guess.who));
        let against = |other: &Guess| {
            let ours = |p: &Seg| self.shifted(p, guess, 0.0);
            let verdict = Verdict::new(pieces, &self.loud, &ours, &|p| self.shifted(p, other, 0.0));
            let instead = self.is_lost(guess.who) && other.who != guess.who;
            let bonus = match () {
                // Only if it were clearly better. But while it is in doubt whether they were recognised in the
                // right place, that is just what may have happened.
                _ if self.unlikely(other) && !self.doubtful(guess.who) => SURE + CLEARLY,
                _ if self.unlikely(other) || instead => UNLIKELY,
                _ => 0.0,
            };
            Verdict { sure: verdict.sure + bonus, ..verdict }
        };
        others.iter().map(against).min_by(|a, b| a.sure.total_cmp(&b.sure)).unwrap_or_default()
    }

    /// Bring back what has crept away, so slowly that nobody notices.
    fn creep(&mut self, now: f64) -> Option<Move> {
        let late = self.late();
        if let Some(nudged) = self.nudged {
            return self.nudge_on(nudged, late[nudged.who], now);
        }
        if self.nudged.is_some() || late.iter().all(|l| l.abs() < self.act_ms) || now < self.rest_until {
            return None;
        }
        // Of two that differ, the one that is not where it was has slipped.
        let place = self.place.as_ref().expect("known");
        let away = |s: usize| (place.get(s, now) - self.origin[s]) / MS + self.moved[s];
        let who = if late.len() == 2 {
            if away(0).abs() > away(1).abs() { 0 } else { 1 }
        } else {
            (0..late.len()).max_by(|a, b| late[*a].abs().total_cmp(&late[*b].abs()))?
        };
        let segs: Vec<&Seg> = self.ear.segs.iter().rev().take(WINDOW).collect();
        let home = Guess { who, by: -late[who] * MS, gain: 0.0 };
        let (gain, _) = self.weigh(&segs, &home, &[]);
        let (long, pieces) = self.crept_for_long(who, late[who]);
        log::debug!(
            "crept {who} {:+.2} ms: in place {gain:+.3}, for long {:+.4} sure {:+.1}, {pieces} pieces",
            late[who],
            long.gain,
            long.sure
        );
        // Single notes can mislead for a few seconds, however clear they are.
        let quick = gain < -CLEAR && long.sure > FAIRLY;
        let patient = long.gain > PATIENT && long.sure > SURE;
        if !quick && !patient {
            return None;
        }
        self.nudge(Nudged {
            who,
            at_first: late[who],
            total: 0.0,
            step: 0.0,
            before: late[who],
            creeping: 0.0,
            began: now,
            after: f64::INFINITY,
        })
    }

    /// The next step towards its place.
    fn nudge(&mut self, nudged: Nudged) -> Option<Move> {
        let Nudged { who, before, total, .. } = nudged;
        let step = -before.clamp(-NUDGE_MS, NUDGE_MS);
        let earlier = self.ear.past.iter().rev().find(|p| p.time < self.ear.past[self.ear.past.len() - 1].time - 10.0);
        let earlier = earlier.map(|p| self.late_then(p, who));
        // Per second. The steps so far are no creeping.
        let creeping = earlier.map_or(0.0, |earlier| (before - earlier) / 10.0).clamp(-CREEPING, CREEPING);
        // The last bit is too small to tell, and to matter.
        let more = before.abs() > NUDGE_MS;
        self.nudged = more.then_some(Nudged { total: total + step, step, creeping, after: f64::INFINITY, ..nudged });
        Some(self.shift(who, step, Why::Crept))
    }

    /// Go on once new sound has shown that the speaker came along with the last step. If it did not, that was
    /// somebody else's sound, and the step is taken back.
    fn nudge_on(&mut self, nudged: Nudged, late: f64, now: f64) -> Option<Move> {
        let Nudged { who, at_first, total, step, before, creeping, began, after } = nudged;
        let new = |p: &&Seg| p.time - (GATE / 2) as f64 / FS > after;
        let pieces: Vec<&Seg> = self.ear.past.iter().filter(new).collect();
        if pieces.len() < 3 * OPINION {
            return None;
        }
        let moved = self.moved[who] - step;
        let along = |p: &Seg| {
            let place = self.others_then(p, who) + before + creeping * (p.time - after) - moved;
            self.elsewhere(p, who, place * MS)
        };
        let stayed = |p: &Seg| {
            let place = self.others_then(p, who) + before + creeping * (p.time - after) - moved - step;
            self.elsewhere(p, who, place * MS)
        };
        let came = Verdict::new(&pieces, &self.loud, &along, &stayed);
        // Wherever it is followed to, it has to be nearer by the whole step, but for its own creeping.
        let share = (late - before - creeping * (now - began)) / step;
        log::debug!(
            "nudged {who} by {step:+.1} ms, {total:+.1} in all: came {:.0} %, sure {:+.1}, {} pieces, still {late:+.2}",
            share * 100.0,
            came.sure,
            pieces.len()
        );
        // Creeping on is no reason to follow it without end.
        let too_far = total.abs() > 1.5 * at_first.abs() + 2.0 * NUDGE_MS;
        if share < 0.4 || came.sure < -FAIRLY || too_far || pieces.len() >= ENOUGH {
            self.nudged = None;
            self.rest(now);
            return Some(self.shift(who, -step, Why::Undo));
        }
        // Where nothing is heard of a speaker it is not followed either, and seems to have come all the way.
        if share < 0.7 || came.sure < 0.5 {
            return None;
        }
        self.nudged = None;
        if late.abs() < 0.5 * NUDGE_MS || late * at_first < 0.0 {
            return None;
        }
        if total.abs() > 1.5 * NUDGE_MS && late.abs() > 3.0 * NUDGE_MS {
            // It is the right one, and the rest would take long. If it does not come along, that is noticed.
            let old = Guess { who, by: late * MS, gain: 0.0 };
            self.state = State::Checking { who, change_ms: -late, old, was_lost: false, after: f64::INFINITY };
            return Some(self.shift(who, -late, Why::Slipped));
        }
        self.nudge(Nudged { before: late, began: now, ..nudged })
    }

    /// How late a speaker was at that time, corrections made since included, compared with the others.
    fn late_then(&self, past: &Seg, who: usize) -> f64 {
        past.path[who] / MS + self.moved[who] - self.others_then(past, who)
    }

    fn others_then(&self, past: &Seg, who: usize) -> f64 {
        let n = self.ear.n;
        (0..n).filter(|t| *t != who).map(|t| past.path[t] / MS + self.moved[t]).sum::<f64>() / (n - 1).max(1) as f64
    }

    /// One speaker elsewhere than it was followed to, give or take a little.
    fn elsewhere(&self, past: &Seg, who: usize, place: f64) -> Vec<Each> {
        let at = past.there();
        let ways = [-12.0, -6.0, 0.0, 6.0, 12.0].iter().map(|slack| {
            let mut at = at;
            at[who] = place + slack;
            at
        });
        ways.collect()
    }

    /// Everybody in place: this speaker where it belongs, or the others where it is, or halfway.
    fn at_home(&self, past: &Seg, who: usize) -> Vec<Each> {
        let late = self.late_then(past, who) * MS;
        let ways = [0.0, 0.5, 1.0].iter().flat_map(|share| {
            let mut ways = self.elsewhere(past, who, past.path[who] - late * (1.0 - share));
            for at in &mut ways {
                (0..self.ear.n).filter(|s| *s != who).for_each(|s| at[s] += late * share);
            }
            ways
        });
        ways.collect()
    }

    /// Whether this speaker has been heard away from its place all along lately. With real microphones a few
    /// seconds of music seldom tell, but they add up.
    fn crept_for_long(&self, who: usize, late: f64) -> (Verdict, usize) {
        let away = |past: &&Seg| self.late_then(past, who) * late.signum() > 0.6 * late.abs();
        let mut past: Vec<&Seg> = self.ear.past.iter().rev().take_while(away).collect();
        if past.len() < ENOUGH / 2 {
            return (Verdict::default(), 0);
        }
        past.reverse();
        let here = |past: &Seg| vec![past.there()];
        (Verdict::new(&past, &self.loud, &here, &|past| self.at_home(past, who)), past.len())
    }

    /// Look for a speaker that moved away while creeping too fast to be followed.
    fn chase(&mut self) {
        let ear = &mut self.ear;
        let n = ear.n;
        let place = self.place.as_mut().expect("known");
        let segs: Vec<&Seg> = ear.segs.iter().rev().take(WINDOW).collect();
        let time = segs.iter().map(|s| s.time).sum::<f64>() / segs.len() as f64;
        let total: f64 = segs.iter().map(|s| s.total).sum();
        let from = Place { at: (0..n).map(|s| place.get(s, time)).collect(), rate: vec![0.0; n], time };
        let base = explain_moving(n, &segs, place, &self.loud, HOLD).0;
        let mut best = (f64::MIN, from.clone());
        let mut still = f64::MIN;
        for s in 0..n {
            for rate in -5..=5 {
                for k in -160..=160 {
                    let mut p = from.clone();
                    p.at[s] += k as f64;
                    p.rate[s] = rate as f64 * 0.1 * MS;
                    let e = explain_moving(n, &segs, &p, &self.loud, HOLD).0;
                    if rate == 0 {
                        still = still.max(e);
                    }
                    if e > best.0 {
                        best = (e, p);
                    }
                }
            }
        }
        if less_left(total, base, best.0) > CHASED && less_left(total, still, best.0) > 0.5 * SUSPECT {
            log::debug!(
                "chased to {:?} at {:?} per s",
                best.1.at.iter().zip(&from.at).map(|(a, b)| (a - b) / MS).collect::<Vec<_>>(),
                best.1.rate.iter().map(|r| r / MS).collect::<Vec<_>>()
            );
            *place = best.1;
            let place = place.clone();
            ear.correct_paths(&place, WINDOW);
        }
    }
}
