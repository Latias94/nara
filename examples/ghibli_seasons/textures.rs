//! Tileable pigment, relief and channel packing. All painter coordinates repeat at one tile.
use crate::{DemoResult, world_layout::smoothstep};
use nara::{asset::AssetProductRef, prelude::*};
use std::f32::consts::TAU;

fn hash(x: u32, y: u32, seed: u32) -> f32 {
    let a = x.wrapping_mul(0x8da6b343) ^ y.wrapping_mul(0xd8163841) ^ seed.wrapping_mul(0xcb1ab31f);
    let b = (a ^ (a >> 16)).wrapping_mul(0x7feb352d);
    ((b ^ (b >> 15)) & 65535) as f32 / 65535.0
}
fn wash(u: f32, v: f32, w: u32, h: u32, seed: u32) -> f32 {
    let x = u * w as f32;
    let y = v * h as f32;
    let a = smoothstep(0.0, 1.0, x.fract());
    let b = smoothstep(0.0, 1.0, y.fract());
    let row = |j| hash(x as u32 % w, j, seed) * (1.0 - a) + hash((x as u32 + 1) % w, j, seed) * a;
    row(y as u32 % h) * (1.0 - b) + row((y as u32 + 1) % h) * b
}

// Base pigments in sRGB bytes. The last eight entries are the terrain palette in splat order.
const PIGMENTS: [[u8; 3]; 14] = [
    [137, 77, 46],
    [67, 78, 96],
    [234, 219, 184],
    [133, 132, 115],
    [191, 110, 58],
    [249, 241, 212],
    [132, 167, 73],
    [92, 111, 61],
    [145, 139, 118],
    [188, 155, 109],
    [115, 128, 143],
    [80, 101, 72],
    [172, 96, 44],
    [227, 237, 248],
];
const ROUGH: [f32; 14] = [
    0.66, 0.52, 0.86, 0.81, 0.36, 0.88, 0.84, 0.75, 0.62, 0.86, 0.73, 0.87, 0.81, 0.78,
];

fn dab(i: usize, x: u32, y: u32, n: u32) -> (Vec3, f32, f32, f32) {
    let (u, v) = (x as f32 / n as f32, y as f32 / n as f32);
    let seed = 411 + i as u32;
    let broad = wash(u, v, 5, 5, seed);
    let stroke = wash(u, v, 11, 61, seed + 1);
    let grain = hash(x, y, seed) - 0.5;
    let mut tone = 0.83 + 0.22 * broad + 0.12 * stroke + 0.065 * grain;
    let mut relief = 0.22 + 0.23 * broad + 0.13 * stroke + grain * 0.045;
    let mut ao = 0.97;
    let mut color = Vec3::from_array(PIGMENTS[i].map(f32::from));
    let mut rough = ROUGH[i] + 0.11 * (stroke - 0.5) + 0.05 * grain;
    let edge = |t: f32| (t.fract() - 0.5).abs();
    match i {
        0 => {
            let band = (v * 5.0).fract();
            let wave = wash(u, v, 3, 12, seed + 8);
            let ring = (TAU * (v * 32.0 + broad * 1.4 + 0.25 * stroke + 0.74 * wave)).sin();
            let peg = ((edge(u + 0.44) * 1.5).powi(2) + ((band - 0.5) * 0.2).powi(2)).sqrt();
            let seam = smoothstep(0.454, 0.499, (band - 0.5).abs())
                .max(1.0 - smoothstep(0.009, 0.016, peg));
            relief += 0.027 * ring - 0.27 * seam;
            ao -= 0.44 * seam;
            tone += 0.054 * ring - 0.26 * seam + (wave - 0.5) * 0.19;
        }
        1 => {
            let rib = (TAU * u * 7.0).cos();
            let lap = (v * 6.0 + 0.03 * rib + 0.04).fract();
            let lip = smoothstep(0.86, 1.0, lap);
            relief += 0.19 * rib + 0.24 * lap - 0.18 * lip;
            ao -= 0.31 * lip;
            tone += 0.09 * rib - 0.16 * lip;
            color = color.lerp(
                Vec3::new(131.0, 135.0, 81.0),
                0.55 * smoothstep(0.76, 0.95, broad + 0.16 * grain),
            );
        }
        2 | 5 | 13 => {
            let fiber = wash(u, v, 89, 15, seed + 3);
            tone = 0.68 + tone * 0.31 + 0.046 * (fiber - 0.5);
            relief = 0.29 + relief * 0.26 + 0.04 * fiber;
            if i == 5 {
                tone -= 0.048 * smoothstep(0.44, 0.5, edge(u).max(edge(v)));
            }
        }
        3 | 4 | 10 => {
            let layer = (v * 6.0 + 0.13 * broad).floor() % 6.0;
            let block = u * 3.0 + layer * 0.5 + 0.035 * stroke;
            if i == 3 {
                let joint = smoothstep(0.423, 0.49, edge(block).max(edge(v * 6.0 + 0.13 * broad)));
                ao -= 0.38 * joint;
                relief += 0.16 - 0.37 * joint;
                tone += 0.13 * hash(block as u32 % 3, layer as u32, seed) - 0.22 * joint;
            }
            if i == 4 {
                color = color.lerp(
                    Vec3::new(63.0, 143.0, 124.0),
                    smoothstep(0.56, 0.79, broad * 0.68 + 0.32 * stroke + 0.12 * grain),
                );
                rough = rough.clamp(0.28, 0.45);
            } else {
                tone += 0.055 * (v * TAU * 25.0 + broad * 7.0).cos();
            }
        }
        8 | 9 => {
            let cells = if i == 8 { 10.0 } else { 21.0 };
            let a = u * cells;
            let b = v * cells;
            let mut dist = 1.0f32;
            let mut tint = 0.0;
            for dy in -1..=1 {
                for dx in -1..=1 {
                    let cx = (a as i32 + dx).rem_euclid(cells as i32) as u32;
                    let cy = (b as i32 + dy).rem_euclid(cells as i32) as u32;
                    let px = a.fract() - dx as f32 - 0.2 - 0.6 * hash(cx, cy, seed);
                    let py = b.fract() - dy as f32 - 0.2 - 0.6 * hash(cx, cy, seed + 2);
                    let r = px * px + py * py;
                    if r < dist {
                        dist = r;
                        tint = hash(cx, cy, seed + 5);
                    }
                }
            }
            let amount = if i == 8 { 1.0 } else { 0.32 };
            let round = 1.0 - smoothstep(0.03, 0.28, dist);
            tone += amount * (0.27 * round + 0.35 * tint - 0.38);
            relief += amount * (round - 0.36) * 0.5;
            ao -= amount * 0.4 * (1.0 - round);
        }
        _ => {
            let blades = wash(u, v, 46, 13, seed + 7);
            let fleck = smoothstep(0.64, 0.86, blades + grain * 0.22);
            tone += 0.19 * fleck - 0.07;
            relief += 0.15 * fleck;
            if i == 12 {
                color = color.lerp(Vec3::new(236.0, 161.0, 45.0), fleck);
            }
        }
    }
    (color * tone, relief, rough, ao)
}

pub(super) fn synthesize(world: &mut World, i: usize) -> DemoResult<[AssetProductRef; 3]> {
    let n = if i < 6 { 256 } else { 128 };
    let texels: Vec<_> = (0..n * n).map(|k| dab(i, k % n, k / n, n)).collect();
    let [mut base, mut normals, mut data] =
        std::array::from_fn(|_| Vec::with_capacity(texels.len() * 4));
    let height = |x, y| texels[((y % n) * n + x % n) as usize].1;
    let byte = |v: f32| (v * 255.0).round() as u8;
    for (k, &(rgb, h, r, ao)) in texels.iter().enumerate() {
        let (x, y) = (k as u32 % n, k as u32 / n);
        let normal = Vec3::new(
            height(x + n - 1, y) - height(x + 1, y),
            height(x, y + n - 1) - height(x, y + 1),
            0.78,
        )
        .normalize();
        base.extend(rgb.extend(255.0).to_array().map(|v| v.round() as u8));
        normals.extend(
            (normal * 0.5 + Vec3::splat(0.5))
                .extend(1.0)
                .to_array()
                .map(byte),
        );
        // Terrain uses roughness/AO/height, while the standard surface expects ORM.
        data.extend(if i >= 6 {
            [byte(r), byte(ao), byte(h), 255]
        } else {
            [byte(ao), byte(r), if i == 4 { 224 } else { 0 }, 255]
        });
    }
    let mut register = |channel, space, pixels| -> DemoResult<AssetProductRef> {
        let slot = i * 3 + channel;
        let reference =
            AssetProductRef::primary(format!("0193b721-d001-7000-8312-{slot:012x}").parse()?);
        let handle = world
            .resource_mut::<AssetServer>()
            .reserve_product::<ImageAsset>(reference)?;
        world.resource_mut::<Assets<ImageAsset>>().insert(
            handle,
            ImageAsset::new(ImageExtent::new(n, n), ImageFormat::Rgba8, space, pixels)?,
        );
        Ok(reference)
    };
    Ok([
        register(0usize, ImageColorSpace::Srgb, base)?,
        register(1, ImageColorSpace::Linear, normals)?,
        register(2, ImageColorSpace::Linear, data)?,
    ])
}

pub(crate) fn ground_layer(world: &mut World, index: usize) -> DemoResult<TerrainLayer3d> {
    let [base, normal, data] = synthesize(world, 6 + index)?;
    Ok(TerrainLayer3d {
        base_color: Color::WHITE,
        roughness: 1.0,
        base_color_texture: Some(base),
        normal_texture: Some(normal),
        roughness_ao_texture: Some(data),
        uv_scale: [0.29, 0.46, 0.69, 0.53, 0.17, 0.22, 0.62, 0.31][index],
        litter_receptivity: [0.58, 0.49, 0.14, 0.24, 0.18, 0.9, 1.0, 0.07][index],
        snow_receptivity: [1.0, 0.89, 0.3, 0.68, 0.55, 1.0, 0.95, 1.0][index],
        height_blend_bias: [0.0, 0.02, 0.04, 0.0, 0.07, 0.0, 0.05, 0.1][index],
        ..Default::default()
    })
}
