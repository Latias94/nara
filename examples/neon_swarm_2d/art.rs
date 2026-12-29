//! Small procedural textures. Positions in the texture functions are in texels.
use super::*;

type Pixel = [u8; 4];
pub type Image = Handle<ImageAsset>;
const CLEAR: Pixel = [0; 4];
const WHITE: Pixel = [255; 4];
const INK: Pixel = [7, 14, 32, 255];
const ICE: Pixel = [76, 247, 255, 255];
const GOLD: Pixel = [255, 177, 50, 255];

pub fn hash(mut x: u32) -> u32 {
    x = (x ^ (x >> 16)).wrapping_mul(0x7feb352d);
    x = (x ^ (x >> 15)).wrapping_mul(0x846ca68b);
    x ^ (x >> 16)
}

fn image(
    world: &mut World,
    w: i32,
    h: i32,
    space: ImageColorSpace,
    pixel: impl Fn(i32, i32) -> Pixel,
) -> DemoResult<Image> {
    let mut bytes = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            bytes.extend(pixel(x, y));
        }
    }
    Ok(add_asset(
        world,
        ImageAsset::new(
            ImageExtent::new(w as u32, h as u32),
            ImageFormat::Rgba8,
            space,
            bytes,
        )?,
    )?)
}

fn sprite(world: &mut World, n: i32, pixel: impl Fn(f32, f32) -> Pixel) -> DemoResult<Image> {
    let c = (n - 1) as f32 * 0.5;
    image(world, n, n, ImageColorSpace::Srgb, |x, y| {
        pixel(x as f32 - c, c - y as f32)
    })
}

fn steel(x: i32, y: i32) -> (Pixel, f32) {
    let a = x.min(127 - x);
    let b = y.min(63 - y);
    let noise = hash((x + 128 * y) as u32);
    let rivet = (a - 6).pow(2) + (b - 6).pow(2);
    if rivet < 6 {
        return ([90, 121, 147, 255], (6 - rivet) as f32 * 0.45);
    }
    let edge = a.min(b);
    if edge == 0 {
        return (INK, -1.6);
    }
    if edge == 1 {
        return ([76, 102, 133, 255], 0.0);
    }
    let streak = hash((x / 22 + 32 * y) as u32) % 14;
    let v = (noise % 7 + streak) as u8;
    if b == 5 && (24..42).contains(&a) {
        return ([75, 97, 120, 255], -0.6);
    }
    ([38 + v, 57 + v, 82 + v, 255], v as f32 * 0.014)
}

pub struct Art {
    pub deck: Image,
    pub normal: Image,
    pub water: Image,
    pub cargo: Image,
    pub pier: Image,
    pub bridge: Image,
    pub barge: Image,
    pub surge: Image,
    pub tower: Image,
    pub colony: Image,
    pub ring: Image,
    pub craft: Image,
    pub drone: Image,
    pub shard: Image,
    pub pulse: Image,
    pub glow: Image,
}

impl Art {
    pub fn new(world: &mut World) -> DemoResult<Self> {
        use ImageColorSpace::{Linear, Srgb};
        let deck = image(world, 128, 64, Srgb, |x, y| steel(x, y).0)?;
        let normal = image(world, 128, 64, Linear, |x, y| {
            let h = |x: i32, y: i32| steel(x.rem_euclid(128), y.rem_euclid(64)).1;
            let v = Vec3::new(h(x - 1, y) - h(x + 1, y), h(x, y + 1) - h(x, y - 1), 1.).normalize()
                * 127.
                + Vec3::splat(128.);
            [v.x as u8, v.y as u8, v.z as u8, 255]
        })?;
        let water = image(world, 192, 256, Srgb, |x, y| {
            let wave = hash(y as u32);
            let offset = (wave % 19) as i32 - 9;
            let dx = (x - 96).abs();
            let stripe = (dx - 74 + offset).abs();
            let shine = (hash((y * 27 + (x + offset) / 11) as u32) % 41) as u8;
            if stripe < 8 && shine > 14 {
                [18, 65 + shine * 2, 96 + shine * 3, 255]
            } else if stripe < 20 {
                [6, 34 + shine, 64 + shine, 255]
            } else {
                [5, 16 + shine / 3, 36 + shine / 2, 255]
            }
        })?;
        let cargo = image(world, 96, 40, Srgb, |x, y| {
            let a = x.min(95 - x);
            let b = y.min(39 - y);
            if a + b < 5 {
                CLEAR
            } else if a.min(b) < 2 || y > 36 {
                INK
            } else if a < 5 || b < 5 {
                if y < 4 || x < 4 {
                    [184, 209, 225, 255]
                } else {
                    [66, 82, 112, 255]
                }
            } else if a < 9 && b < 9 {
                GOLD
            } else if (12..26).contains(&x) && (10..19).contains(&y) {
                [212, 221, 235, 255]
            } else if a < 10 || b < 8 || x % 8 < 2 {
                [41, 51, 80, 255]
            } else if x % 8 == 2 {
                [122, 146, 177, 255]
            } else {
                [75, 97, 132, 255]
            }
        })?;
        let pier = image(world, 64, 32, Srgb, |x, y| {
            let a = x.min(63 - x);
            let b = y.min(31 - y);
            if a + b < 4 {
                CLEAR
            } else if b < 2 || a < 2 {
                INK
            } else if y < 5 {
                [189, 210, 221, 255]
            } else if y > 21 {
                if (x + y) % 14 < 7 { GOLD } else { INK }
            } else if a < 6 || b < 6 {
                [60, 72, 97, 255]
            } else {
                let f = (hash((x + y * 64) as u32) % 24) as u8;
                [105 + f, 118 + f, 140 + f, 255]
            }
        })?;
        let bridge = image(world, 160, 80, Srgb, |x, y| {
            let b = y.min(79 - y);
            if b < 2 || (5..9).contains(&b) {
                INK
            } else if b < 5 {
                ICE
            } else if b < 13 {
                if (x + y) % 18 < 9 { GOLD } else { INK }
            } else if b == 18 || b == 19 || (b > 32 && (x + b) % 32 < 4) {
                [169, 190, 196, 255]
            } else if x % 10 < 2 {
                [34, 47, 64, 255]
            } else {
                [81, 99, 119, 255]
            }
        })?;
        let barge = image(world, 96, 34, Srgb, |x, y| {
            let a = x.min(95 - x);
            let b = y.min(33 - y);
            if a + b < 4 {
                CLEAR
            } else if a.min(b) < 2 {
                ICE
            } else if b < 7 {
                if (x + y) % 12 < 6 { GOLD } else { INK }
            } else if (8..21).contains(&x) && b > 8 {
                if x > 16 || b == 10 {
                    ICE
                } else {
                    [39, 95, 128, 255]
                }
            } else if (26..83).contains(&x) && b > 8 {
                match (x - 26) % 19 {
                    0..=1 => INK,
                    2 | 17 => [223, 215, 197, 255],
                    _ if x % 4 == 0 => [73, 57, 83, 255],
                    _ => [184, 85, 60, 255],
                }
            } else if x > 88 && b > 11 {
                GOLD
            } else {
                INK
            }
        })?;
        let surge = image(world, 150, 96, Srgb, |x, y| {
            let a = x.min(149 - x);
            let b = y.min(95 - y);
            let edge = a.min(b).min((a + b - 16) / 2);
            if edge < 0 {
                CLEAR
            } else if edge < 2 || (edge < 7 && (x + y) % 14 < 7) {
                GOLD
            } else if ((x - 75).abs() + (y - 48).abs() - 23).abs() < 2
                || ((x - 75).abs() < 3 && ((35..51).contains(&y) || (55..60).contains(&y)))
            {
                WHITE
            } else if (x + y) % 18 < 3 {
                [255, 84, 22, 145]
            } else {
                [215, 20, 50, 87]
            }
        })?;
        let tower = sprite(world, 64, |x, y| {
            let r = x.hypot(y);
            let theta = y.atan2(x);
            if r > 30. {
                CLEAR
            } else if r > 27. || (18.0..21.0).contains(&r) {
                INK
            } else if r > 21. {
                if (theta * 8.).cos() > 0.45 {
                    GOLD
                } else {
                    [85, 107, 138, 255]
                }
            } else if r > 13. {
                [167, 196, 208, 255]
            } else if r > 10. {
                INK
            } else if r > 7. {
                ICE
            } else {
                WHITE
            }
        })?;
        let ring = sprite(world, 192, |x, y| {
            let r = x.hypot(y);
            let a = y.atan2(x);
            if ((85.0..88.).contains(&r) && (a * 6.).cos() > -0.65)
                || ((91.0..95.).contains(&r) && (a * 60.).cos() > 0.65)
                || ((70.0..71.5).contains(&r) && (a * 3.).cos() > 0.)
            {
                WHITE
            } else {
                CLEAR
            }
        })?;
        let colony = sprite(world, 144, |x, y| {
            let r = x.hypot(y);
            let a = y.atan2(x);
            let hex = y.abs().max(0.866 * x.abs() + 0.5 * y.abs());
            if hex > 60. {
                CLEAR
            } else if hex > 57. {
                INK
            } else if hex > 54. {
                ICE
            } else if r > 45. {
                if (a * 6.).cos() > 0.3 {
                    [36, 64, 89, 255]
                } else {
                    [88, 122, 148, 255]
                }
            } else if r > 41. || r < 31. && r > 26. {
                INK
            } else if r > 31. {
                if (a * 24.).cos() > -0.45 { ICE } else { INK }
            } else if hex > 20. {
                ICE
            } else if hex > 14. {
                [16, 100, 164, 255]
            } else {
                WHITE
            }
        })?;
        let craft = sprite(world, 96, |x, y| {
            let a = y.abs();
            let fin = (a - 19. + 0.5 * x).abs();
            if a < 3. && x < -24. && x > -43. || (14.0..18.).contains(&a) && x < -19. && x > -38. {
                ICE
            } else if a < 13. - x * 0.27 && x > -27. && x < 43. {
                if a < 7. && x > -11. && x < 15. - a * 1.4 {
                    if a < 4. { ICE } else { INK }
                } else if a > 9. - x * 0.23 || x < -19. {
                    [36, 114, 172, 255]
                } else {
                    WHITE
                }
            } else if fin < 8. && x > -33. && x < 19. {
                if fin > 5. {
                    ICE
                } else if x > -20. {
                    WHITE
                } else {
                    [20, 66, 117, 255]
                }
            } else {
                CLEAR
            }
        })?;
        let drone = sprite(world, 32, |x, y| {
            let a = y.abs();
            if x > -12. && x < 15. - 1.7 * a && x > 4. - 1.45 * a || (x + 4.).abs() + a < 4. {
                WHITE
            } else if a < 9. - x * 0.45 && x > -10. && x < 12. {
                INK
            } else {
                CLEAR
            }
        })?;
        let shard = sprite(world, 20, |x, y| {
            let d = x.abs().max(0.866 * y.abs() + 0.5 * x.abs());
            if d > 8. {
                CLEAR
            } else if d > 5. || d < 2. {
                WHITE
            } else {
                [128, 112, 96, 255]
            }
        })?;
        let pulse = image(world, 32, 8, Srgb, |x, y| {
            let a = (y as f32 - 3.5).abs();
            if a < 0.8 + x as f32 * 0.09 && x < 32 - a as i32 {
                [255, 255, 255, (x * 14).min(255) as u8]
            } else {
                CLEAR
            }
        })?;
        let glow = sprite(world, 96, |x, y| {
            [
                255,
                255,
                255,
                (255. * (1. - x.hypot(y) / 48.).max(0.).powi(3)) as u8,
            ]
        })?;
        Ok(Self {
            deck,
            normal,
            water,
            cargo,
            pier,
            bridge,
            barge,
            surge,
            tower,
            colony,
            ring,
            craft,
            drone,
            shard,
            pulse,
            glow,
        })
    }
}
