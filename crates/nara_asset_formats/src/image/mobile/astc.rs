//! Two-dimensional ASTC LDR, using integer interpolation in the UNORM16 domain.
mod ise;

struct Grid {
    width: usize,
    height: usize,
    planes: usize,
    range: usize,
}

impl Grid {
    fn parse(mode: usize, side: usize) -> Option<Self> {
        let a = mode >> 7 & 3;
        let b = mode >> 5 & 3;
        let (width, height, range, dual) = if mode & 3 == 0 {
            // The only other layout fitting an 8x8 or smaller footprint is 6..9 by 6..9.
            if a != 2 || mode & 12 == 0 {
                return None;
            }
            (b + 6, (mode >> 9 & 3) + 6, (mode >> 2 & 3) * 2, 0)
        } else {
            let (w, h) = match mode >> 2 & 3 {
                0 => (a + 4, b + 2),
                1 => (a + 8, b + 2),
                2 => (b + 2, a + 8),
                _ if a < 2 => (b + 2, a + 6),
                _ => (a, b + 2),
            };
            (w, h, (mode & 3) * 2 + 6 * (mode >> 9 & 1), mode >> 10 & 1)
        };
        (width <= side && height <= side).then_some(Self {
            width,
            height,
            range: range - 2 + (mode >> 4 & 1),
            planes: 1 + dual,
        })
    }

    fn sample(&self, weights: &[u8; 64], side: usize, x: usize, y: usize, plane: usize) -> u32 {
        let scale = (1024 + side / 2) / (side - 1);
        let u = (scale * x * (self.width - 1) + 32) >> 6;
        let v = (scale * y * (self.height - 1) + 32) >> 6;
        let (fx, fy) = (u & 15, v & 15);
        let xy = (fx * fy + 8) >> 4;
        let base = (v >> 4) * self.width + (u >> 4);
        let at = |offset| {
            weights
                .get((base + offset) * self.planes + plane)
                .copied()
                .unwrap_or(0) as usize
        };
        ((at(0) * (16 + xy - fx - fy)
            + at(1) * (fx - xy)
            + at(self.width) * (fy - xy)
            + at(self.width + 1) * xy
            + 8)
            >> 4) as u32
    }
}

// Hash52 and partition scores, specialized to z = 0. Ties prefer the first partition.
fn partition_lines(seed: u32, count: usize, side: usize) -> [[u32; 3]; 4] {
    let seed = seed + (count as u32 - 1) * 1024;
    let mut hash = seed;
    hash ^= hash >> 15;
    hash = hash.wrapping_mul(0xeede0891);
    hash ^= hash >> 5;
    hash = hash.wrapping_add(hash << 16);
    hash ^= hash >> 7;
    hash ^= hash >> 3;
    hash ^= hash << 6;
    hash ^= hash >> 17;
    let mut shifts = [5 + u32::from(count == 3), 5 - (seed >> 1 & 1)];
    if seed & 1 != 0 {
        shifts.swap(0, 1);
    }
    let slope =
        |i: usize| (((hash >> (4 * i)) & 15).pow(2) >> shifts[i % 2]) << usize::from(side == 4);
    std::array::from_fn(|i| [slope(2 * i), slope(2 * i + 1), hash >> (14 - i * 4)])
}

type Endpoints = [[u32; 4]; 2];
fn endpoints(mode: usize, values: &[u8], srgb: bool) -> Option<Endpoints> {
    let mut v = [0i32; 8];
    for (dst, &src) in v.iter_mut().zip(values) {
        *dst = i32::from(src);
    }
    if matches!(mode, 5 | 9 | 13) {
        for [a, b] in v.as_chunks_mut::<2>().0 {
            *a = (*a >> 1) | (*b & 128);
            *b = *a + (((*b >> 1 & 63) ^ 32) - 32);
        }
    }
    let mut colors = [[255; 4]; 2];
    match mode {
        0 | 1 | 4 | 5 => {
            if mode == 1 {
                v[0] = v[0] >> 2 | v[1] & 192;
                v[1] = v[0] + (v[1] & 63);
            }
            for i in 0..2 {
                colors[i][..3].fill(v[i]);
                if mode >= 4 {
                    colors[i][3] = v[i + 2];
                }
            }
        }
        6 | 10 => {
            for (i, &c) in v[..3].iter().enumerate() {
                colors[0][i] = (c * v[3]) >> 8;
                colors[1][i] = c;
            }
            if mode == 10 {
                colors[0][3] = v[4];
                colors[1][3] = v[5];
            }
        }
        8 | 9 | 12 | 13 => {
            for i in 0..values.len() / 2 {
                colors[0][i] = v[2 * i];
                colors[1][i] = v[2 * i + 1];
            }
            if colors[0][..3].iter().sum::<i32>() > colors[1][..3].iter().sum::<i32>() {
                colors.swap(0, 1);
                for c in &mut colors {
                    c[0] = (c[0] + c[2]) >> 1;
                    c[1] = (c[1] + c[2]) >> 1;
                }
            }
        }
        _ => return None, // HDR endpoint mode
    }
    Some(colors.map(|color| {
        std::array::from_fn(|channel| {
            let c = color[channel].clamp(0, 255) as u32;
            // Khronos ASTC §C.2.19: sRGB expansion ((c << 8) | 0x80) applies to RGB only;
            // alpha always expands as linear UNORM16 (c * 257).
            if srgb && channel < 3 {
                c * 256 + 128
            } else {
                c * 257
            }
        })
    }))
}

fn void_extent(bits: u128, output: &mut [u8], alpha16: Option<&mut [u16]>) -> Option<()> {
    if bits & 0xfff != 0xdfc {
        return None;
    }
    let bounds = [12, 25, 38, 51].map(|pos| (bits >> pos) & 0x1fffu128);
    if bounds != [8191; 4] && (bounds[0] >= bounds[1] || bounds[2] >= bounds[3]) {
        return None;
    }
    let bytes = bits.to_le_bytes();
    for pixel in output.as_chunks_mut::<4>().0.iter_mut() {
        pixel.copy_from_slice(&[bytes[9], bytes[11], bytes[13], bytes[15]]);
    }
    if let Some(alpha16) = alpha16 {
        alpha16.fill(u16::from_le_bytes([bytes[14], bytes[15]]));
    }
    Some(())
}

pub(super) fn decode(bits: u128, side: usize, srgb: bool, out: &mut [u8; 256]) -> Option<()> {
    decode_with_alpha16(bits, side, srgb, out, None)
}

#[cfg(all(feature = "authoring", feature = "image-import", feature = "mip-bake"))]
pub(super) fn decode_alpha_unorm16(
    bits: u128,
    side: usize,
    srgb: bool,
    out_alpha: &mut [u16; 64],
) -> Option<()> {
    let mut scratch = [0u8; 256];
    decode_with_alpha16(bits, side, srgb, &mut scratch, Some(out_alpha))
}

fn decode_with_alpha16(
    bits: u128,
    side: usize,
    srgb: bool,
    out: &mut [u8; 256],
    out_alpha: Option<&mut [u16; 64]>,
) -> Option<()> {
    let output = &mut out[..side * side * 4];
    let mut alpha_slice = out_alpha.map(|buf| &mut buf[..side * side]);
    if bits & 511 == 508 {
        return void_extent(bits, output, alpha_slice);
    }
    let header = bits as usize;
    let grid = Grid::parse(header & 2047, side)?;
    let count = (header >> 11 & 3) + 1;
    let n = grid.width * grid.height * grid.planes;
    let weight_bits = ise::cost(grid.range, n);
    if n > 64 || !(24..=96).contains(&weight_bits) || (grid.planes == 2 && count == 4) {
        return None;
    }
    let mut end = 128 - weight_bits;
    let mut modes = [0; 4];
    let start = if count == 1 {
        modes[0] = header >> 13 & 15;
        17
    } else {
        let class = header >> 23 & 3;
        if class == 0 {
            modes.fill(header >> 25 & 15);
        } else {
            end -= 3 * count - 4;
            let field = (header >> 25 & 15) | (((bits >> end) as usize) << 4);
            for (i, mode) in modes.iter_mut().take(count).enumerate() {
                *mode = 4 * (class - 1 + (field >> i & 1)) + (field >> (count + 2 * i) & 3);
            }
        }
        29
    };
    let plane_channel = if grid.planes == 2 {
        end -= 2;
        (bits >> end & 3) as usize
    } else {
        4
    };
    let sizes = modes.map(|mode| 2 + 2 * (mode >> 2));
    let total = sizes[..count].iter().sum::<usize>();
    if total > 18 {
        return None;
    }
    let range = (4..=20)
        .rev()
        .find(|&r| start + ise::cost(r, total) <= end)?;
    let mut values = [0; 18];
    ise::unpack(bits >> start, range, false, &mut values[..total]);
    let mut colors = [[[0; 4]; 2]; 4];
    let mut offset = 0;
    for i in 0..count {
        colors[i] = endpoints(modes[i], &values[offset..offset + sizes[i]], srgb)?;
        offset += sizes[i];
    }
    let mut weights = [0; 64];
    ise::unpack(bits.reverse_bits(), grid.range, true, &mut weights[..n]);
    let lines = partition_lines((header >> 13 & 1023) as u32, count, side);
    for (i, pixel) in output.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let (x, y) = (i % side, i / side);
        let partition = (0..count).rev().max_by_key(|&p| {
            let [a, b, c] = lines[p];
            (a * x as u32 + b * y as u32 + c) & 63
        })?;
        let [lo, hi] = colors[partition];
        let first = grid.sample(&weights, side, x, y, 0);
        for (c, value) in pixel.iter_mut().enumerate() {
            let w = if c == plane_channel {
                grid.sample(&weights, side, x, y, 1)
            } else {
                first
            };
            let c16 = (lo[c] * (64 - w) + hi[c] * w + 32) >> 6;
            *value = (c16 >> 8) as u8;
            if c == 3
                && let Some(alpha) = alpha_slice.as_deref_mut()
            {
                alpha[i] = c16 as u16;
            }
        }
    }
    Some(())
}
