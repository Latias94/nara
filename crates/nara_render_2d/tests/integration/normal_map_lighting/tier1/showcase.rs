use std::{f32::consts::TAU, path::PathBuf};

use nara_asset::{BlendMode, Handle, add_asset};
use nara_core::{Color, Vec2, Vec3};
use nara_ecs::{Entity, World};
use nara_render_2d::{
    Camera2d,
    lighting::{
        LightOccluder2d, LightShadow2d, Lighting2d, LightingDefaults2d, PointLight2d, Unlit2d,
    },
    material::AlphaMode,
    sprite::Sprite,
    tilemap::{TileAtlasLayout, TileCell, TileCoord, TileIndex, TileRotation, TileSet, Tilemap},
};
use nara_render_core::{
    Extent2d, PostProcessMode, RenderImage2d, RenderImagePacket, image::ImageAsset,
};
use nara_render_data::{
    DirectionalLight2d, Emissive2d, LightBlendMode2d, LightInfluence2d, LightOccluderOptions2d,
    LightReceiver2d, LightSurface2d, LightTransmittance2d, LocalLightOptics2d, SelfShadow2d,
};
use nara_render_host::write_rgba8_png;
use nara_scene::spatial::Transform;

use super::Probe;
use crate::normal_map_lighting::{fixture_for, image_asset, normal_pixel, sphere_images};

const WIDTH: u32 = 896;
const HEIGHT: u32 = 504;
const VIEW_HEIGHT: f32 = 9.0;

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn workshop_showcase_gpu_readback() {
    let image = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(WIDTH, HEIGHT).unwrap(),
    )
    .unwrap()
    .with_post_process_mode(PostProcessMode::Disabled);
    let (mut app, camera) = fixture_for(image, VIEW_HEIGHT);
    let world = app.world_mut().unwrap();
    world.get_mut::<Camera2d>(camera).unwrap().clear_color = Some(Color::from_hex(0x0b111b));
    world.insert_resource(LightingDefaults2d(Lighting2d {
        ambient: Color::rgb(0.18, 0.21, 0.27),
    }));
    build_floor(world);
    build_wall(world);
    build_bench(world);
    build_glass(world);
    build_sign(world);
    let subtract = install_lights(world);

    let mut probe = Probe::new(app, image);
    let _ = probe.frame();
    let (pixels, _) = probe.frame();
    if let Some(path) = std::env::var_os("NARA_W98A_SHOWCASE_PNG").map(PathBuf::from) {
        if let Some(directory) = path
            .parent()
            .filter(|directory| !directory.as_os_str().is_empty())
        {
            std::fs::create_dir_all(directory).unwrap();
        }
        write_rgba8_png(&path, WIDTH, HEIGHT, &pixels).unwrap();
        eprintln!("Wrote lighting showcase to {}", path.display());
    }

    probe.edit(|world| world.get_mut::<PointLight2d>(subtract).unwrap().intensity = 0.0);
    let (without_subtract, _) = probe.frame();
    let changed = pixels
        .as_chunks::<4>()
        .0
        .iter()
        .zip(without_subtract.as_chunks::<4>().0)
        .filter(|(before, after)| before[1].abs_diff(after[1]) > 8)
        .count();
    assert!(
        changed > 500,
        "subtract light must visibly affect the workshop, changed {changed} pixels"
    );
    super::finish(probe);
}

fn build_floor(world: &mut World) {
    let deck = texture(world, 32, 32, |x, y| {
        let grain = x.wrapping_mul(37).wrapping_add(y.wrapping_mul(61)) as u8 % 5;
        match (x.min(31 - x), y.min(31 - y)) {
            (0, _) | (_, 0) => [8, 12, 18, 255],
            (1, _) | (_, 1) => [47, 51, 59, 255],
            _ if (x == 4 || x == 27) && (y == 4 || y == 27) => [20, 25, 36, 255],
            _ => [31 + grain, 37 + grain, 47 + grain, 255],
        }
    });
    let relief = texture(world, 32, 32, |x, y| {
        let bevel = |p: u32| match p {
            1 => -0.56,
            30 => 0.56,
            _ => 0.0,
        };
        normal_pixel(Vec3::new(bevel(x), -bevel(y), 1.0))
    });
    let set = add_asset(
        world,
        TileSet::from_image(deck, TileAtlasLayout::grid(Vec2::splat(32.0), 1, 1))
            .with_alpha_mode(AlphaMode::Opaque),
    )
    .unwrap();
    let mut map = Tilemap::new(Vec2::ONE).with_tileset(set);
    for y in -4..4 {
        for x in -8..8 {
            let shade = if x < -1 {
                Color::rgb(0.92, 0.87, 0.83)
            } else {
                Color::rgb(0.78, 0.9, 1.0)
            };
            let rotation = if (x + y) % 2 == 0 {
                TileRotation::None
            } else {
                TileRotation::Ccw90
            };
            map.set_cell(
                TileCoord::new(x, y),
                TileCell::new(TileIndex::new(0))
                    .with_color(shade)
                    .with_rotation(rotation),
            );
        }
    }
    world.spawn((
        map,
        LightSurface2d {
            normal_map: Some(relief.into()),
            specular: Color::rgb(0.022, 0.028, 0.032),
            roughness: 0.68,
            ..Default::default()
        },
    ));
    for y in [-4.05, 4.05] {
        prop(world, [0.0, y], [16.0, 0.18], 0x273446, 1);
        prop(world, [0.0, y * 1.06], [16.0, 0.05], 0x172333, 1);
    }
    for x in [-7.65, 7.65] {
        prop(world, [x, 0.0], [0.15, 8.0], 0x1a2637, 1);
    }
    for index in 0..16 {
        let x = index as f32 * 0.36 - 6.75;
        prop(world, [x, -3.65], [0.17, 0.11], 0x8b6743, 1);
    }
    for index in 0..10 {
        let x = index as f32 * 0.36 + 3.25;
        prop(world, [x, -3.65], [0.17, 0.11], 0x38576d, 1);
    }
}

fn build_wall(world: &mut World) {
    let color = texture(world, 24, 72, |x, y| {
        let seam = x <= 2 || x >= 21 || y % 24 <= 1;
        if seam {
            [24, 29, 36, 255]
        } else {
            [69, 55, 46, 255]
        }
    });
    let normal = texture(world, 24, 72, |x, y| {
        let nx = ((x as f32 + 0.5) / 24.0 - 0.5) * 1.6;
        let ny = match y % 24 {
            2 => 0.55,
            23 => -0.55,
            _ => 0.0,
        };
        normal_pixel(Vec3::new(nx, ny, 0.85))
    });
    let size = Vec2::new(0.74, 2.85);
    world.spawn((
        Sprite::from_image(color, size)
            .with_alpha_mode(AlphaMode::Opaque)
            .with_layer(3),
        Transform::from_xy(-2.62, 0.2),
        LightOccluder2d::rect(size),
        LightOccluderOptions2d {
            self_shadow: SelfShadow2d::ExcludeOwner,
            trim_scale: 0.9,
            ..Default::default()
        },
        LightReceiver2d {
            height: 0.4,
            ..Default::default()
        },
        LightSurface2d {
            normal_map: Some(normal.into()),
            specular: Color::rgb(0.1, 0.076, 0.055),
            roughness: 0.36,
            ..Default::default()
        },
    ));
    for y in [-1.18, -0.24, 0.72, 1.57] {
        prop(world, [-2.62, y], [0.82, 0.065], 0x384453, 4);
        prop(world, [-2.89, y + 0.1], [0.06, 0.06], 0xbfb2a4, 4);
    }
}

fn build_bench(world: &mut World) {
    prop(world, [-4.86, -2.24], [3.38, 1.22], 0x25303c, 1);
    prop(world, [-4.86, -2.22], [3.24, 1.08], 0x4d5260, 2);
    prop(world, [-4.86, -2.81], [3.15, 0.07], 0x8e6647, 2);
    let (albedo, normal) = sphere_images(world);
    for (position, side, tint, roughness) in [
        (Vec2::new(-5.58, -2.16), 0.77, 0xb5bdc9, 0.28),
        (Vec2::new(-4.66, -2.18), 0.62, 0xb58d65, 0.39),
        (Vec2::new(-3.95, -2.33), 0.36, 0x99afb9, 0.47),
        (Vec2::new(4.94, -2.43), 0.95, 0x9283a9, 0.29),
    ] {
        world.spawn((
            Sprite::from_image(albedo, Vec2::splat(side))
                .with_tint(Color::from_hex(tint))
                .with_layer(4),
            Transform::from_translation(position.extend(0.0)),
            LightSurface2d {
                normal_map: Some(normal.into()),
                specular: Color::rgb(0.34, 0.31, 0.29),
                roughness,
                ..Default::default()
            },
        ));
    }
}

fn build_glass(world: &mut World) {
    let pattern = texture(world, 16, 48, |x, y| {
        if x == 0 || x == 15 || y == 0 || y == 47 || (x + y) % 18 == 0 || (x + 48 - y) % 18 == 0 {
            [28, 31, 37, 255]
        } else {
            let facet = ((x + y) / 9 + (x + 48 - y) / 9) % 3;
            let shade = [175, 220, 255][facet as usize];
            [shade, shade, shade, 220]
        }
    });
    let pane = Vec2::new(0.27, 0.95);
    for (y, tint) in [
        (-1.34, Color::rgb(0.93, 0.16, 0.40)),
        (-0.35, Color::rgb(0.29, 0.92, 0.58)),
        (0.64, Color::rgb(0.32, 0.32, 0.98)),
    ] {
        world.spawn((
            Sprite::from_image(pattern, pane)
                .with_tint(tint)
                .with_layer(3),
            Transform::from_xy(2.15, y),
            LightOccluder2d::rect(pane),
            LightOccluderOptions2d {
                self_shadow: SelfShadow2d::ExcludeOwner,
                ..Default::default()
            },
            LightTransmittance2d {
                opacity: 0.95,
                tint,
                reference_thickness: pane.x,
            },
            Emissive2d {
                color: tint,
                intensity: 0.33,
                ..Default::default()
            },
        ));
    }
    for y in [-1.84, -0.84, 0.15, 1.14] {
        prop(world, [2.15, y], [0.47, 0.08], 0x747b8b, 4);
    }
}

fn build_sign(world: &mut World) {
    prop(world, [5.0, 2.68], [3.12, 1.0], 0x283e56, 1);
    prop(world, [5.0, 2.68], [3.0, 0.88], 0x142436, 2);
    for x in [3.63, 6.37] {
        prop(world, [x, 2.68], [0.04, 0.54], 0x627a91, 3);
    }
    let glow = texture(world, 64, 32, |x, y| {
        let nx = ((x as f32 + 0.5) / 64.0 - 0.5) * 3.6;
        let ny = ((y as f32 + 0.5) / 32.0 - 0.5) * 3.6;
        let alpha = ((-nx * nx - ny * ny).exp() - 0.04).max(0.0);
        [255, 255, 255, (alpha * 255.0) as u8]
    });
    world.spawn((
        Sprite::from_image(glow, Vec2::new(4.4, 2.1))
            .with_tint(Color::BLACK)
            .with_layer(4)
            .with_alpha_mode(AlphaMode::Blend(BlendMode::Additive)),
        Transform::from_xy(5.0, 2.68),
        Emissive2d {
            color: Color::rgb(0.04, 0.48, 1.0),
            intensity: 0.28,
            ..Default::default()
        },
    ));
    // Seven-row glyphs for the station sign. Alpha leaves the enclosure and halo visible.
    let letters = [
        [30, 17, 17, 30, 16, 16, 16],
        [30, 17, 17, 30, 20, 18, 17],
        [31, 4, 4, 4, 4, 4, 31],
        [15, 16, 16, 14, 1, 1, 30],
        [17, 27, 21, 17, 17, 17, 17],
    ];
    let text = texture(world, 29, 7, |x, y| {
        let on = letters[x as usize / 6][y as usize] & (16 >> (x % 6)) != 0;
        [255, 255, 255, if on { 255 } else { 0 }]
    });
    let mut lettering = Sprite::from_image(text, Vec2::new(2.38, 0.56))
        .with_tint(Color::rgb(0.05, 0.15, 0.20))
        .with_layer(5);
    lettering.material.sampler = nara_render_2d::material::SamplerDescriptor::NEAREST_CLAMP;
    world.spawn((
        lettering,
        Transform::from_xy(5.0, 2.68),
        Unlit2d,
        Emissive2d {
            color: Color::rgb(0.15, 0.7, 1.0),
            intensity: 1.34,
            ..Default::default()
        },
    ));
}

fn install_lights(world: &mut World) -> Entity {
    let shutter = texture(world, 96, 96, |x, y| {
        let u = (x as f32 + 0.5) / 96.0 - 0.5;
        let v = (y as f32 + 0.5) / 96.0 - 0.5;
        let bars = ((u * 4.0 - v * 5.0) * TAU).cos();
        let aperture = (1.2 - Vec2::new(u, v).length() * 1.45).clamp(0.0, 1.0);
        let coverage = (0.35 + (bars + 0.35).clamp(0.0, 1.0) * 0.65) * aperture;
        [255, 226, 184, (coverage * 255.0) as u8]
    });
    world.spawn((
        PointLight2d {
            color: Color::rgb(1.0, 0.73, 0.48),
            intensity: 3.65,
            radius: 8.4,
        },
        LightShadow2d {
            casts_shadows: true,
            source_radius: 0.24,
        },
        LocalLightOptics2d {
            height: Some(3.1),
            falloff_exponent: 1.65,
            cookie: Some(shutter.into()),
            ..Default::default()
        },
        Transform::from_xy(-5.5, 1.85),
    ));
    world.spawn((
        PointLight2d {
            color: Color::rgb(1.0, 0.94, 0.92),
            intensity: 1.62,
            radius: 8.5,
        },
        LightShadow2d::default(),
        LocalLightOptics2d {
            height: Some(3.4),
            falloff_exponent: 1.15,
            ..Default::default()
        },
        Transform::from_xy(0.88, -0.46),
    ));
    world.spawn(DirectionalLight2d {
        color: Color::rgb(0.24, 0.41, 0.72),
        intensity: 0.12,
        casts_shadows: false,
        ..Default::default()
    });
    let power = prop(world, [-5.5, 1.85], [0.52, 0.36], 0x4b3b31, 5);
    world.entity_mut(power).insert(Emissive2d {
        color: Color::rgb(1.0, 0.44, 0.12),
        intensity: 1.7,
        ..Default::default()
    });
    for x in [-5.78, -5.22] {
        prop(world, [x, 1.85], [0.07, 0.47], 0x7d5840, 5);
    }
    world
        .spawn((
            PointLight2d {
                color: Color::rgb(0.14, 1.0, 0.23),
                intensity: 0.82,
                radius: 2.25,
            },
            LightInfluence2d {
                blend_mode: LightBlendMode2d::Subtract,
                order: 20,
                ..Default::default()
            },
            LocalLightOptics2d {
                falloff_exponent: 1.2,
                ..Default::default()
            },
            Transform::from_xy(5.1, -1.29),
        ))
        .id()
}

fn prop(world: &mut World, position: [f32; 2], size: [f32; 2], color: u32, layer: i32) -> Entity {
    world
        .spawn((
            Sprite::from_color(Vec2::from_array(size), Color::from_hex(color))
                .with_alpha_mode(AlphaMode::Opaque)
                .with_layer(layer),
            Transform::from_translation(Vec2::from_array(position).extend(0.0)),
        ))
        .id()
}

fn texture(
    world: &mut World,
    width: u32,
    height: u32,
    pixel: impl Fn(u32, u32) -> [u8; 4],
) -> Handle<ImageAsset> {
    let pixels = (0..height)
        .flat_map(|y| (0..width).map(move |x| (x, y)))
        .map(|(x, y)| pixel(x, y));
    image_asset(world, width, height, pixels)
}
