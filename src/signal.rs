//! Tools for comparing sounds: spectra of real signals, echoes, and reading between samples.

use std::f64::consts::PI;
use std::sync::Arc;

use rustfft::{Fft, FftPlanner};

pub type C = rustfft::num_complex::Complex<f64>;

/// Spectra of real signals of one length, a power of two.
pub struct Fourier {
    half: usize,
    forward: Arc<dyn Fft<f64>>,
    inverse: Arc<dyn Fft<f64>>,
    turns: Vec<C>,
}

impl Fourier {
    pub fn new(length: usize) -> Self {
        assert!(length.is_power_of_two() && length >= 4);
        let half = length / 2;
        let mut planner = FftPlanner::new();
        Self {
            half,
            forward: planner.plan_fft_forward(half),
            inverse: planner.plan_fft_inverse(half),
            turns: (0..half).map(|k| C::from_polar(1.0, -2.0 * PI * k as f64 / length as f64)).collect(),
        }
    }

    /// From no pitch to the highest one, `length / 2 + 1` values. Short signals are followed by silence.
    pub fn spectrum(&self, signal: &[f64]) -> Vec<C> {
        let h = self.half;
        assert!(signal.len() <= 2 * h);
        let get = |i: usize| signal.get(i).copied().unwrap_or(0.0);
        // A real signal of twice the length fits into a complex one.
        let mut z: Vec<C> = (0..h).map(|i| C::new(get(2 * i), get(2 * i + 1))).collect();
        self.forward.process(&mut z);
        let mut out = Vec::with_capacity(h + 1);
        out.push(C::new(z[0].re + z[0].im, 0.0));
        for k in 1..h {
            let (a, b) = (z[k], z[h - k].conj());
            let odd = (a - b).scale(0.5);
            out.push((a + b).scale(0.5) + C::new(odd.im, -odd.re) * self.turns[k]);
        }
        out.push(C::new(z[0].re - z[0].im, 0.0));
        out
    }

    /// The signal with this spectrum.
    pub fn signal(&self, spectrum: &[C]) -> Vec<f64> {
        let h = self.half;
        assert_eq!(spectrum.len(), h + 1);
        let mut z: Vec<C> = (0..h)
            .map(|k| {
                let (a, b) = (spectrum[k], spectrum[h - k].conj());
                let odd = (a - b).scale(0.5) * self.turns[k].conj();
                (a + b).scale(0.5) + C::new(-odd.im, odd.re)
            })
            .collect();
        self.inverse.process(&mut z);
        z.iter().flat_map(|c| [c.re / h as f64, c.im / h as f64]).collect()
    }
}

/// Adds a speaker's echoes to a running signal, block by block.
pub struct Echoes {
    block: usize,
    response: Vec<C>,
    tail: Vec<f64>,
}

impl Echoes {
    /// Block and response together must fit into the length of `fourier`.
    pub fn new(fourier: &Fourier, response: &[f64], block: usize) -> Self {
        let length = fourier.half * 2;
        assert!(response.len() + block <= length);
        Self { block, response: fourier.spectrum(response), tail: vec![0.0; length] }
    }

    pub fn run(&mut self, fourier: &Fourier, sound: &[f64]) -> Vec<f64> {
        assert_eq!(sound.len(), self.block);
        let mut spectrum = fourier.spectrum(sound);
        spectrum.iter_mut().zip(&self.response).for_each(|(a, b)| *a *= *b);
        self.tail.iter_mut().zip(fourier.signal(&spectrum)).for_each(|(t, y)| *t += y);
        let out = self.tail[..self.block].to_vec();
        self.tail.copy_within(self.block.., 0);
        let end = self.tail.len() - self.block;
        self.tail[end..].fill(0.0);
        out
    }
}

const TAPS: usize = 96;
const PHASES: usize = 512;

/// Reads a signal at any position between its samples, leaving out what is higher than `cut`.
pub struct Reader(Vec<f32>);

impl Reader {
    /// `cut` as a fraction of the sample rate, below 0.5.
    pub fn new(cut: f64) -> Self {
        let mut table = Vec::with_capacity((PHASES + 1) * TAPS);
        for phase in 0..=PHASES {
            for tap in 0..TAPS {
                let x = tap as f64 - (TAPS / 2 - 1) as f64 - phase as f64 / PHASES as f64;
                let sinc = if x.abs() < 1e-9 { 2.0 * cut } else { (2.0 * PI * cut * x).sin() / (PI * x) };
                let u = x / (TAPS / 2) as f64;
                table.push((sinc * if u.abs() < 1.0 { 0.54 + 0.46 * (PI * u).cos() } else { 0.0 }) as f32);
            }
        }
        Self(table)
    }

    /// How many samples on both sides of a position are needed to read there.
    pub const REACH: usize = TAPS / 2;

    pub fn at(&self, position: f64, get: impl Fn(i64) -> f32) -> f32 {
        let whole = position.floor();
        let phase = ((position - whole) * PHASES as f64).round() as usize;
        let first = whole as i64 - (TAPS / 2 - 1) as i64;
        self.0[phase * TAPS..][..TAPS].iter().enumerate().map(|(i, w)| get(first + i as i64) * w).sum()
    }
}

/// By how many samples `later` lags behind `earlier`, to a fraction of a sample.
pub fn delay_between(earlier: &[f64], later: &[f64]) -> f64 {
    let length = (2 * earlier.len().max(later.len())).next_power_of_two();
    let fourier = Fourier::new(length);
    let product: Vec<C> =
        fourier.spectrum(earlier).iter().zip(fourier.spectrum(later)).map(|(a, b)| a.conj() * b).collect();
    let match_at = fourier.signal(&product);
    let top = (0..length).max_by(|a, b| match_at[*a].total_cmp(&match_at[*b])).unwrap_or(0) as i64;
    let around = |i: i64| match_at[i.rem_euclid(length as i64) as usize] as f32;
    let reader = Reader::new(0.49);
    let fine = |step: i32| reader.at(top as f64 + f64::from(step) / 100.0, around);
    let step = (-100..=100).max_by(|a, b| fine(*a).total_cmp(&fine(*b))).unwrap_or(0);
    let delay = top as f64 + f64::from(step) / 100.0;
    if delay > length as f64 / 2.0 { delay - length as f64 } else { delay }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sim::Rng;

    fn noise(n: usize) -> Vec<f64> {
        let mut rng = Rng::new(7);
        (0..n).map(|_| rng.gauss()).collect()
    }

    #[test]
    fn spectra_are_right_and_can_be_turned_back() {
        let x = noise(64);
        let fourier = Fourier::new(64);
        let spectrum = fourier.spectrum(&x);
        for (k, value) in spectrum.iter().enumerate() {
            let turn = |t: usize| C::from_polar(1.0, -2.0 * PI * (k * t % 64) as f64 / 64.0);
            let slow: C = x.iter().enumerate().map(|(t, v)| turn(t).scale(*v)).sum();
            assert!((value - slow).norm() < 1e-9, "at {k}");
        }
        assert!(fourier.signal(&spectrum).iter().zip(&x).all(|(a, b)| (a - b).abs() < 1e-12));
    }

    #[test]
    fn echoes_run_on_from_block_to_block() {
        let (sound, response) = (noise(64), noise(30));
        let fourier = Fourier::new(64);
        let mut echoes = Echoes::new(&fourier, &response, 32);
        let out: Vec<f64> = sound.chunks(32).flat_map(|block| echoes.run(&fourier, block)).collect();
        for (n, value) in out.iter().enumerate() {
            let slow: f64 = (0..30).filter(|k| *k <= n).map(|k| response[k] * sound[n - k]).sum();
            assert!((value - slow).abs() < 1e-9, "at {n}");
        }
    }

    #[test]
    fn delays_are_found_between_samples() {
        let reader = Reader::new(0.2);
        let sound: Vec<f32> = noise(4000).iter().map(|v| *v as f32).collect();
        let shifted = |by: f64| -> Vec<f64> {
            let get = |i: i64| usize::try_from(i).ok().and_then(|i| sound.get(i)).copied().unwrap_or(0.0);
            (0..4000).map(|i| f64::from(reader.at(i as f64 - by, get))).collect()
        };
        for by in [-7.3, 0.0, 0.25, 12.5, 300.8] {
            let found = delay_between(&shifted(0.0), &shifted(by));
            assert!((found - by).abs() < 0.03, "{found} instead of {by}");
        }
    }
}
