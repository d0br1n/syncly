//! SBC, the sound format every Bluetooth speaker understands (A2DP specification, appendix B).
//!
//! Only what Syncly sends: stereo, 8 bands, 16 blocks, bits spread by loudness.

use std::f32::consts::PI;

pub const BANDS: usize = 8;
const BLOCKS: usize = 16;
const TAPS: usize = 10 * BANDS;
/// Stereo samples in one frame.
pub const FRAME: usize = BANDS * BLOCKS;

/// The first half of the filter, and its middle. The second half mirrors it.
const WINDOW: [f32; TAPS / 2 + 1] = [
    0.0,
    1.565_754e-4,
    3.432_564_3e-4,
    5.546_202e-4,
    8.239_195e-4,
    1.139_925_1e-3,
    1.476_401_7e-3,
    1.783_717_3e-3,
    2.011_825_4e-3,
    2.103_719_9e-3,
    1.994_545_5e-3,
    1.616_562_8e-3,
    9.021_545e-4,
    -1.788_053_6e-4,
    -1.649_731e-3,
    -3.497_174_5e-3,
    5.659_494_7e-3,
    8.029_412e-3,
    1.045_844_4e-2,
    1.274_723_4e-2,
    1.465_252_6e-2,
    1.590_456e-2,
    1.622_084_7e-2,
    1.531_841_1e-2,
    1.293_718_1e-2,
    8.857_575e-3,
    2.924_084_4e-3,
    -4.915_78e-3,
    -1.464_040_8e-2,
    -2.610_987_5e-2,
    -3.907_514e-2,
    -5.318_730_3e-2,
    6.799_894e-2,
    8.298_476e-2,
    9.757_539e-2,
    1.111_966_9e-1,
    1.232_645_5e-1,
    1.332_644_2e-1,
    1.407_535e-1,
    1.453_898_5e-1,
    1.469_550_7e-1,
];

/// One of the filter's 80 taps.
pub fn window(i: usize) -> f32 {
    match i {
        48 | 64 => -WINDOW[TAPS - i],
        0..=40 => WINDOW[i],
        _ => WINDOW[TAPS - i],
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Format {
    /// 44 100 or 48 000.
    pub rate: u32,
    /// Bits shared out among all bands of both channels, per block.
    pub bitpool: u8,
}

impl Format {
    pub fn frame_bytes(&self) -> usize {
        4 + BANDS + (BLOCKS * self.bitpool as usize).div_ceil(8)
    }

    fn header(&self) -> [u8; 2] {
        let rate = if self.rate == 48_000 { 3 } else { 2 };
        // 16 blocks, stereo, loudness, 8 bands.
        [rate << 6 | 3 << 4 | 2 << 2 | 1, self.bitpool]
    }
}

pub struct Encoder {
    format: Format,
    /// The latest samples of each channel, newest first.
    history: [[f32; TAPS]; 2],
    window: [f32; TAPS],
    cosines: [[f32; 2 * BANDS]; BANDS],
}

impl Encoder {
    pub fn new(format: Format) -> Self {
        let cosine = |band: usize, i: usize| ((band as f32 + 0.5) * (i as f32 - 4.0) * PI / BANDS as f32).cos();
        Self {
            format,
            history: [[0.0; TAPS]; 2],
            window: std::array::from_fn(window),
            cosines: std::array::from_fn(|band| std::array::from_fn(|i| cosine(band, i))),
        }
    }

    /// Append one frame made from `FRAME` stereo samples between -1 and 1.
    pub fn encode(&mut self, stereo: &[[f32; 2]], out: &mut Vec<u8>) {
        assert_eq!(stereo.len(), FRAME);
        let mut bands = [[[0.0f32; BANDS]; 2]; BLOCKS];
        for (block, input) in bands.iter_mut().zip(stereo.as_chunks::<BANDS>().0) {
            for (channel, bands) in block.iter_mut().enumerate() {
                *bands = self.split(channel, input);
            }
        }

        let mut factors = [[0u8; BANDS]; 2];
        for (channel, factors) in factors.iter_mut().enumerate() {
            for (band, factor) in factors.iter_mut().enumerate() {
                let peak = bands.iter().map(|b| b[channel][band].abs()).fold(0.0, f32::max);
                *factor = (0..15).find(|f| peak < (2u32 << f) as f32).unwrap_or(15);
            }
        }
        let bits = share_out(&factors, self.format);

        let header = self.format.header();
        let mut checked = Bits::default();
        header.iter().for_each(|b| checked.put(u32::from(*b), 8));
        factors.iter().flatten().for_each(|f| checked.put(u32::from(*f), 4));
        out.extend([0x9C, header[0], header[1], crc(&checked.bytes)]);
        out.extend(&checked.bytes[2..]);

        let mut samples = Bits::default();
        for block in &bands {
            for channel in 0..2 {
                for band in 0..BANDS {
                    let bits = bits[channel][band];
                    if bits > 0 {
                        let steps = ((1u32 << bits) - 1) as f32;
                        let full = (2u32 << factors[channel][band]) as f32;
                        let step = (block[channel][band] / full + 1.0) * steps / 2.0;
                        samples.put((step.max(0.0) as u32).min(steps as u32), u32::from(bits));
                    }
                }
            }
        }
        samples.bytes.resize((BLOCKS * self.format.bitpool as usize).div_ceil(8), 0);
        out.extend(samples.bytes);
    }

    /// The next eight samples of a channel as eight bands of pitch, on the scale of 16-bit samples.
    fn split(&mut self, channel: usize, input: &[[f32; 2]; BANDS]) -> [f32; BANDS] {
        let history = &mut self.history[channel];
        history.copy_within(..TAPS - BANDS, BANDS);
        for (slot, sample) in history[..BANDS].iter_mut().rev().zip(input) {
            *slot = sample[channel].clamp(-1.0, 1.0) * 32_767.0;
        }
        let folded: [f32; 2 * BANDS] =
            std::array::from_fn(|i| (i..TAPS).step_by(2 * BANDS).map(|k| history[k] * self.window[k]).sum());
        std::array::from_fn(|band| self.cosines[band].iter().zip(&folded).map(|(c, f)| c * f).sum())
    }
}

/// How many bits each band's samples get. The receiver works out the same from the scale factors, so
/// this has to follow the specification to the letter.
pub fn share_out(factors: &[[u8; BANDS]; 2], format: Format) -> [[u8; BANDS]; 2] {
    // The same for 44.1 and 48 kHz.
    const OFFSET: [i32; BANDS] = [-4, 0, 0, 0, 0, 0, 1, 2];
    let pool = i32::from(format.bitpool);
    let need = factors.map(|channel| {
        std::array::from_fn::<i32, BANDS, _>(|band| {
            let loudness = i32::from(channel[band]) - OFFSET[band];
            match channel[band] {
                0 => -5,
                _ if loudness > 0 => loudness / 2,
                _ => loudness,
            }
        })
    });

    let (mut count, mut in_slice) = (0, 0);
    let mut slice = need.iter().flatten().max().unwrap() + 1;
    loop {
        slice -= 1;
        count += in_slice;
        in_slice = need.iter().flatten().fold(0, |sum, n| match n - slice {
            1 => sum + 2,
            2..16 => sum + 1,
            _ => sum,
        });
        if count + in_slice >= pool {
            break;
        }
    }
    if count + in_slice == pool {
        count += in_slice;
        slice -= 1;
    }

    let mut bits = need.map(|channel| channel.map(|n| if n < slice + 2 { 0 } else { (n - slice).min(16) }));
    let places = || (0..BANDS).flat_map(|band| [(0, band), (1, band)]);
    for (channel, band) in places() {
        if count >= pool {
            break;
        }
        let bits = &mut bits[channel][band];
        if (2..16).contains(bits) {
            *bits += 1;
            count += 1;
        } else if need[channel][band] == slice + 1 && pool > count + 1 {
            *bits = 2;
            count += 2;
        }
    }
    for (channel, band) in places() {
        if count >= pool {
            break;
        }
        if bits[channel][band] < 16 {
            bits[channel][band] += 1;
            count += 1;
        }
    }
    bits.map(|channel| channel.map(|b| b as u8))
}

#[derive(Default)]
struct Bits {
    bytes: Vec<u8>,
    used: u32,
}

impl Bits {
    fn put(&mut self, value: u32, bits: u32) {
        for bit in (0..bits).rev() {
            if self.used % 8 == 0 {
                self.bytes.push(0);
            }
            *self.bytes.last_mut().unwrap() |= ((value >> bit & 1) as u8) << (7 - self.used % 8);
            self.used += 1;
        }
    }
}

fn crc(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0x0F, |crc, byte| {
        (0..8).fold(crc ^ byte, |crc, _| if crc & 0x80 != 0 { crc << 1 ^ 0x1D } else { crc << 1 })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    mod decoder {
        include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/common/sbc_decoder.rs"));
    }

    fn round_trip(format: Format, input: &[[f32; 2]]) -> Vec<[f32; 2]> {
        let mut encoder = Encoder::new(format);
        let mut decoder = decoder::Decoder::new();
        let mut output = vec![];
        for frame in input.as_chunks::<FRAME>().0 {
            let mut bytes = vec![];
            encoder.encode(frame, &mut bytes);
            assert_eq!(bytes.len(), format.frame_bytes());
            assert_eq!(decoder.decode(&bytes, &mut output), bytes.len());
        }
        output
    }

    /// How much louder the sound is than what the format did to it, in dB, for each channel.
    fn quality(input: &[[f32; 2]], output: &[[f32; 2]]) -> [f32; 2] {
        // The filters on both ends take this many samples to pass through.
        const DELAY: usize = 73;
        [0, 1].map(|c| {
            let pairs = || input.iter().zip(&output[DELAY..]).skip(500).map(|(a, b)| (a[c], b[c]));
            let signal: f32 = pairs().map(|(a, _)| a * a).sum();
            let error: f32 = pairs().map(|(a, b)| (a - b) * (a - b)).sum();
            10.0 * (signal / error).log10()
        })
    }

    #[test]
    fn sound_survives_the_trip() {
        for rate in [44_100, 48_000] {
            let input: Vec<[f32; 2]> = (0..FRAME * 80)
                .map(|n| {
                    let tone = |hz: f32, level: f32| level * (2.0 * PI * hz * n as f32 / rate as f32).sin();
                    // Different on both sides, so swapped channels would show.
                    [tone(330.0, 0.4) + tone(2_500.0, 0.1), tone(700.0, 0.3) + tone(9_000.0, 0.05)]
                })
                .collect();
            let quality = quality(&input, &round_trip(Format { rate, bitpool: 40 }, &input));
            println!("{rate} Hz: {quality:.1?} dB");
            assert!(quality.iter().all(|decibels| *decibels > 30.0), "{quality:?}");
        }
    }

    #[test]
    fn silence_and_overload_are_no_trouble() {
        let format = Format { rate: 48_000, bitpool: 40 };
        let silent = round_trip(format, &[[0.0; 2]; FRAME * 4]);
        assert!(silent.iter().flatten().all(|s| s.abs() < 1e-3));
        let loud: Vec<[f32; 2]> =
            (0..FRAME * 8).map(|n| if n / 40 % 2 == 0 { [3.0, -3.0] } else { [-3.0, 3.0] }).collect();
        assert!(round_trip(format, &loud).iter().flatten().all(|s| s.abs() < 1.6));
    }
}
