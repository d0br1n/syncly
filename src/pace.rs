//! When speakers really played what they were given.

use std::collections::VecDeque;

use crate::calibrate::Plan;
use crate::clock::Line;
use crate::renderer::{Block, Trail};
use crate::ring::RATE;

/// When a speaker played its samples. A device's own clock is steady, but what the system says about it is
/// not: for Bluetooth it is wrong by some milliseconds, differently ten times a second. So this draws a
/// straight line through a minute of it, and starts a new one when the device has skipped or stalled.
#[derive(Default)]
pub struct Pace {
    /// Sample and time of blocks, and how many seconds the renderer reckoned with for each sample.
    said: VecDeque<(f64, f64, f64)>,
    /// Time of sample 0 and seconds per sample, as well as it is known now. Every new block changes this a
    /// little, and sound worked out with it would be torn apart.
    pub fit: Option<(f64, f64)>,
    /// The same, but following so gently that sound stays in one piece.
    pub line: Option<(f64, f64)>,
    /// When the present stretch without skips and stalls began.
    pub since: f64,
    /// Seconds per sample, as known from an earlier stretch.
    known: Option<f64>,
    /// How far blocks usually are from the line.
    spread: f64,
    drawn: f64,
}

const PACE_SECONDS: f64 = 60.0;
const DRAW_SECONDS: f64 = 0.25;
/// Farther from the others than this, a block is not believed.
const WILD_SECONDS: f64 = 0.015;
/// If blocks are this far from the line on average for this long, the device has skipped or stalled. More is
/// needed where the times are wrong by much, as a share of that, and while the line is young.
const STEP_SECONDS: f64 = 0.002;
const STEP_SHARE: f64 = 1.2;
const STEP_WINDOW_SECONDS: f64 = 2.5;
const YOUNG_SECONDS: f64 = 10.0;
const YOUNG_LINE_SECONDS: f64 = 30.0;
/// A new line is only good after this time.
const STEADY_SECONDS: f64 = 4.0;
/// The line follows what is known within about this time, and by at most this many seconds in a second.
const GENTLY_SECONDS: f64 = 20.0;
const HURRY: f64 = 1e-4;

fn middle(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    values.get(values.len() / 2).copied().unwrap_or(0.0)
}

impl Pace {
    /// Begin with what is known, before any sound is worked out.
    pub fn begin(&mut self) {
        self.line = self.fit;
    }

    pub fn add(&mut self, block: &Block) {
        self.said.push_back((block.sample, block.heard_at, block.step / RATE));
        if block.heard_at - self.drawn >= DRAW_SECONDS || self.fit.is_none() {
            self.drawn = block.heard_at;
            self.find_step();
            self.draw();
        }
    }

    /// Whether the line can be relied on.
    pub fn steady(&self) -> bool {
        self.line.is_some() && self.drawn - self.since >= STEADY_SECONDS
    }

    /// Forget what was before the latest skip or stall.
    fn find_step(&mut self) {
        let Some((mut start, mut pace)) = self.fit else {
            self.since = self.said.front().map_or(0.0, |b| b.1);
            return;
        };
        let first = self.said.iter().rposition(|b| b.1 < self.drawn - STEP_WINDOW_SECONDS).map_or(0, |i| i + 1);
        if self.drawn - self.since < YOUNG_LINE_SECONDS && first > 0 && self.said[first - 1].1 - self.since > 1.0 {
            // A young line would bend to the new step before it is noticed. So compare with what was before.
            pace = self.known.unwrap_or(pace);
            let before: Vec<f64> = self.said.range(..first).map(|b| b.1 - pace * b.0).collect();
            let usual = middle(before.clone());
            let sure = || before.iter().filter(|b| (*b - usual).abs() < WILD_SECONDS);
            start = sure().sum::<f64>() / sure().count().max(1) as f64;
        }
        let off: Vec<f64> = self.said.range(first..).map(|(sample, time, _)| time - start - pace * sample).collect();
        let usual = middle(off.clone());
        let off: Vec<f64> = off.iter().map(|o| o.clamp(usual - WILD_SECONDS, usual + WILD_SECONDS)).collect();
        let (n, sum) = (off.len() as f64, off.iter().sum::<f64>());
        let young = (1.0 + YOUNG_SECONDS / (self.drawn - self.since).max(0.1)).sqrt();
        if n < 8.0 || (sum / n).abs() < f64::max(STEP_SECONDS, STEP_SHARE * self.spread) * young {
            return;
        }
        // Where the blocks before and after differ most.
        let (mut before, mut best) = (0.0, (0.0, 0));
        for (i, o) in off.iter().enumerate().take(off.len() - 1) {
            before += o;
            let left = i as f64 + 1.0;
            let apart = (sum - before) / (n - left) - before / left;
            let clear = apart * apart * left * (n - left);
            if clear > best.0 {
                best = (clear, i + 1);
            }
        }
        // By the line alone, a stretch this long gives a good pace.
        if self.drawn - self.since > PACE_SECONDS / 2.0 {
            self.known = Some(pace);
        }
        log::debug!(
            "a device skipped or stalled: off by {:+.1} ms on average, usually by {:.1} ms either way",
            sum / n * 1000.0,
            self.spread * 1000.0
        );
        self.said.drain(..first + best.1);
        self.since = self.said.front().map_or(self.drawn, |b| b.1);
        (self.fit, self.line) = (None, None);
    }

    /// Least squares.
    fn draw(&mut self) {
        while self.said.front().is_some_and(|b| self.drawn - b.1 > PACE_SECONDS) {
            self.said.pop_front();
        }
        let count = self.said.len().max(1) as f64;
        let reckoned = self.said.iter().map(|b| b.2).sum::<f64>() / count;
        let known = self.known.unwrap_or(reckoned);
        let usual = middle(self.said.iter().map(|(sample, time, _)| time - known * sample).collect());
        let sure = || self.said.iter().filter(|b| (b.1 - known * b.0 - usual).abs() < WILD_SECONDS);
        let n = sure().count() as f64;
        if n < 2.0 {
            return;
        }
        let (sample, time) = (sure().map(|b| b.0).sum::<f64>() / n, sure().map(|b| b.1).sum::<f64>() / n);
        let (mut both, mut square) = (0.0, 0.0);
        for (s, t, _) in sure() {
            both += (s - sample) * (t - time);
            square += (s - sample).powi(2);
        }
        // A short stretch says little about the pace, and no clock is off by much.
        let certain = square * known * known;
        let trust = certain / (certain + 1e4);
        let pace = known + trust * (both / square.max(1.0) - known);
        let start = time - pace * sample;
        self.fit = Some((start, pace));
        self.line = match self.line.filter(|_| self.drawn - self.since >= STEADY_SECONDS) {
            Some((old_start, old_pace)) => {
                let latest = self.said.back().map_or(0.0, |b| b.0);
                let old = old_start + old_pace * latest;
                let most = DRAW_SECONDS * HURRY;
                let by = ((start + pace * latest - old) * DRAW_SECONDS / GENTLY_SECONDS).clamp(-most, most);
                Some((old + by - pace * latest, pace))
            }
            None => self.fit,
        };
        self.spread = sure().map(|(sample, time, _)| (time - start - pace * sample).abs()).sum::<f64>() / n;
    }
}

/// When the chirp of each turn was really played, by the trails of the speakers in the plan's order. If one of
/// them no longer goes back that far, or its device skipped or stalled meanwhile, then when each should have
/// been played.
pub fn chirps_played(plan: &Plan, trails: &[&Trail], line: Line, headroom: f64) -> Vec<f64> {
    by_trails(plan, trails).unwrap_or_else(|| plan.intended(line, headroom))
}

fn by_trails(plan: &Plan, trails: &[&Trail]) -> Option<Vec<f64>> {
    let played: Vec<(Vec<Block>, Pace)> = trails
        .iter()
        .map(|trail| {
            let blocks: Vec<Block> = (trail.oldest()..trail.len()).filter_map(|n| trail.block(n)).collect();
            let mut pace = Pace::default();
            blocks.iter().for_each(|b| pace.add(b));
            (blocks, pace)
        })
        .collect();
    let turns = 0..plan.turns();
    let times = turns.map(|turn| {
        let (blocks, pace) = &played[turn % trails.len()];
        let frame = plan.frame(turn) as f64;
        // The latest one, in case the speaker had to jump back.
        let pair = blocks.windows(2).rev().find(|w| {
            let samples = (frame - w[0].frame) / w[0].step;
            samples >= 0.0 && samples < w[1].sample - w[0].sample
        })?;
        let sample = pair[0].sample + (frame - pair[0].frame) / pair[0].step;
        let (start, seconds) = pace.fit.filter(|_| pace.steady())?;
        let time = start + seconds * sample;
        (time > pace.since).then_some(time)
    });
    times.collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A device whose latency is misreported by up to 5 ms, differently every 0.1 s.
    struct Device {
        pace: Pace,
        noise: u32,
        wrong_by: f64,
        n: usize,
    }

    impl Device {
        fn new() -> Self {
            Self { pace: Pace::default(), noise: 1, wrong_by: 0.0, n: 0 }
        }

        fn time(&self) -> f64 {
            100.0 + self.n as f64 * 0.02 * 1.00005
        }

        /// Returns how far the line is off, in ms.
        fn play(&mut self, seconds: f64, stalled: f64) -> f64 {
            for _ in 0..(seconds / 0.02) as usize {
                if self.n % 5 == 0 {
                    self.noise = self.noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    self.wrong_by = 0.010 * (f64::from(self.noise >> 8) / f64::from(1 << 24) - 0.5);
                }
                let wild = if self.n % 100 == 50 { 0.2 } else { 0.0 };
                let heard_at = self.time() + stalled + self.wrong_by + wild;
                self.pace.add(&Block { heard_at, sample: self.n as f64 * 960.0, step: 1.0, ..Block::default() });
                self.n += 1;
            }
            let (start, pace) = self.pace.line.expect("enough blocks");
            (start + pace * self.n as f64 * 960.0 - self.time() - stalled) * 1000.0
        }
    }

    #[test]
    fn wrong_words_do_not_bend_the_line() {
        let mut device = Device::new();
        let off = device.play(40.0, 0.0);
        assert!(off.abs() < 1.0, "off by {off} ms");
        let began = device.pace.since;
        let worst = (0..360).map(|_| device.play(10.0, 0.0).abs()).fold(0.0, f64::max);
        println!("off by up to {worst:.2} ms in an hour");
        assert!(worst < 1.0);
        assert!(device.pace.since - began < 1.0, "no stall is imagined");
    }

    #[test]
    fn a_second_stall_soon_after_is_noticed_too() {
        for (after, second) in [(5.0, 0.008), (6.0, 0.010), (15.0, 0.005), (4.5, -0.007), (8.0, 0.02)] {
            let mut device = Device::new();
            device.play(60.0, 0.0);
            device.play(after, 0.02);
            let at = device.time();
            let mut worst = 0.0f64;
            for n in 0..60 {
                let off = device.play(0.5, 0.02 + second);
                if n >= 8 && device.pace.steady() {
                    worst = worst.max(off.abs());
                }
            }
            println!(
                "{:.0} ms after {after} s: since {:+.2} s, off by up to {worst:.1} ms",
                second * 1e3,
                device.pace.since - at
            );
            assert!(worst < 2.0, "off by {worst} ms and sure of it");
        }
    }

    #[test]
    fn a_stall_is_noticed_and_made_good() {
        for stalled in [0.004, 0.008, 0.015, -0.02, 0.05, 0.5] {
            let mut device = Device::new();
            device.play(40.0, 0.0);
            let at = device.time();
            let mut seconds = 0.0;
            while device.pace.since < at - 0.5 {
                device.play(0.1, stalled);
                seconds += 0.1;
                assert!(seconds < 3.5, "{stalled} s was not noticed");
            }
            println!("{:.0} ms noticed after {seconds:.1} s, since {:+.2} s", stalled * 1e3, device.pace.since - at);
            assert!(!device.pace.steady());
            let off = device.play(5.0, stalled);
            assert!(device.pace.steady() && off.abs() < 1.6, "off by {off} ms");
        }
    }
}
