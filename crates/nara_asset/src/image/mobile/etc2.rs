//! ETC2 RGB8 with optional leading EAC alpha. The selector planes run down columns.
pub(super) const MODIFIERS: [[i32; 2]; 8] = [
    [2, 8],
    [5, 17],
    [9, 29],
    [13, 42],
    [18, 60],
    [24, 80],
    [33, 106],
    [47, 183],
];
const DISTANCE: [i32; 8] = [3, 6, 11, 16, 23, 32, 41, 64];
pub(super) const ALPHA: [[i32; 4]; 16] = [
    [2, 5, 8, 14],
    [2, 6, 9, 12],
    [1, 4, 7, 12],
    [1, 3, 5, 12],
    [2, 5, 7, 11],
    [2, 6, 8, 10],
    [3, 6, 7, 10],
    [2, 4, 7, 10],
    [1, 5, 7, 9],
    [1, 4, 7, 9],
    [1, 3, 7, 9],
    [1, 4, 6, 9],
    [2, 3, 6, 9],
    [0, 1, 2, 9],
    [3, 5, 7, 8],
    [2, 4, 6, 8],
];

type Rgb = [i32; 3];
enum Paint {
    Split([Rgb; 2]),
    Palette([Rgb; 4]),
    Planar(Rgb, Rgb, Rgb),
}

fn paint([r, g, b, m, e, f, h, k]: [i32; 8]) -> Paint {
    let base = [r, g, b];
    if m & 2 == 0 {
        return Paint::Split([base.map(|v| (v >> 4) * 17), base.map(|v| (v & 15) * 17)]);
    }
    let first = base.map(|v| v >> 3);
    let second = base.map(|v| (v >> 3) + ((v & 7) ^ 4) - 4);
    let add = |rgb: Rgb, d| rgb.map(|v| v + d);
    match second.iter().position(|v| !(0..32).contains(v)) {
        None => Paint::Split([first, second].map(|rgb| rgb.map(|v| (v << 3) | (v >> 2)))),
        Some(0) => {
            let a = [(r >> 1 & 12) | (r & 3), g >> 4, g & 15].map(|v| v * 17);
            let z = [b >> 4, b & 15, m >> 4].map(|v| v * 17);
            let d = DISTANCE[((m >> 1 & 6) | (m & 1)) as usize];
            Paint::Palette([a, add(z, d), z, add(z, -d)])
        }
        Some(1) => {
            let a = [
                r >> 3 & 15,
                (r & 7) << 1 | (g >> 4 & 1),
                g & 8 | (g & 3) << 1 | b >> 7,
            ]
            .map(|v| v * 17);
            let z = [b >> 3 & 15, (b & 7) << 1 | m >> 7, m >> 3 & 15].map(|v| v * 17);
            let d = DISTANCE[((m & 4) | (m & 1) << 1) as usize + usize::from(a >= z)];
            Paint::Palette([add(a, d), add(a, -d), add(z, d), add(z, -d)])
        }
        _ => {
            let expand =
                |r: i32, g: i32, b: i32| [r << 2 | r >> 4, g << 1 | g >> 6, b << 2 | b >> 4];
            Paint::Planar(
                expand(
                    r >> 1 & 63,
                    (r & 1) << 6 | g >> 1 & 63,
                    (g & 1) << 5 | b & 24 | (b & 3) << 1 | m >> 7,
                ),
                expand((m >> 1 & 62) | (m & 1), e >> 1, (e & 1) << 5 | f >> 3),
                expand((f & 7) << 3 | h >> 5, (h & 31) << 2 | k >> 6, k & 63),
            )
        }
    }
}

pub(super) fn decode(bytes: &[u8], out: &mut [u8; 256]) {
    let (alpha, color) = bytes.split_at(bytes.len() - 8);
    let color: [u8; 8] = color.try_into().expect("validated RGB block");
    let mode = paint(color.map(i32::from));
    let m = color[3];
    let selectors = u64::from_be_bytes(color);
    let alpha_bits = <[u8; 8]>::try_from(alpha).ok().map(u64::from_be_bytes);
    for (i, pixel) in out[..64].as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let (x, y) = (i % 4, i / 4);
        let bit = x * 4 + y;
        let index = ((selectors >> bit & 1) | (selectors >> (bit + 15) & 2)) as usize;
        let rgb = match mode {
            Paint::Palette(colors) => colors[index],
            Paint::Split(colors) => {
                let half = if m & 1 == 0 { x / 2 } else { y / 2 };
                let table = (m >> (5 - 3 * half)) & 7;
                let delta = MODIFIERS[table as usize][index & 1];
                colors[half].map(|v| if index < 2 { v + delta } else { v - delta })
            }
            Paint::Planar(o, h, v) => std::array::from_fn(|c| {
                o[c] + ((x as i32 * (h[c] - o[c]) + y as i32 * (v[c] - o[c]) + 2) >> 2)
            }),
        };
        pixel[..3].copy_from_slice(&rgb.map(|v| v.clamp(0, 255) as u8));
        pixel[3] = alpha_bits.map_or(255, |bits| {
            let code = (bits >> (45 - bit * 3) & 7) as usize;
            let magnitude = ALPHA[(alpha[1] & 15) as usize][code & 3];
            let delta = if code < 4 { -1 - magnitude } else { magnitude };
            (i32::from(alpha[0]) + i32::from(alpha[1] >> 4) * delta).clamp(0, 255) as u8
        });
    }
}
