//! Native PBR specimens and lighting for the main foundry gallery.

use std::{error::Error, sync::Arc};

use nara::{
    asset::{
        add_asset,
        image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
        model::{Material3dAsset, Material3dDescriptor},
    },
    core::{Affine3A, Vec4},
    prelude::*,
    render3d::geometry,
    world3d::{FogGridDimensions, FogVolumeShape3d},
};

use crate::exhibits::crystal_mesh;

pub struct Gallery {
    pub camera: Entity,
    pub crystal: Entity,
    pub floor: Entity,
    pub atmosphere: Entity,
    pub shaft: Entity,
    pub gobo: Entity,
    pub softbox: Entity,
}

pub fn material(descriptor: Material3dDescriptor) -> Result<StandardMaterial, Box<dyn Error>> {
    Ok(StandardMaterial::from_asset(Arc::new(
        Material3dAsset::new(descriptor)?,
    )))
}

pub fn jade() -> Result<StandardMaterial, Box<dyn Error>> {
    material(Material3dDescriptor {
        base_color: Color::rgb(0.065, 0.29, 0.17),
        roughness: 0.26,
        subsurface_factor: 0.92,
        subsurface_color: nara::core::LinearRgb::new(0.25, 0.91, 0.44),
        subsurface_radius: 0.48,
        ..Default::default()
    })
}

pub fn brushed_copper() -> Result<StandardMaterial, Box<dyn Error>> {
    material(Material3dDescriptor {
        base_color: Color::rgb(0.76, 0.45, 0.23),
        metallic: 1.0,
        roughness: 0.28,
        anisotropy_strength: 0.86,
        anisotropy_rotation: 0.21,
        ..Default::default()
    })
}

pub fn spawn(
    world: &mut World,
    camera: Entity,
    atmosphere_layers: RenderLayers,
    chassis: &StandardMaterial,
) -> Result<Gallery, Box<dyn Error>> {
    // Render3dPlugin provides SsrPass. Only the main camera needs reflectance attachments.
    world.entity_mut(camera).insert(SsrSettings {
        enabled: true,
        max_steps: 80,
        thickness: 0.16,
        max_distance: 16.0,
        roughness_cutoff: 0.46,
        intensity: 1.12,
    });
    let floor = spawn_floor(world)?;
    let crystal = spawn_crystal(world, chassis)?;
    let atmosphere = world
        .spawn((
            Name::new("Gallery air"),
            VolumetricFog3d {
                base_density: 0.007,
                base_height: 1.3,
                height_falloff: 0.32,
                albedo: nara::core::LinearRgb::new(0.70, 0.79, 0.88),
                ambient_inscatter: nara::core::LinearRgb::splat(0.014),
                anisotropy: 0.35,
                max_distance: 25.0,
                grid_dimensions: FogGridDimensions([128, 72, 64]),
                ..Default::default()
            },
            atmosphere_layers,
        ))
        .id();

    let lamp = Vec3::new(-5.05, 5.8, 0.70);
    let landing = Vec3::new(-1.45, 0.0, 2.95);
    let gobo_pose = Transform3d::from_translation(lamp)
        .try_looking_at(landing, Vec3::Y)
        .ok_or("invalid gobo pose")?;
    let shaft = world
        .spawn((
            Name::new("Light shaft through west clerestory"),
            FogVolume3d {
                shape: FogVolumeShape3d::Ellipsoid,
                half_extents: Vec3::new(1.28, 1.05, 3.40),
                density: 0.09,
                albedo: nara::core::LinearRgb::new(0.93, 0.96, 1.0),
                edge_falloff: 0.70,
                anisotropy_override: Some(0.35),
                ..Default::default()
            },
            atmosphere_layers,
            Transform3d::from_translation(lamp.lerp(landing, 0.49))
                .with_rotation(gobo_pose.rotation),
        ))
        .id();
    let gobo = world
        .spawn((
            Name::new("West clerestory gobo"),
            SpotLight {
                color: Color::rgb(1.0, 0.91, 0.74),
                intensity: 310.0,
                range: 14.0,
                inner_angle: 0.27,
                outer_angle: 0.36,
                shadows_enabled: false,
            },
            LightCookie3d::from_image(clerestory_cookie()?),
            gobo_pose,
        ))
        .id();
    let softbox = Transform3d::from_translation(Vec3::new(3.75, 4.25, 4.7))
        .try_looking_at(Vec3::new(2.65, 0.85, 2.65), Vec3::Y)
        .ok_or("invalid studio light pose")?;
    let softbox = world
        .spawn((
            Name::new("Rectangular specimen softbox"),
            AreaLight3d {
                color: Color::rgb(1.0, 0.81, 0.62),
                intensity: 4.8,
                range: 8.0,
                width: 2.8,
                height: 0.85,
                ..Default::default()
            },
            softbox,
        ))
        .id();
    Ok(Gallery {
        camera,
        crystal,
        floor,
        atmosphere,
        shaft,
        gobo,
        softbox,
    })
}

fn spawn_floor(world: &mut World) -> Result<Entity, Box<dyn Error>> {
    let pitch = Vec2::new(1.30, 1.23);
    let mesh = geometry::cuboid(Vec3::new(pitch.x - 0.028, 0.06, pitch.y - 0.028))?;
    let handle = add_asset(world, (*mesh).clone())?;
    let mut rng = DeterministicRng::from_seed(18);
    let mut tiles = Vec::new();
    for row in 0..16 {
        for column in 0..12 {
            let tint = rng.range_f32(0.83, 1.0);
            let column_x = (column as f32 - 5.5) * pitch.x;
            let row_z = row as f32 * pitch.y - 6.72;
            tiles.push(MultiMesh3dInstance {
                transform: Affine3A::from_translation(Vec3::new(column_x, -0.030, row_z)),
                color: Vec4::new(tint, tint, tint, 1.0),
                ..Default::default()
            });
        }
    }
    Ok(world
        .spawn((
            Name::new("Polished obsidian gallery tiles"),
            MultiMesh3d::new(handle, MultiMesh3dInstances::new(tiles)?),
            NotShadowCaster,
            StandardMaterial::matte(Color::rgb(0.045, 0.055, 0.069), 0.17).metallic(0.48),
        ))
        .id())
}

fn spawn_crystal(world: &mut World, chassis: &StandardMaterial) -> Result<Entity, Box<dyn Error>> {
    let center = Vec3::new(1.12, 1.50, 3.25);
    let emerald = material(Material3dDescriptor {
        base_color: Color::WHITE,
        roughness: 0.075,
        transmission_factor: 0.98,
        ior: 1.51,
        thickness_factor: 0.87,
        attenuation_color: nara::core::LinearRgb::new(0.36, 0.89, 0.64),
        attenuation_distance: 1.15,
        ..Default::default()
    })?;
    let crystal = world
        .spawn((
            Name::new("Emerald transmission specimen"),
            Mesh3d::from_mesh(crystal_mesh()?),
            emerald,
            Transform3d::from_translation(center)
                .with_rotation(Quat::from_rotation_y(-0.46))
                .with_scale(Vec3::new(1.01, 0.95, 0.85)),
        ))
        .id();
    for (radius, thickness, height, finish) in [
        (0.87, 0.34, 0.17, chassis.clone()),
        (0.80, 0.06, 0.37, brushed_copper()?),
        (0.73, 0.10, 0.45, chassis.clone()),
    ] {
        world.spawn((
            Name::new("Crystal plinth"),
            Mesh3d::from_mesh(geometry::cylinder(radius, thickness, 32)?),
            finish,
            Transform3d::from_xyz(center.x, height, center.z),
        ));
    }

    // Narrow opaque amber strips give each facet a readable reference behind the specimen.
    let bar = geometry::cuboid(Vec3::new(0.050, 1.0, 0.052))?;
    let copper_glow = StandardMaterial::from_color(Color::rgb(0.64, 0.30, 0.092))
        .emissive(Vec3::new(1.42, 0.62, 0.18));
    for (offset, height) in [
        (-0.47, 1.27),
        (-0.22, 1.65),
        (0.07, 2.05),
        (0.38, 1.73),
        (0.59, 1.38),
    ] {
        world.spawn((
            Name::new("Crystal backlight fin"),
            Mesh3d::from_mesh(bar.clone()),
            copper_glow.clone(),
            NotShadowCaster,
            Transform3d::from_xyz(center.x + offset, 0.48 + height * 0.5, center.z - 0.58)
                .with_scale(Vec3::new(1.0, height, 1.0)),
        ));
    }
    Ok(crystal)
}

fn clerestory_cookie() -> Result<ImageAsset, Box<dyn Error>> {
    const SIDE: u32 = 96;
    let mut pixels = Vec::with_capacity((SIDE * SIDE * 4) as usize);
    for row in 0..SIDE {
        for column in 0..SIDE {
            let uv = (Vec2::new(column as f32, row as f32) + Vec2::splat(0.5)) / SIDE as f32;
            let point = uv * 2.0 - Vec2::ONE;
            let arched_top = Vec2::new(point.x, (point.y + 0.22).min(0.0)).length();
            let frame = ((0.78 - arched_top).min(0.79 - point.y) / 0.045).clamp(0.0, 1.0);
            let mullion = ((point.x * 2.8 + 0.5).rem_euclid(1.0) - 0.5).abs();
            let panes = ((mullion - 0.074) / 0.048).clamp(0.0, 1.0);
            let rail = (((point.y - 0.15).abs() - 0.035) / 0.048).clamp(0.0, 1.0);
            let luma = (255.0 * frame * panes * rail).round() as u8;
            pixels.extend([luma, luma, luma, 255]);
        }
    }
    Ok(ImageAsset::new(
        ImageExtent::new(SIDE, SIDE),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        pixels,
    )?)
}
