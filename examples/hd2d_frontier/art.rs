//! Small repeating surfaces and hand-painted sprite masks, all in linear light after lookup.
use super::*;
use nara::{asset::AssetSlot, texture_gen::*};

pub fn ink(rgb: u32) -> Color {
    Color::from_hex(rgb)
}

pub fn noise(x: u32, y: u32) -> u32 {
    let a = x.wrapping_mul(0x9e3779b9) ^ y.wrapping_mul(0x9f6abc1d);
    let b = (a ^ (a >> 16)).wrapping_mul(0x846ca68b);
    b ^ (b >> 16)
}

pub fn tile(palette: [u32; 5], brick: [u32; 2]) -> Demo<StandardMaterial> {
    let mut color = Canvas2d::new(32, 32)?;
    let mut relief = Field2d::new(32, 32, 0.)?;
    let [w, h] = brick;
    color.fill_fn(|x, y| {
        let row = y / h;
        let index = (y * 32 + x) as usize;
        let x = (x + row % 2 * w / 2) % 32;
        let (u, v) = (x % w, y % h);
        let n = noise(x, y);
        let level = if u == 0 || v == 0 {
            0
        } else if u == 1 || v == 1 {
            4
        } else if n % 13 < 2 {
            1
        } else {
            2 + (noise(x / w, row) % 2) as usize
        };
        relief.values_mut()[index] = [0.22, 0.68, 0.8, 0.88, 1.][level];
        ink(palette[level])
    });
    let bind = |image: ImageAsset| {
        let mut binding = TextureBinding3d::from(TextureRef::Image(AssetSlot::inline(image)));
        binding.sampler.address_mode_u = AddressMode::Repeat;
        binding.sampler.address_mode_v = AddressMode::Repeat;
        binding
    };
    let orm = bind(
        PackedOrm {
            ao: Some(&relief),
            roughness: &Field2d::new(32, 32, 0.83)?,
            metallic: None,
        }
        .pack()?,
    );
    Ok(StandardMaterial::matte(Color::WHITE, 1.)
        .base_color_texture(bind(color.into_image_asset(ImageColorSpace::Srgb)?))
        .normal_map(bind(height_to_normal(&relief, 0.038, WrapMode::Repeat)?))
        .metallic_roughness_texture(orm.clone())
        .occlusion_texture(orm)
        .try_with_descriptor(|desc| desc.sharp_bilinear = true)?)
}

pub fn card(canvas: Canvas2d, size: Vec2) -> Demo<Sprite3d> {
    let mask = Field2d::from_fn(canvas.width(), canvas.height(), |u, v| {
        let x = (u * canvas.width() as f32) as usize;
        let y = (v * canvas.height() as f32) as usize;
        canvas.pixels()[y * canvas.width() as usize + x].a
    })?;
    Ok(Sprite3d::new(AssetSlot::inline(
        canvas.into_image_asset(ImageColorSpace::Srgb)?,
    ))
    .with_normal_map(AssetSlot::inline(alpha_to_bevel_normal(&mask, 2., 0.64)?))
    .with_size(size)
    .with_normal_bend(0.42)
    .with_wrap_diffuse(0.48)
    .with_facing_mode(Sprite3dFacingMode::TiltedCylindrical {
        pitch_compensation: 0.65,
    }))
}

// The four atlas rows are front, left, reverse and right. Columns alternate the leading foot.
const COAT: [&str; 22] = [
    "       kk       ",
    "     kkhhkkk    ",
    "   kkhhhhhhkk   ",
    "  khhlllhhhkhk  ",
    "  khlhlhhhkhhk  ",
    " khhhhhhkhhhkk  ",
    " khhhkhhkskhhk  ",
    " khhkspssspshk  ",
    "  khsspssspshk  ",
    "  kkssssssskk   ",
    "  kraaaaaark    ",
    " kraaarrrrakk   ",
    "karkCCggCcCck   ",
    "krkCckggkccCck  ",
    " kCcckCCkckcck  ",
    " ksskgfffgkssk  ",
    "  kkCcgccCckk   ",
    "   kCcgccccck   ",
    "  kgggggggggk   ",
    "  kkkbkkkbkkk   ",
    "    kbk kbk     ",
    "   kbbk kbbk    ",
];

pub fn person(role: usize) -> Demo<Sprite3d> {
    let mut atlas = Canvas2d::new(20 * 3, 24 * 4)?;
    for row in 0..4 {
        for step in 0..3 {
            for (y, line) in COAT.iter().enumerate() {
                for (x, mut c) in line.bytes().enumerate() {
                    if c == b' ' {
                        continue;
                    }
                    if row == 2 && y < 10 && matches!(c, b'p' | b's') {
                        c = b'h'
                    }
                    if row % 2 == 1 && (6..10).contains(&y) && x >= 7 {
                        c = b'h'
                    }
                    if row == 2 && (12..17).contains(&y) && (5..=10).contains(&x) {
                        c = if y == 13 { b'g' } else { b'b' }
                    }
                    if role == 1 && x.abs_diff(11) + y.abs_diff(5) < 3 {
                        c = if (x, y) == (11, 5) { b'g' } else { b'a' };
                    }
                    if role == 2 && y < 6 {
                        c = if y == 4 {
                            b'g'
                        } else if x < 6 {
                            b'C'
                        } else {
                            b'c'
                        }
                    }
                    let color = match c {
                        b'h' => [0x693431, 0xeec49f, 0x20253c][role],
                        b'l' => [0xe17b3c, 0xfffbe1, 0x395067][role],
                        b'p' => 0x301932,
                        b's' => 0xffcf9c,
                        b'g' => 0xffca53,
                        b'b' => 0x874535,
                        b'a' => [0xff4825, 0xffbb50, 0x5fd9dd][role],
                        b'r' => 0xb32635,
                        b'C' => [0x48e0dc, 0xfffadc, 0x89acd1][role],
                        b'c' => [0x176299, 0xcf3449, 0x3e4c75][role],
                        _ => 0x21182e,
                    };
                    let lift = step != 0 && (y < 19 || (x < 7) == (step == 1));
                    let px = step * 20 + 2 + if row == 3 { 15 - x } else { x };
                    let py = row * 24 + 2 + y - usize::from(lift);
                    atlas.pixels_mut()[py * 60 + px] = ink(color);
                }
            }
        }
    }
    card(atlas, Vec2::new(1.56, 1.872))
}

pub fn lantern() -> Demo<Sprite3d> {
    let mut sheet = Canvas2d::new(36, 18)?;
    sheet.fill_fn(|x, y| {
        let dx = (x as i32 % 12 - 5).abs();
        let dy = (y as i32 - 7).abs();
        let color = if dy == 6 && dx < 4 {
            0x602133
        } else if dx * dx * 3 + dy * dy * 2 < 70 {
            if dx >= 4 || y % 4 == 1 {
                0xff5921
            } else if dx < 2 && dy < 3 + x as i32 / 12 {
                0xffffae
            } else {
                0xffae33
            }
        } else if dx == 0 && y < 17 {
            0xff8527
        } else {
            return Color::TRANSPARENT;
        };
        ink(color)
    });
    Ok(card(sheet, Vec2::new(0.63, 0.945))?
        .with_shadow_policy(Sprite3dShadowPolicy::None)
        .with_receive_shadows(false))
}

// Staggered leaf clusters leave pinholes along the edge of the crown.
pub fn maple(seed: u32, palette: [u32; 5]) -> Demo<Sprite3d> {
    let mut c = Canvas2d::new(72, 80)?;
    for y in 12..80 {
        let bend = 2. * (y as f32 * 0.13).sin();
        let x = (36. + bend) as usize;
        for i in 0..(2 + y / 17) {
            c.pixels_mut()[y * 72 + x + i - 3] = ink(if i < 2 { 0x905036 } else { 0x432339 });
        }
        for sign in [-1, 1] {
            let off = (y as i32 - 58) * sign;
            if (30..58).contains(&y) {
                c.pixels_mut()[y * 72 + (36 + off) as usize] = ink(0x492837);
            }
        }
    }
    for i in 0..95 {
        let n = noise(i, seed);
        let x = (n % 53) as i32 + 10;
        let y = 40 - (i * 30 / 95) as i32 + (x - 36).abs() / 3 + (n / 81 % 7) as i32;
        let r = (n % 6 + 4) as i32;
        for dy in -r..=r {
            for dx in -r..=r {
                let d = noise((x + dx) as u32, (y + dy) as u32);
                if dx * dx + dy * dy * 2 < r * r + (d % 36) as i32 - 16 {
                    let shade = (1 + (i / 35) as i32 - (dy + dx / 2) * 2 / r + (d % 3) as i32 - 1)
                        .clamp(0, 4);
                    c.pixels_mut()[((y + dy) * 72 + x + dx) as usize] =
                        ink(palette[shade as usize]);
                }
            }
        }
    }
    card(c, Vec2::new(5.4, 6.))
}
