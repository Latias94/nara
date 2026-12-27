//! UNORM BC blocks for CPU sampling. The caller validates the exact block size.
#![forbid(unsafe_code)]
use super::ImageFormat;

pub(super) fn decode(format: ImageFormat, block: &[u8], tile: &mut [u8; 256]) {
    let pixels = &mut tile.as_chunks_mut::<4>().0[..16];
    if format == ImageFormat::Bc7 {
        decode_bc7(
            u128::from_le_bytes(block.try_into().expect("BC7 block")),
            pixels,
        );
    } else {
        // As on the GPU, absent color channels are zero and absent alpha is one.
        pixels.fill([0, 0, 0, 255]);
        for (channel, bytes) in block.as_chunks::<8>().0.iter().enumerate() {
            let [a, b, ..] = *bytes;
            let mut palette = [a, b, 0, 0, 0, 0, 0, 255];
            let steps = if a > b { 7 } else { 5 };
            for i in 1..steps {
                palette[i + 1] = (((steps - i) * a as usize + i * b as usize) / steps) as u8;
            }
            let mut indices = u64::from_le_bytes(*bytes) >> 16;
            for pixel in &mut *pixels {
                pixel[channel] = palette[(indices & 7) as usize];
                indices >>= 3;
            }
        }
    }
}

struct Bits(u128);
impl Bits {
    fn take(&mut self, count: u8) -> u8 {
        let n = self.0 & ((1 << count) - 1);
        self.0 >>= count;
        n as u8
    }
}

fn weights(bits: &mut Bits, width: u8, anchors: u16) -> [u16; 16] {
    let table: &[u16] = match width {
        2 => &[0, 21, 43, 64],
        3 => &[0, 9, 18, 27, 37, 46, 55, 64],
        4 => &[0, 4, 9, 13, 17, 21, 26, 30, 34, 38, 43, 47, 51, 55, 60, 64],
        _ => unreachable!(),
    };
    // Each subset omits the high bit of its anchor texel's index.
    std::array::from_fn(|i| table[bits.take(width - ((anchors >> i) & 1) as u8) as usize])
}

fn decode_bc7(block: u128, pixels: &mut [[u8; 4]]) {
    let mode = (block as u8).trailing_zeros() as usize;
    if mode == 8 {
        pixels.fill([0; 4]); // Reserved mode decodes to transparent black.
        return;
    }
    let mut bits = Bits(block >> (mode + 1));
    // Khronos Data Format Specification, BPTC mode parameters (before p-bits).
    let subsets = [3, 2, 3, 2, 1, 1, 1, 2][mode];
    let rgb = [4, 6, 5, 7, 5, 7, 7, 5][mode];
    let alpha = [0, 0, 0, 0, 6, 8, 7, 5][mode];
    let primary = [3, 3, 2, 2, 2, 2, 4, 2][mode];
    let (partition, anchors) = match subsets {
        2 => TWO[bits.take(6) as usize],
        3 => THREE[bits.take(if mode == 0 { 4 } else { 6 }) as usize],
        _ => (0, 1),
    };
    let rotation = if matches!(mode, 4 | 5) {
        bits.take(2)
    } else {
        0
    };
    let swap_indices = mode == 4 && bits.take(1) != 0;
    let widths = [rgb, rgb, rgb, alpha];
    let mut endpoints = [[0u8; 4]; 6];
    let endpoints = &mut endpoints[..2 * subsets];
    for (channel, width) in widths.into_iter().enumerate() {
        for endpoint in &mut *endpoints {
            endpoint[channel] = bits.take(width);
        }
    }
    for pair in endpoints.as_chunks_mut::<2>().0 {
        let shared = if mode == 1 { Some(bits.take(1)) } else { None };
        for endpoint in pair {
            let p = match mode {
                0 | 3 | 6 | 7 => Some(bits.take(1)),
                _ => shared,
            };
            for (value, mut width) in endpoint.iter_mut().zip(widths) {
                if width == 0 {
                    *value = 255;
                    continue;
                }
                if let Some(bit) = p {
                    *value = (*value << 1) | bit;
                    width += 1;
                }
                let aligned = u16::from(*value) << (8 - width);
                *value = (aligned | (aligned >> width)) as u8;
            }
        }
    }
    let mut color = weights(&mut bits, primary, anchors);
    let mut opacity = match mode {
        4 => weights(&mut bits, 3, 1),
        5 => weights(&mut bits, 2, 1),
        _ => color,
    };
    if swap_indices {
        std::mem::swap(&mut color, &mut opacity);
    }
    for (i, pixel) in pixels.iter_mut().enumerate() {
        let base = 2 * ((partition >> (2 * i)) & 3) as usize;
        for (c, value) in pixel.iter_mut().enumerate() {
            let w = if c == 3 { opacity[i] } else { color[i] };
            let a = u16::from(endpoints[base][c]);
            let b = u16::from(endpoints[base + 1][c]);
            *value = (((64 - w) * a + w * b + 32) >> 6) as u8;
        }
        if rotation != 0 {
            pixel.swap(3, rotation as usize - 1);
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/bc.rs"]
mod tests;

// BPTC partition and anchor tables. Each pair packs 16 row-major subset IDs
// (two bits each, texel 0 first in the LSB) and the corresponding anchor mask.
const TWO: [(u32, u16); 64] = [
    (0x50505050, 0x8001),
    (0x40404040, 0x8001),
    (0x54545454, 0x8001),
    (0x54505040, 0x8001),
    (0x50404000, 0x8001),
    (0x55545450, 0x8001),
    (0x55545040, 0x8001),
    (0x54504000, 0x8001),
    (0x50400000, 0x8001),
    (0x55555450, 0x8001),
    (0x55544000, 0x8001),
    (0x54400000, 0x8001),
    (0x55555440, 0x8001),
    (0x55550000, 0x8001),
    (0x55555500, 0x8001),
    (0x55000000, 0x8001),
    (0x55150100, 0x8001),
    (0x00004054, 0x0005),
    (0x15010000, 0x0101),
    (0x00405054, 0x0005),
    (0x00004050, 0x0005),
    (0x15050100, 0x0101),
    (0x05010000, 0x0101),
    (0x40505054, 0x8001),
    (0x00404050, 0x0005),
    (0x05010100, 0x0101),
    (0x14141414, 0x0005),
    (0x05141450, 0x0005),
    (0x01155440, 0x0101),
    (0x00555500, 0x0101),
    (0x15014054, 0x0005),
    (0x05414150, 0x0005),
    (0x44444444, 0x8001),
    (0x55005500, 0x8001),
    (0x11441144, 0x0041),
    (0x05055050, 0x0101),
    (0x05500550, 0x0005),
    (0x11114444, 0x0101),
    (0x41144114, 0x8001),
    (0x44111144, 0x8001),
    (0x15055054, 0x0005),
    (0x01055040, 0x0101),
    (0x05041050, 0x0005),
    (0x05455150, 0x0005),
    (0x14414114, 0x0005),
    (0x50050550, 0x8001),
    (0x41411414, 0x8001),
    (0x00141400, 0x0041),
    (0x00041504, 0x0041),
    (0x00105410, 0x0005),
    (0x10541000, 0x0041),
    (0x04150400, 0x0101),
    (0x50410514, 0x8001),
    (0x41051450, 0x8001),
    (0x05415014, 0x0005),
    (0x14054150, 0x0005),
    (0x41050514, 0x8001),
    (0x41505014, 0x8001),
    (0x40011554, 0x8001),
    (0x54150140, 0x8001),
    (0x50505500, 0x8001),
    (0x00555050, 0x0005),
    (0x15151010, 0x0005),
    (0x54540404, 0x8001),
];
const THREE: [(u32, u16); 64] = [
    (0xaa685050, 0x8009),
    (0x6a5a5040, 0x0109),
    (0x5a5a4200, 0x8101),
    (0x5450a0a8, 0x8009),
    (0xa5a50000, 0x8101),
    (0xa0a05050, 0x8009),
    (0x5555a0a0, 0x8009),
    (0x5a5a5050, 0x8101),
    (0xaa550000, 0x8101),
    (0xaa555500, 0x8101),
    (0xaaaa5500, 0x8041),
    (0x90909090, 0x8041),
    (0x94949494, 0x8041),
    (0xa4a4a4a4, 0x8021),
    (0xa9a59450, 0x8009),
    (0x2a0a4250, 0x0109),
    (0xa5945040, 0x8009),
    (0x0a425054, 0x0109),
    (0xa5a5a500, 0x8101),
    (0x55a0a0a0, 0x8009),
    (0xa8a85454, 0x8009),
    (0x6a6a4040, 0x0109),
    (0xa4a45000, 0x8041),
    (0x1a1a0500, 0x0501),
    (0x0050a4a4, 0x0029),
    (0xaaa59090, 0x8101),
    (0x14696914, 0x0141),
    (0x69691400, 0x0441),
    (0xa08585a0, 0x8101),
    (0xaa821414, 0x8021),
    (0x50a4a450, 0x8401),
    (0x6a5a0200, 0x8101),
    (0xa9a58000, 0x8101),
    (0x5090a0a8, 0x8009),
    (0xa8a09050, 0x8009),
    (0x24242424, 0x0421),
    (0x00aa5500, 0x0441),
    (0x24924924, 0x0501),
    (0x24499224, 0x0301),
    (0x50a50a50, 0x8401),
    (0x500aa550, 0x8041),
    (0xaaaa4444, 0x8009),
    (0x66660000, 0x8101),
    (0xa5a0a5a0, 0x8021),
    (0x50a050a0, 0x8009),
    (0x69286928, 0x8041),
    (0x44aaaa44, 0x8041),
    (0x66666600, 0x8101),
    (0xaa444444, 0x8009),
    (0x54a854a8, 0x8009),
    (0x95809580, 0x8021),
    (0x96969600, 0x8021),
    (0xa85454a8, 0x8021),
    (0x80959580, 0x8101),
    (0xaa141414, 0x8021),
    (0x96960000, 0x8401),
    (0xaaaa1414, 0x8021),
    (0xa05050a0, 0x8401),
    (0xa0a5a5a0, 0x8101),
    (0x96000000, 0xa001),
    (0x40804080, 0x8009),
    (0xa9a8a9a8, 0x9001),
    (0xaaaaaa44, 0x8009),
    (0x2a4a5254, 0x0109),
];
