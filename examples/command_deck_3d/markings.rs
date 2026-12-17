//! The same sRGB image path serves deck plating and projector stencils.
use super::*;
use nara::asset::AssetSlot;
use std::f32::consts::FRAC_PI_2;

type Image = AssetSlot<ImageAsset>;
fn texture(paint: impl Fn(f32, f32, u32) -> [u8; 4]) -> DemoResult<Image> {
    const N: u32 = 256;
    let mut pixels = Vec::with_capacity((N * N * 4) as usize);
    for y in 0..N {
        for x in 0..N {
            let uv = |p: u32| (p as f32 + 0.5) / 128. - 1.;
            let noise = (x + y * N)
                .wrapping_mul(0x9e3779b9)
                .rotate_left(13)
                .wrapping_mul(0x85ebca6b);
            pixels.extend(paint(uv(x), uv(y), noise));
        }
    }
    Ok(AssetSlot::inline(ImageAsset::new(
        ImageExtent::new(N, N),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        pixels,
    )?))
}

pub fn plate() -> DemoResult<TextureRef> {
    Ok(TextureRef::Image(texture(|x, y, n| {
        let u = x.abs();
        let v = y.abs();
        let grain = ((y * 740.).sin() * 4. + (n % 11) as f32) as u8;
        let a = if u.max(v) > 0.979 || u + v > 1.88 || ((u - 0.91).hypot(v - 0.91) < 0.021) {
            26
        } else if u.max(v) > 0.96 {
            126
        } else if u > 0.82 && v < 0.26 && (y * 55.).sin() > 0. {
            48
        } else {
            79 + grain
        };
        [a, a + 13, a + 26, 255]
    })?))
}
const GOLD: [u8; 4] = [255, 183, 25, 255];
const WHITE: [u8; 4] = [224, 244, 249, 255];
const CLEAR: [u8; 4] = [0; 4];

fn number(digit: usize) -> DemoResult<Image> {
    // Stencil numerals with a squared zero and a narrow break at each joint.
    let masks = [0x3f, 0x06, 0x5b, 0x4f, 0x66, 0x6d, 0x7d, 0x07, 0x7f];
    texture(|x, y, _| {
        let bits = masks[if x < 0. { 0 } else { digit }];
        let u = (x.abs() - 0.48).abs();
        let seg = if u < 0.28 && (y.abs() - 0.81).abs() < 0.105 {
            if y < 0. { 0 } else { 3 }
        } else if u < 0.28 && y.abs() < 0.105 {
            6
        } else if (u - 0.29).abs() < 0.091 && (y.abs() - 0.405).abs() < 0.28 {
            match (x.abs() > 0.48, y > 0.) {
                (true, false) => 1,
                (true, true) => 2,
                (false, true) => 4,
                _ => 5,
            }
        } else {
            return CLEAR;
        };
        if bits & (1 << seg) != 0 { WHITE } else { CLEAR }
    })
}

pub fn project(world: &mut World) -> DemoResult {
    let hazard = texture(|x, y, _| {
        if y.abs() > 0.91 || (y - x.abs() * 2.8).rem_euclid(1.) < 0.51 {
            GOLD
        } else {
            [15, 20, 24, 255]
        }
    })?;
    let target = texture(|x, y, _| {
        let r = x.hypot(y);
        let axis = x.abs().min(y.abs());
        if (r - 0.84).abs() < 0.052 || (axis < 0.05 && r > 0.68) {
            GOLD
        } else if (r - 0.7).abs() < 0.015
            || ((r - 0.98).abs() < 0.016 && (y.atan2(x) * 32.).cos() > 0.)
        {
            WHITE
        } else {
            CLEAR
        }
    })?;
    let scorch = texture(|x, y, n| {
        let a = y.atan2(x);
        let r = x.hypot(y) + 0.046 * (a * 17.).sin() + 0.064 * (n % 100) as f32 / 100.;
        let soot = (1. - (r - 0.55).abs() * 2.5).max(0.);
        [28, 15, 11, (soot * 212.) as u8]
    })?;
    let dash = texture(|x, y, _| {
        if x.abs() < 0.46 || (x > 0.77 && y.abs() < 0.7) {
            WHITE
        } else {
            CLEAR
        }
    })?;
    let mut count = 0;
    // Adjacent projectors sharing a texture form a single render run. Keep the
    // soot below the paint and group the eight numeral sheets individually.
    let mut stamp = |order, image: &Image, p: Vec3, w: f32, h: f32, yaw: f32, wall: bool| {
        let rotation = Quat::from_rotation_y(yaw)
            * if wall {
                Quat::IDENTITY
            } else {
                Quat::from_rotation_x(-FRAC_PI_2)
            };
        world.spawn((
            Decal3d {
                half_extents: Vec3::new(w * 0.5, h * 0.5, 0.09),
                coverage: DecalCoverage3d::Box { feather: 0.01 },
                order,
                ..Default::default()
            },
            DecalMaterial3d::from_image(image.clone()),
            Visibility::Inherited,
            Transform3d::from_translation(p).with_rotation(rotation),
        ));
        count += 1;
    };
    for row in 0..8 {
        let z = row as f32 * 5. - 17.5;
        let digits = number(row + 1)?;
        for x in [-12., -4., 4., 12.] {
            let p = Vec3::new(x, 0., z);
            stamp(1, &target, p, 4.35, 4.35, 0., false);
            stamp(4 + row as i32, &digits, p, 2.15, 1.75, 0., false);
            stamp(2, &hazard, p + Vec3::X * 2.87, 0.94, 3.55, 0., false);
            stamp(
                0,
                &scorch,
                p + Vec3::new(-2.38, 0., 1.48),
                1.88,
                1.73,
                0.,
                false,
            );
        }
        for side in [-1., 1.] {
            for j in 0..4 {
                stamp(
                    if j == 0 { 4 + row as i32 } else { 2 },
                    if j == 0 { &digits } else { &hazard },
                    Vec3::new(16.96 * side, 0.74, z - 1.875 + j as f32 * 1.25),
                    1.14,
                    0.87,
                    -side * FRAC_PI_2,
                    true,
                );
            }
        }
    }
    for i in 0..16 {
        for j in 0..20 {
            stamp(
                3,
                &dash,
                Vec3::new(
                    -12. + (i / 4) as f32 * 8. + [-3.62, -3.39, 3.46, 3.69][i % 4],
                    0.,
                    -19. + j as f32 * 2.,
                ),
                0.18,
                1.27,
                0.,
                false,
            );
        }
    }
    assert_eq!(count, DECAL_COUNT);
    Ok(())
}
