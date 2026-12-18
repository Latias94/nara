//! ETC2 split blocks and EAC alpha. All fitting uses squared byte error.
use super::etc2::{ALPHA, MODIFIERS};

type Rgb = [i32; 3];

// The selector planes for both RGB and alpha are column-major.
fn bit_index(i: usize) -> usize {
    (i % 4) * 4 + i / 4
}

fn quantize(color: Rgb, offset: i32, five: bool) -> Rgb {
    let max = if five { 31 } else { 15 };
    color.map(|v| ((v - offset).clamp(0, 255) * max + 127) / 255)
}

fn expand(base: Rgb, five: bool) -> Rgb {
    if five {
        base.map(|v| (v << 3) | (v >> 2))
    } else {
        base.map(|v| v * 17)
    }
}

fn error(color: Rgb, candidate: Rgb) -> i32 {
    let [r, g, b] = std::array::from_fn(|i| color[i] - candidate[i]);
    r * r + g * g + b * b
}

fn pack(bases: [Rgb; 2], five: bool, flip: bool, fields: u64) -> [u8; 8] {
    let [a, b] = bases;
    let mut block = fields.to_be_bytes();
    for (i, byte) in block[..3].iter_mut().enumerate() {
        *byte = if five {
            (a[i] << 3 | ((b[i] - a[i]) & 7)) as u8
        } else {
            (a[i] << 4 | b[i]) as u8
        };
    }
    block[3] |= (u8::from(five) << 1) | u8::from(flip);
    block
}

fn solid(color: Rgb) -> [u8; 8] {
    // T mode selector zero exposes an unmodified RGB444 color, including saturated primaries.
    if color.iter().all(|&v| (v as u8).is_multiple_of(17)) {
        let [r, g, b] = color.map(|v| (v / 17) as u8);
        let red = ((r & 12) << 1) | (r & 3);
        // Force the differential red component to overflow in the appropriate direction.
        let red = if (red >> 3) + (red & 3) < 4 {
            red | 4
        } else {
            red | 0xe0
        };
        return [red, g << 4 | b, 0, 2, 0, 0, 0, 0];
    }
    let mut best = (i32::MAX, [0; 8]);
    for five in [false, true] {
        for (table, &[small, large]) in MODIFIERS.iter().enumerate() {
            for (index, delta) in [small, large, -small, -large].into_iter().enumerate() {
                let base = quantize(color, delta, five);
                let candidate = expand(base, five).map(|v| (v + delta).clamp(0, 255));
                let cost = error(color, candidate);
                if cost < best.0 {
                    let selectors = [0, 0xffff, 0xffff_0000, 0xffff_ffff][index];
                    let fields = (table as u64 * 9) << 34 | selectors;
                    best = (cost, pack([base; 2], five, false, fields));
                }
            }
        }
    }
    best.1
}

struct Half {
    pixels: [(Rgb, usize); 8],
    mean: Rgb,
}

impl Half {
    fn new(colors: &[Rgb; 16], flip: bool, half: usize) -> Self {
        let pixels: [(Rgb, usize); 8] = std::array::from_fn(|i| {
            let position = i + 8 * half;
            let row_major = if flip { position } else { bit_index(position) };
            (colors[row_major], bit_index(row_major))
        });
        let mean = std::array::from_fn(|c| (pixels.iter().map(|(p, _)| p[c]).sum::<i32>() + 4) / 8);
        Self { pixels, mean }
    }

    // For a fixed base, exhaust all eight tables and all four selectors per texel.
    fn fit(&self, base: Rgb, five: bool) -> Fit {
        let expanded = expand(base, five);
        let mut best = Fit {
            cost: i32::MAX,
            base,
            table: 0,
            selectors: 0,
        };
        for (table, &[small, large]) in MODIFIERS.iter().enumerate() {
            let palette =
                [small, large, -small, -large].map(|d| expanded.map(|v| (v + d).clamp(0, 255)));
            let mut cost = 0;
            let mut selectors = 0;
            for &(pixel, bit) in &self.pixels {
                let mut nearest = (i32::MAX, 0);
                for (index, &color) in palette.iter().enumerate() {
                    let e = error(pixel, color);
                    if e < nearest.0 {
                        nearest = (e, index as u64);
                    }
                }
                cost += nearest.0;
                if cost >= best.cost {
                    break;
                }
                let index = nearest.1;
                selectors |= ((index & 1) | ((index & 2) << 15)) << bit;
            }
            if cost < best.cost {
                best = Fit {
                    cost,
                    base,
                    table: table as u64,
                    selectors,
                };
            }
        }
        best
    }
}

#[derive(Clone, Copy)]
struct Fit {
    cost: i32,
    base: Rgb,
    table: u64,
    selectors: u64,
}

fn consider(best: &mut (i32, [u8; 8]), a: Fit, b: Fit, five: bool, flip: bool) {
    let cost = a.cost + b.cost;
    if cost < best.0 {
        let fields = a.table << 37 | b.table << 34 | a.selectors | b.selectors;
        *best = (cost, pack([a.base, b.base], five, flip, fields));
    }
}

pub(super) fn encode_etc2_rgb8_block(rgba_4x4: &[u8; 64]) -> [u8; 8] {
    let pixels = rgba_4x4.as_chunks::<4>().0;
    let colors: [Rgb; 16] = std::array::from_fn(|i| {
        let [r, g, b, _] = pixels[i];
        [r, g, b].map(i32::from)
    });
    if colors.iter().all(|&p| p == colors[0]) {
        return solid(colors[0]);
    }
    let mut best = (i32::MAX, [0; 8]);
    for flip in [false, true] {
        let halves = [0, 1].map(|i| Half::new(&colors, flip, i));
        // Search neighboring quantization cells along the shared modifier axis.
        let [a, b] = halves.each_ref().map(|half| {
            let mut fit = half.fit(quantize(half.mean, 0, false), false);
            for offset in [-8, 8] {
                let base = quantize(half.mean, offset, false);
                if base != fit.base {
                    let candidate = half.fit(base, false);
                    if candidate.cost < fit.cost {
                        fit = candidate;
                    }
                }
            }
            fit
        });
        consider(&mut best, a, b, false, flip);

        let [first, second] = halves
            .each_ref()
            .map(|half| [0, -4, 4].map(|offset| half.fit(quantize(half.mean, offset, true), true)));
        for a in first {
            for b in second {
                // Overflow switches the decoder to T, H or planar mode.
                if a.base
                    .into_iter()
                    .zip(b.base)
                    .all(|(x, y)| (-4..=3).contains(&(y - x)))
                {
                    consider(&mut best, a, b, true, flip);
                }
            }
        }
    }
    best.1
}

fn encode_alpha(rgba: &[u8; 64]) -> [u8; 8] {
    let pixels = rgba.as_chunks::<4>().0;
    let values: [i32; 16] = std::array::from_fn(|i| i32::from(pixels[i][3]));
    let low = *values.iter().min().expect("16 alpha values");
    let high = *values.iter().max().expect("16 alpha values");
    if low == high {
        return [low as u8, 0, 0, 0, 0, 0, 0, 0];
    }
    let mean = (values.iter().sum::<i32>() + 8) / 16;
    let mut best = (i32::MAX, 0u64);
    for (table, magnitudes) in ALPHA.iter().enumerate() {
        // EAC spans [-max-1, max]. Bracket the multiplier that covers the range,
        // fitting each table at the center of the range and at the sample mean.
        let span = 2 * magnitudes[3] + 1;
        let scale = ((high - low + span / 2) / span).clamp(1, 15);
        for multiplier in (scale - 1).max(1)..=(scale + 1).min(15) {
            let center = ((low + high + multiplier) / 2).min(255);
            for base in [center, mean] {
                let palette: [i32; 8] = std::array::from_fn(|i| {
                    let m = magnitudes[i % 4];
                    let delta = if i < 4 { -1 - m } else { m };
                    (base + multiplier * delta).clamp(0, 255)
                });
                let mut bits =
                    (base as u64) << 56 | (multiplier as u64) << 52 | (table as u64) << 48;
                let mut cost = 0;
                for (i, &value) in values.iter().enumerate() {
                    let mut nearest = (i32::MAX, 0);
                    for (index, &alpha) in palette.iter().enumerate() {
                        let e = (value - alpha).pow(2);
                        if e < nearest.0 {
                            nearest = (e, index as u64);
                        }
                    }
                    cost += nearest.0;
                    if cost >= best.0 {
                        break;
                    }
                    bits |= nearest.1 << (45 - 3 * bit_index(i));
                }
                if cost < best.0 {
                    best = (cost, bits);
                    if cost == 0 {
                        return bits.to_be_bytes();
                    }
                }
            }
        }
    }
    best.1.to_be_bytes()
}

pub(super) fn encode_etc2_rgba8_block(rgba_4x4: &[u8; 64]) -> [u8; 16] {
    let mut block = [0; 16];
    block[..8].copy_from_slice(&encode_alpha(rgba_4x4));
    block[8..].copy_from_slice(&encode_etc2_rgb8_block(rgba_4x4));
    block
}
