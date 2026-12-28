// What a Bluetooth speaker does with the sound it gets: turns SBC back into samples. Used by the unit
// tests of the encoder and by the tests with a pretend speaker.

use std::f32::consts::PI;

use super::{BANDS, FRAME, Format, share_out, window};

pub struct Decoder {
    history: [[f32; 20 * BANDS]; 2],
}

impl Decoder {
    pub fn new() -> Self {
        Self { history: [[0.0; 20 * BANDS]; 2] }
    }

    /// Decode the frame at the start of `bytes` and return its length.
    pub fn decode(&mut self, bytes: &[u8], out: &mut Vec<[f32; 2]>) -> usize {
        assert_eq!(bytes[0], 0x9C, "the start of a frame");
        assert_eq!(bytes[1] & 0x3F, 0b11_10_01, "16 blocks, stereo, loudness, 8 bands");
        let format = Format { rate: [16_000, 32_000, 44_100, 48_000][usize::from(bytes[1] >> 6)], bitpool: bytes[2] };
        let mut at = 32;
        let mut take = |bits: u8| {
            (0..bits).fold(0u32, |value, _| {
                let bit = bytes[at / 8] >> (7 - at % 8) & 1;
                at += 1;
                value << 1 | u32::from(bit)
            })
        };
        let factors: [[u8; BANDS]; 2] = std::array::from_fn(|_| std::array::from_fn(|_| take(4) as u8));
        let bits = share_out(&factors, format);
        for _ in 0..FRAME / BANDS {
            let mut block = [[0.0f32; 2]; BANDS];
            for channel in 0..2 {
                let bands: [f32; BANDS] = std::array::from_fn(|band| {
                    let bits = bits[channel][band];
                    if bits == 0 {
                        return 0.0;
                    }
                    let steps = ((1u32 << bits) - 1) as f32;
                    ((take(bits) as f32 * 2.0 + 1.0) / steps - 1.0) * (2u32 << factors[channel][band]) as f32
                });
                for (sample, frame) in self.join(channel, &bands).into_iter().zip(&mut block) {
                    frame[channel] = sample / 32_767.0;
                }
            }
            out.extend(block);
        }
        format.frame_bytes()
    }

    fn join(&mut self, channel: usize, bands: &[f32; BANDS]) -> [f32; BANDS] {
        let history = &mut self.history[channel];
        history.copy_within(..18 * BANDS, 2 * BANDS);
        for (k, slot) in history[..2 * BANDS].iter_mut().enumerate() {
            let cosine = |band: usize| ((band as f32 + 0.5) * (k as f32 + 4.0) * PI / BANDS as f32).cos();
            *slot = bands.iter().enumerate().map(|(band, s)| cosine(band) * s).sum();
        }
        std::array::from_fn(|j| {
            let pairs = (0..5).flat_map(|i| [(i * 16 + j, i * 32 + j), (i * 16 + 8 + j, i * 32 + 24 + j)]);
            pairs.map(|(tap, at)| window(tap) * -(BANDS as f32) * history[at]).sum()
        })
    }
}
