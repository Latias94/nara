//! ASTC bounded integer sequence encoding. A group interleaves the low binary
//! bits of each integer with fragments of a shared trit or quint code.
const LEVELS: [u32; 21] = [
    2, 3, 4, 5, 6, 8, 10, 12, 16, 20, 24, 32, 40, 48, 64, 80, 96, 128, 160, 192, 256,
];

pub(super) fn cost(range: usize, count: usize) -> usize {
    let levels = LEVELS[range];
    let bits = levels.trailing_zeros();
    count * bits as usize
        + match levels >> bits {
            3 => (8 * count).div_ceil(5),
            5 => (7 * count).div_ceil(3),
            _ => 0,
        }
}

fn trits(t: u32) -> [u32; 5] {
    let (c, d, e) = if t & 28 == 28 {
        ((t >> 3 & 28) | (t & 3), 2, 2)
    } else if t & 96 == 96 {
        (t & 31, t >> 7, 2)
    } else {
        (t & 31, t >> 5 & 3, t >> 7)
    };
    if c & 3 == 3 {
        [(c >> 2 & 3).min(2), c >> 4, 2, d, e]
    } else if c & 12 == 12 {
        [c & 3, 2, 2, d, e]
    } else {
        [c & 3, c >> 2 & 3, c >> 4, d, e]
    }
}

fn quints(q: u32) -> [u32; 5] {
    let (c, last) = if q & 6 != 6 {
        (q & 31, q >> 5)
    } else if q < 32 {
        return [4, 4, if q & 1 == 1 { 4 } else { q >> 3 }, 0, 0];
    } else {
        ((q & 24) | (!q >> 4 & 6) | (q & 1), 4)
    };
    if c & 7 == 5 {
        [c >> 3, 4, last, 0, 0]
    } else {
        [c & 7, c >> 3, last, 0, 0]
    }
}

// Khronos Data Format, ASTC endpoint and weight unquantization. For mixed
// radices the lowest bit reflects the value about the midpoint.
fn unquantize(m: u32, digit: u32, range: usize, weight: bool) -> u8 {
    let levels = LEVELS[range];
    let bits = levels.trailing_zeros();
    let radix = levels >> bits;
    let precision = if weight { 6 } else { 8 };
    let value = if radix == 1 {
        let mut expanded = m;
        let mut n = bits;
        while n < precision {
            expanded = (expanded << bits) | m;
            n += bits;
        }
        expanded >> (n - precision)
    } else if bits == 0 {
        if radix == 3 {
            [0, 32, 63][digit as usize]
        } else {
            [0, 16, 32, 47, 63][digit as usize]
        }
    } else {
        let q = m >> 1;
        let (b, c) = match (weight, radix, bits) {
            (true, 3, 1) => (0, 50),
            (true, 3, 2) => (69 * q, 23),
            (true, 3, 3) => (33 * q, 11),
            (true, 5, 1) => (0, 28),
            (true, 5, 2) => (66 * q, 13),
            (false, 3, 1) => (0, 204),
            (false, 3, 2) => (278 * q, 93),
            (false, 3, 3) => (133 * q, 44),
            (false, 3, 4) => (65 * q, 22),
            (false, 3, 5) => (129 * q / 4, 11),
            (false, 3, 6) => (257 * q / 16, 5),
            (false, 5, 1) => (0, 113),
            (false, 5, 2) => (268 * q, 54),
            (false, 5, 3) => (261 * q / 2, 26),
            (false, 5, 4) => (129 * q / 2, 13),
            (false, 5, 5) => (257 * q / 8, 6),
            _ => unreachable!("ASTC quantization range"),
        };
        let low = (b + c * digit) >> 2;
        if m & 1 == 0 {
            low
        } else {
            (1 << precision) - 1 - low
        }
    };
    (value + u32::from(weight && value > 32)) as u8
}

pub(super) fn unpack(mut stream: u128, range: usize, weight: bool, output: &mut [u8]) {
    let levels = LEVELS[range];
    let bits = levels.trailing_zeros();
    let widths: &[u32] = match levels >> bits {
        3 => &[2, 2, 1, 2, 1],
        5 => &[3, 2, 2],
        _ => &[0],
    };
    for group in output.chunks_mut(widths.len()) {
        let (mut code, mut shift) = (0, 0);
        for (low, &width) in group.iter_mut().zip(widths) {
            *low = (stream as u32 & ((1 << bits) - 1)) as u8;
            stream >>= bits;
            code |= (stream as u32 & ((1 << width) - 1)) << shift;
            shift += width;
            stream >>= width;
        }
        let digits = match widths.len() {
            5 => trits(code),
            3 => quints(code),
            _ => [0; 5],
        };
        for (low, digit) in group.iter_mut().zip(digits) {
            *low = unquantize(u32::from(*low), digit, range, weight);
        }
    }
}
