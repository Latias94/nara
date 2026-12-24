//! Tileable pigment, relief and channel packing. All painter coordinates repeat at one tile.
use crate::{DemoResult, world_layout::smoothstep};
use nara::texture_gen::{
    Canvas2d, Field2d, PackedOrm, WrapMode, height_to_normal,
    noise::{hash_unit, periodic_value, periodic_worley},
};
use nara::{asset::AssetSlot, prelude::*};
use std::f32::consts::TAU;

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
    let broad = periodic_value(u, v, 5, 5, seed);
    let stroke = periodic_value(u, v, 11, 61, seed + 1);
    let grain = hash_unit(x, y, seed) - 0.5;
    let mut tone = 0.83 + 0.22 * broad + 0.12 * stroke + 0.065 * grain;
    let mut relief = 0.22 + 0.23 * broad + 0.13 * stroke + grain * 0.045;
    let mut ao = 0.97;
    let mut color = Vec3::from_array(PIGMENTS[i].map(f32::from));
    let mut rough = ROUGH[i] + 0.11 * (stroke - 0.5) + 0.05 * grain;
    let edge = |t: f32| (t.fract() - 0.5).abs();
    match i {
        0 => {
            let band = (v * 5.0).fract();
            let wave = periodic_value(u, v, 3, 12, seed + 8);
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
            let fiber = periodic_value(u, v, 89, 15, seed + 3);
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
                tone += 0.13 * hash_unit(block as u32 % 3, layer as u32, seed) - 0.22 * joint;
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
            let cells = if i == 8 { 10 } else { 21 };
            let site = periodic_worley(u, v, cells, cells, seed);
            let dist = site.f1 * site.f1;
            let tint = site.cell_value();
            let amount = if i == 8 { 1.0 } else { 0.32 };
            let round = 1.0 - smoothstep(0.03, 0.28, dist);
            tone += amount * (0.27 * round + 0.35 * tint - 0.38);
            relief += amount * (round - 0.36) * 0.5;
            ao -= amount * 0.4 * (1.0 - round);
        }
        _ => {
            let blades = periodic_value(u, v, 46, 13, seed + 7);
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

pub(super) fn synthesize(i: usize) -> DemoResult<[AssetSlot<ImageAsset>; 3]> {
    let n = if i < 6 { 256 } else { 128 };
    let mut base = Canvas2d::new(n, n)?;
    let mut height = Field2d::new(n, n, 0.)?;
    let mut roughness = Field2d::new(n, n, 0.)?;
    let mut ao = Field2d::new(n, n, 0.)?;
    base.fill_fn(|x, y| {
        let k = (y * n + x) as usize;
        let (rgb, h, r, occlusion) = dab(i, x, y, n);
        height.values_mut()[k] = h;
        roughness.values_mut()[k] = r;
        ao.values_mut()[k] = occlusion;
        // Quantize the byte-space pigments before the canvas decodes sRGB.
        let [r, g, b] = rgb.to_array().map(|channel| channel.round() as u8);
        Color::from_srgb_u8(r, g, b, 255)
    });
    // Match the painter's original two-texel slope with a 0.78 Z component.
    let normal = height_to_normal(&height, 2. / (0.78 * n as f32), WrapMode::Repeat)?;
    // Terrain uses the same RG channels as ORM, with height in blue.
    let metal = (i == 4)
        .then(|| Field2d::new(n, n, 224. / 255.))
        .transpose()?;
    let data = PackedOrm {
        ao: Some(&ao),
        roughness: &roughness,
        metallic: if i >= 6 {
            Some(&height)
        } else {
            metal.as_ref()
        },
    }
    .pack()?;
    Ok([
        AssetSlot::inline(base.into_image_asset(ImageColorSpace::Srgb)?),
        AssetSlot::inline(normal),
        AssetSlot::inline(data),
    ])
}

pub(crate) fn ground_layer(index: usize) -> DemoResult<TerrainLayer3d> {
    let [albedo, normal, ao_roughness_height] = synthesize(6 + index)?;
    Ok(TerrainLayer3d {
        base_color: Color::WHITE,
        roughness: 1.0,
        albedo_texture: Some(albedo),
        normal_texture: Some(normal),
        ao_roughness_height_texture: Some(ao_roughness_height),
        uv_scale: [0.29, 0.46, 0.69, 0.53, 0.17, 0.22, 0.62, 0.31][index],
        litter_receptivity: [0.58, 0.49, 0.14, 0.24, 0.18, 0.9, 1.0, 0.07][index],
        snow_receptivity: [1.0, 0.89, 0.3, 0.68, 0.55, 1.0, 0.95, 1.0][index],
        height_blend_bias: [0.0, 0.02, 0.04, 0.0, 0.07, 0.0, 0.05, 0.1][index],
        ..Default::default()
    })
}
