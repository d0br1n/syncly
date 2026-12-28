//! A simulated room for tests: speakers with imperfect clocks and hidden lag, and a microphone.

use std::sync::Arc;

use crate::calibrate::{Plan, Recording};
use crate::clock::Line;
use crate::renderer::{Control, Renderer, Shared};
use crate::ring::RATE;

pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    /// Uniform in 0..1.
    pub fn uniform(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }

    pub fn gauss(&mut self) -> f64 {
        (-2.0 * self.uniform().max(1e-12).ln()).sqrt() * (std::f64::consts::TAU * self.uniform()).cos()
    }
}

#[derive(Clone)]
pub struct Speaker {
    pub rate: f64,
    /// How wrong its sample clock is.
    pub ppm: f64,
    /// Lag nobody reports: Bluetooth buffering, codec, the speaker's own processing.
    pub hidden: f64,
    /// Latency the operating system does report.
    pub reported: f64,
    /// Callbacks are late by up to this long, in seconds.
    pub jitter: f64,
    /// The reported latency is wrong by up to this much either way, differently every 0.1 s, as PipeWire's
    /// is for Bluetooth.
    pub misreported: f64,
    /// (extra delay in seconds, gain relative to the direct sound)
    pub echoes: Vec<(f64, f64)>,
    pub level: f64,
    /// It has gone: nothing is asked for any more.
    pub gone: bool,
    /// How much later it is at time 0, and within how many seconds a good part of that goes away, as with Bluetooth
    /// speakers that have just been connected. In seconds.
    pub settles: (f64, f64),
}

impl Default for Speaker {
    fn default() -> Self {
        Self {
            rate: 48_000.0,
            ppm: 0.0,
            hidden: 0.0,
            reported: 0.02,
            jitter: 0.003,
            misreported: 0.0,
            echoes: vec![],
            level: 1.0,
            gone: false,
            settles: (0.0, 1.0),
        }
    }
}

pub struct Room {
    pub shared: Arc<Shared>,
    pub speakers: Vec<(Speaker, Arc<Control>, Renderer)>,
    rng: Rng,
    /// By how much each speaker's latency is misreported right now.
    wrong_by: Vec<f64>,
    /// What each speaker played, without bass, because small speakers have none.
    played: Vec<Vec<f32>>,
    bass: Vec<f64>,
    blocks: Vec<u64>,
    began: f64,
    /// Remember everything that was played instead of only the last `run`.
    pub remember: bool,
}

const BLOCK: usize = 480;

impl Room {
    pub fn new(speakers: Vec<Speaker>, seed: u64) -> Self {
        let shared = Arc::new(Shared::new());
        shared.clock.follow(Line { time: 0.0, frame: 0.0, rate: RATE });
        let count = speakers.len();
        let speakers = speakers
            .into_iter()
            .enumerate()
            .map(|(i, s)| {
                let control = Arc::new(Control::default());
                control.set(0.0, 1.0, Default::default());
                let renderer = Renderer::new(shared.clone(), control.clone(), i, s.rate);
                (s, control, renderer)
            })
            .collect();
        Self {
            shared,
            speakers,
            rng: Rng::new(seed),
            wrong_by: vec![0.0; count],
            played: vec![vec![]; count],
            bass: vec![0.0; count],
            blocks: vec![0; count],
            began: 0.0,
            remember: false,
        }
    }

    fn block_time(speaker: &Speaker, block: u64) -> f64 {
        block as f64 * BLOCK as f64 / (speaker.rate * (1.0 + speaker.ppm * 1e-6))
    }

    /// Let every speaker run until `until` seconds, forgetting what was played before.
    /// `check` sees each speaker's index, the true time, and its distance from the ideal in ms.
    pub fn run(&mut self, until: f64, mut check: impl FnMut(usize, f64, f64)) {
        self.began = f64::INFINITY;
        for (i, (speaker, _, renderer)) in self.speakers.iter_mut().enumerate() {
            if !self.remember {
                self.played[i].clear();
            }
            let mut out = [0.0f32; BLOCK * 2];
            loop {
                let time = Self::block_time(speaker, self.blocks[i]);
                if time >= until || speaker.gone {
                    break;
                }
                if self.blocks[i] % 10 == 0 {
                    self.wrong_by[i] = (self.rng.uniform() * 2.0 - 1.0) * speaker.misreported;
                }
                let late = self.rng.uniform() * speaker.jitter + self.wrong_by[i];
                renderer.render(&mut out, time + late + speaker.reported);
                let low = &mut self.bass[i];
                let share = 1.0 - (-std::f64::consts::TAU * 250.0 / speaker.rate).exp();
                self.played[i].extend(out.iter().step_by(2).map(|&s| {
                    *low += (f64::from(s) - *low) * share;
                    (f64::from(s) - *low) as f32
                }));
                self.blocks[i] += 1;
                let ideal = self.shared.clock.get().frame_at(time + speaker.reported + speaker.jitter / 2.0);
                let next = ideal + BLOCK as f64 * RATE / speaker.rate - renderer.offset_frames();
                check(i, time, (renderer.position() - next) / RATE * 1000.0);
            }
        }
    }

    /// What a microphone with its own clock hears between two moments of the last `run`.
    pub fn record(&mut self, from: f64, to: f64, mic_ppm: f64, noise: f64) -> Recording {
        let rate = 48_000.0 * (1.0 + mic_ppm * 1e-6);
        let mut samples = vec![0.0f64; ((to - from) * rate) as usize];
        for (i, (speaker, _, _)) in self.speakers.iter().enumerate() {
            let first_block = self.blocks[i] - (self.played[i].len() / BLOCK) as u64;
            let true_rate = speaker.rate * (1.0 + speaker.ppm * 1e-6);
            let start = Self::block_time(speaker, first_block) + speaker.reported + speaker.hidden;
            let thin = |k: usize| f64::from(self.played[i][k]);
            for (extra, gain) in std::iter::once((0.0, 1.0)).chain(speaker.echoes.iter().copied()) {
                for (n, out) in samples.iter_mut().enumerate() {
                    let time = from + n as f64 / rate;
                    let settling = speaker.settles.0 * (-time / speaker.settles.1).exp();
                    let pos = (time - start - extra - settling) * true_rate;
                    if pos >= 0.0 && (pos as usize) + 1 < self.played[i].len() {
                        let k = pos as usize;
                        *out += speaker.level * gain * (thin(k) + (thin(k + 1) - thin(k)) * (pos - k as f64));
                    }
                }
            }
        }
        let samples = samples.iter().map(|s| (s + noise * self.rng.gauss()) as f32).collect();
        // The app thinks the microphone runs at exactly 48 kHz and knows its start only roughly.
        Recording { samples, rate: 48_000.0, start: from + 0.03 }
    }

    pub fn chirps_intended(&self, plan: &Plan) -> Vec<f64> {
        let headroom = self.shared.headroom.load(std::sync::atomic::Ordering::Relaxed) as f64;
        plan.intended(self.shared.clock.get(), headroom)
    }

    /// When each chirp was played, as well as the app can tell.
    pub fn chirps_played(&self, plan: &Plan) -> Vec<f64> {
        let trails: Vec<_> = self.speakers.iter().map(|s| &s.1.trail).collect();
        let headroom = self.shared.headroom.load(std::sync::atomic::Ordering::Relaxed) as f64;
        crate::pace::chirps_played(plan, &trails, self.shared.clock.get(), headroom)
    }

    pub fn play_plan(&mut self, start: f64) -> Arc<Plan> {
        let order = (0..self.speakers.len()).collect();
        let plan = Arc::new(Plan::new((start * RATE) as i64, order));
        *self.shared.plan.lock().unwrap() = Some(plan.clone());
        plan
    }
}
