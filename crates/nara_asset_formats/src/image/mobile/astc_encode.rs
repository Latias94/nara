//! Single-plane ASTC LDR. Fit a line through the most distant pair of texels,
//! then score weights against the same integer interpolation as the decoder.
type Color = [u8; 4];

fn error(a: Color, b: Color) -> u32 {
    // Give alpha enough weight to compete with the combined RGB span, both
    // when picking endpoints and when projecting onto the quantized palette.
    3 * u32::from(a[3].abs_diff(b[3])).pow(2)
        + a.into_iter()
            .zip(b)
            .map(|(x, y)| u32::from(x.abs_diff(y)).pow(2))
            .sum::<u32>()
}

fn void_extent(color: Color) -> [u8; 16] {
    let mut block = [0xff; 16];
    block[..2].copy_from_slice(&[0xfc, 0xfd]);
    for (pair, value) in block[8..].as_chunks_mut::<2>().0.iter_mut().zip(color) {
        pair.fill(value);
    }
    block
}

// Inverse of the ASTC five-trit code. The final group uses just the low five bits.
fn trit_code([a, b, c, d, e]: [u8; 5]) -> u8 {
    let low = match (b, c) {
        (2, 2) => 12 | a,
        (_, 2) => 3 | (a << 2) | (b << 4),
        _ => a | (b << 2) | (c << 4),
    };
    match (d, e) {
        (2, 2) => 28 | (low & 3) | ((low & 28) << 3),
        (_, 2) => low | 96 | (d << 7),
        _ => low | (d << 5) | (e << 7),
    }
}

// 48 levels per endpoint channel, each encoded as four low bits and one trit.
fn quantize(value: u8) -> (u8, u8) {
    let reflect = value > 127;
    let target = value.min(255 - value);
    let index = (u16::from(target) * 47 + 127) / 255;
    let (q, digit) = (index / 3, index % 3);
    let code = ((digit << 4) | (q << 1)) as u8 | u8::from(reflect);
    let low = ((65 * q + 22 * digit) >> 2) as u8;
    (code, if reflect { 255 - low } else { low })
}

fn pack_endpoints(codes: [[u8; 4]; 2]) -> u128 {
    let values: [u8; 8] = std::array::from_fn(|i| codes[i % 2][i / 2]);
    let mut packed = 0u128;
    let mut shift = 17;
    for group in values.chunks(5) {
        let mut digits = [0; 5];
        for (digit, value) in digits.iter_mut().zip(group) {
            *digit = value >> 4;
        }
        let mut trits = trit_code(digits);
        for (&value, width) in group.iter().zip([2, 2, 1, 2, 1]) {
            let fragment = trits & ((1 << width) - 1);
            packed |= u128::from((value & 15) | (fragment << 4)) << shift;
            shift += 4 + width;
            trits >>= width;
        }
    }
    packed
}

pub(super) fn encode_astc_4x4_block(rgba_4x4: &[u8; 64], srgb: bool) -> [u8; 16] {
    let pixels = rgba_4x4.as_chunks::<4>().0;
    if pixels.iter().all(|p| *p == pixels[0]) {
        return void_extent(pixels[0]);
    }
    let mut distance = 0;
    let mut endpoints = [pixels[0]; 2];
    for (i, &a) in pixels.iter().enumerate() {
        for &b in &pixels[..i] {
            let candidate = error(a, b);
            if candidate > distance {
                distance = candidate;
                endpoints = [a, b];
            }
        }
    }
    // CEM 12 applies blue contraction if the first quantized RGB sum is larger.
    let mut quantized = endpoints.map(|color| color.map(quantize));
    let sums = quantized.map(|color| color[..3].iter().map(|&(_, v)| u16::from(v)).sum::<u16>());
    if sums[0] > sums[1] {
        quantized.swap(0, 1);
    }
    let codes = quantized.map(|color| color.map(|(code, _)| code));
    let [lo, hi]: [[u32; 4]; 2] = quantized.map(|color| {
        std::array::from_fn(|channel| {
            let v = u32::from(color[channel].1);
            // Match Khronos ASTC §C.2.19: sRGB expansion applies to RGB channels only.
            if srgb && channel < 3 {
                v * 256 + 128
            } else {
                v * 257
            }
        })
    });
    // Mode 0x242 has 16 four-bit weights, leaving 47 bits for eight endpoints.
    let palette: [Color; 16] = std::array::from_fn(|index| {
        let bits = index as u32;
        let w = (bits << 2) | (bits >> 2);
        let w = w + u32::from(w > 32);
        std::array::from_fn(|c| ((lo[c] * (64 - w) + hi[c] * w + 32) >> 14) as u8)
    });
    let mut weights = 0u128;
    for (i, &pixel) in pixels.iter().enumerate() {
        let index = (0..16)
            .min_by_key(|&j| error(pixel, palette[j]))
            .expect("nonempty palette");
        weights |= (index as u128) << (4 * i);
    }
    let header = 0x242u128 | (12 << 13);
    (header | pack_endpoints(codes) | weights.reverse_bits()).to_le_bytes()
}
