//! Windowed-sinc interpolation at an arbitrary, continuously variable position.

/// Taps on each side of the read position.
const HALF: usize = 24;
const TAPS: usize = HALF * 2;
const PHASES: usize = 256;

pub struct Sinc {
    /// `PHASES + 1` rows so the last phase can be interpolated without wrapping.
    table: Vec<[f32; TAPS]>,
}

impl Sinc {
    /// `step` is how many input frames one output frame advances. Above 1 the filter also removes
    /// what the lower output rate cannot represent.
    pub fn new(step: f64) -> Self {
        let cutoff = 0.95 / step.max(1.0);
        let table = (0..=PHASES)
            .map(|p| {
                let frac = p as f64 / PHASES as f64;
                let mut row = [0.0f64; TAPS];
                for (i, tap) in row.iter_mut().enumerate() {
                    let x = i as f64 - (HALF as f64 - 1.0) - frac;
                    *tap = sinc(x * cutoff) * window(x / HALF as f64);
                }
                let sum: f64 = row.iter().sum();
                row.map(|v| (v / sum) as f32)
            })
            .collect();
        Self { table }
    }

    /// The interpolated value at `pos`, reading whole frames through `get`.
    pub fn at(&self, pos: f64, get: impl Fn(i64) -> [f32; 2]) -> [f32; 2] {
        let whole = pos.floor();
        let phase = (pos - whole) * PHASES as f64;
        let row = phase as usize;
        let blend = (phase - row as f64) as f32;
        let (a, b) = (&self.table[row], &self.table[row + 1]);
        let first = whole as i64 - (HALF as i64 - 1);
        let mut out = [0.0f32; 2];
        for i in 0..TAPS {
            let tap = a[i] + (b[i] - a[i]) * blend;
            let frame = get(first + i as i64);
            out[0] += frame[0] * tap;
            out[1] += frame[1] * tap;
        }
        out
    }

    /// How many frames past `pos` the filter reads.
    pub const LOOKAHEAD: i64 = HALF as i64;
}

fn sinc(x: f64) -> f64 {
    if x.abs() < 1e-9 {
        1.0
    } else {
        let px = std::f64::consts::PI * x;
        px.sin() / px
    }
}

/// Blackman window over -1..1.
fn window(x: f64) -> f64 {
    if x.abs() >= 1.0 {
        return 0.0;
    }
    let p = std::f64::consts::PI * x;
    0.42 + 0.5 * p.cos() + 0.08 * (2.0 * p).cos()
}

/// Converts a live stream to the timeline rate, block by block.
pub struct StreamResampler {
    sinc: Sinc,
    step: f64,
    pos: f64,
    /// Input frames still needed; `pos` is relative to its first entry.
    history: Vec<[f32; 2]>,
}

impl StreamResampler {
    pub fn new(input_rate: f64, output_rate: f64) -> Self {
        let step = input_rate / output_rate;
        Self {
            sinc: Sinc::new(step),
            step,
            pos: HALF as f64,
            history: vec![[0.0; 2]; HALF],
        }
    }

    pub fn push(&mut self, frame: [f32; 2], mut emit: impl FnMut([f32; 2])) {
        self.history.push(frame);
        while self.pos + (HALF as f64) < self.history.len() as f64 {
            let history = &self.history;
            emit(self.sinc.at(self.pos, |i| history[i as usize]));
            self.pos += self.step;
        }
        let spent = (self.pos as usize).saturating_sub(HALF);
        if spent > 1024 {
            self.history.drain(..spent);
            self.pos -= spent as f64;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::TAU;

    fn worst_error(freq: f64, step: f64) -> f64 {
        let sinc = Sinc::new(step);
        let tone = |x: f64| (TAU * freq * x / 48_000.0).sin();
        (0..5000)
            .map(|i| {
                let pos = 1000.0 + i as f64 * step;
                let got = sinc.at(pos, |f| [tone(f as f64) as f32; 2])[0] as f64;
                (got - tone(pos)).abs()
            })
            .fold(0.0, f64::max)
    }

    #[test]
    fn tones_survive_interpolation() {
        for freq in [100.0, 1000.0, 10_000.0, 16_000.0] {
            let same = worst_error(freq, 1.0001);
            let down = worst_error(freq, 48_000.0 / 44_100.0);
            assert!(same < 0.002, "{freq} Hz at 48k: {same}");
            assert!(down < 0.002, "{freq} Hz to 44.1k: {down}");
        }
    }

    #[test]
    fn what_the_output_rate_cannot_carry_is_removed() {
        // 23 kHz would fold to 21.1 kHz at a 44.1 kHz output.
        let sinc = Sinc::new(48_000.0 / 44_100.0);
        let peak = (0..2000)
            .map(|i| {
                sinc.at(500.0 + i as f64 * 48_000.0 / 44_100.0, |f| {
                    [(TAU * 23_000.0 * f as f64 / 48_000.0).sin() as f32; 2]
                })[0]
                    .abs()
            })
            .fold(0.0, f32::max);
        assert!(peak < 0.15, "alias level {peak}");
    }

    #[test]
    fn stream_conversion_keeps_pitch_and_length() {
        let mut rs = StreamResampler::new(44_100.0, 48_000.0);
        let mut out = vec![];
        for i in 0..44_100 {
            let s = (TAU * 1000.0 * i as f64 / 44_100.0).sin() as f32;
            rs.push([s, s], |f| out.push(f[0] as f64));
        }
        assert!((out.len() as i64 - 48_000).abs() < 60, "{} frames", out.len());
        for (i, got) in out.iter().enumerate().skip(100) {
            let want = (TAU * 1000.0 * i as f64 / 48_000.0).sin();
            assert!((got - want).abs() < 0.003, "frame {i}: {got} vs {want}");
        }
    }
}
