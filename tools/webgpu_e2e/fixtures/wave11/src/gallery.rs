use std::{error::Error, f32::consts::TAU, sync::Arc};

use nara::{
    asset::{
        add_asset,
        model::{Material3dAsset, Material3dDescriptor, MeshAsset, MeshAttributes},
    },
    prelude::*,
    render3d::{GpuDrivenConfig, GpuDrivenMode, geometry},
    world3d::{FogGridDimensions, FogVolumeShape3d},
};

const ORIGIN_X: f32 = 10_000.0;
const INSTANCE_COUNT: u32 = 24;

#[derive(Resource)]
pub(super) struct Gallery {
    pub crystal: Entity,
    pub spinner: Entity,
    pub refracting: StandardMaterial,
    pub neutral: StandardMaterial,
}

pub(super) fn populate(world: &mut World) -> Result<(), Box<dyn Error>> {
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::CpuDirect));
    world.insert_resource(FloatingOriginSettings3d {
        enabled: false,
        axis_mask: [true, false, false],
        ..Default::default()
    });
    world.insert_resource(ShadowConfig3d {
        shadow_distance: 35.0,
        cascade_resolution: 512,
        local_shadow_budget: 6,
        local_shadow_resolution: 128,
        ..Default::default()
    });
    let origin = Vec3::X * ORIGIN_X;
    let root = world.spawn(Transform::from_translation(origin)).id();
    world.spawn((
        Camera::pbr_3d()
            .with_normalized_viewport(
                NormalizedViewport::from_edges(0.0, 0.0, 0.75, 1.0)
                    .ok_or("invalid gallery viewport")?,
            )
            .with_clear_color(Color::rgb(0.008, 0.016, 0.034))
            .try_with_projection(CameraProjection::Perspective {
                fov_y: 42.0_f32.to_radians(),
                near: 0.1,
                far: None,
            })?,
        Transform::from_translation(origin + Vec3::new(0.0, 3.4, 11.5))
            .try_looking_at(origin + Vec3::new(0.0, 2.25, 0.0), Vec3::Y)
            .ok_or("invalid gallery camera")?,
        FloatingOrigin3d,
        MotionVectors3d { enabled: true },
        TemporalJitter3d::default(),
        TaaSettings::default(),
        SsrSettings {
            intensity: 1.25,
            max_distance: 24.0,
            ..Default::default()
        },
    ));

    lights_and_fog(world, root)?;
    let spinner = stage(world, root)?;
    let glass = Material3dDescriptor {
        base_color: Color::rgb(0.94, 1.0, 0.98),
        transmission_factor: 1.0,
        thickness_factor: 1.25,
        roughness: 0.07,
        attenuation_color: nara::core::LinearRgb::new(0.72, 0.94, 0.96),
        attenuation_distance: 4.5,
        ..Default::default()
    };
    let neutral = material(Material3dDescriptor {
        ior: 1.0,
        ..glass.clone()
    })?;
    let refracting = material(Material3dDescriptor { ior: 1.55, ..glass })?;
    let crystal = world
        .spawn((
            Mesh3d::from_mesh(crystal_mesh()?),
            refracting.clone(),
            Transform::from_xyz(0.0, 2.55, 0.65).with_rotation(Quat::from_rotation_y(0.21)),
            ChildOf(root),
        ))
        .id();
    world.insert_resource(Gallery {
        crystal,
        spinner,
        refracting,
        neutral,
    });
    Ok(())
}

fn material(desc: Material3dDescriptor) -> Result<StandardMaterial, Box<dyn Error>> {
    Ok(StandardMaterial::from_asset(Arc::new(
        Material3dAsset::new(desc)?,
    )))
}

fn stage(world: &mut World, root: Entity) -> Result<Entity, Box<dyn Error>> {
    let block = geometry::cuboid(Vec3::ONE)?;
    let slate = StandardMaterial::matte(Color::rgb(0.045, 0.077, 0.12), 0.49);
    let metal = material(Material3dDescriptor {
        base_color: Color::rgb(0.28, 0.36, 0.43),
        metallic: 0.87,
        roughness: 0.19,
        ..Default::default()
    })?;
    let cyan = StandardMaterial::unlit(Color::rgb(0.06, 1.25, 1.38));
    let amber = StandardMaterial::unlit(Color::rgb(1.9, 0.49, 0.075));
    let pearl = StandardMaterial::unlit(Color::rgb(0.58, 0.84, 1.0));
    let mut cube = |mat: &StandardMaterial, position: Vec3, scale: Vec3| {
        world.spawn((
            Mesh3d::from_mesh(Arc::clone(&block)),
            mat.clone(),
            Transform {
                scale,
                ..Transform::from_translation(position)
            },
            ChildOf(root),
        ));
    };
    cube(
        &metal,
        Vec3::new(0.0, -0.24, -3.5),
        Vec3::new(32.0, 0.44, 36.0),
    );
    cube(&slate, Vec3::new(0.0, 4.0, -6.6), Vec3::new(21.0, 8.4, 0.6));
    for side in [-1.0, 1.0] {
        cube(
            &slate,
            Vec3::new(side * 7.0, 2.45, -4.8),
            Vec3::new(1.5, 4.9, 2.0),
        );
        cube(
            &pearl,
            Vec3::new(side * 6.6, 2.5, -3.78),
            Vec3::new(0.055, 4.2, 0.05),
        );
        cube(
            &cyan,
            Vec3::new(side * 3.75, 0.02, 0.0),
            Vec3::new(0.055, 0.04, 12.0),
        );
    }
    for stripe in -8_i32..=8 {
        let x = stripe as f32 * 0.51;
        let (mat, height) = if stripe.rem_euclid(3) == 0 {
            (&amber, 4.8)
        } else {
            (&cyan, 3.55)
        };
        cube(
            mat,
            Vec3::new(x, 2.65, -5.91),
            Vec3::new(0.19, height, 0.18),
        );
    }
    for (radius, y, thick, mat) in [
        (1.81, 0.17, 0.34, &slate),
        (1.63, 0.39, 0.055, &cyan),
        (1.55, 0.51, 0.20, &metal),
    ] {
        world.spawn((
            Mesh3d::from_mesh(geometry::cylinder(radius, thick, 32)?),
            mat.clone(),
            Transform::from_xyz(0.0, y, 0.65),
            ChildOf(root),
        ));
    }
    let mesh = add_asset(world, (*geometry::cylinder(0.19, 1.0, 6)?).clone())?;
    let instanced_material = add_asset(
        world,
        metal
            .0
            .inline_asset()
            .ok_or("missing metal material")?
            .as_ref()
            .clone(),
    )?;
    let instances = (0..INSTANCE_COUNT).map(|index| {
        let row = index / 8;
        let column = index % 8;
        let sign = if column < 4 { -1.0 } else { 1.0 };
        let x = sign * (2.58 + (column % 4) as f32 * 0.71);
        let height = 0.54 + (index % 5) as f32 * 0.22;
        MultiMesh3dInstance {
            transform: Transform {
                translation: Vec3::new(x, height * 0.5, 4.0 - 2.8 * row as f32),
                rotation: Quat::from_rotation_y(index as f32 * 0.23),
                scale: Vec3::new(1.0, height, 1.0),
            }
            .affine(),
            color: if sign > 0.0 {
                [0.52, 0.86, 1.0, 1.0]
            } else {
                [1.0, 0.72, 0.44, 1.0]
            }
            .into(),
            ..Default::default()
        }
    });
    let mut pillars = MultiMesh3d::new(
        mesh,
        MultiMesh3dInstances::new(instances.collect::<Vec<_>>())?,
    );
    pillars.material = Some(nara::asset::AssetSlot::handle(instanced_material));
    world.spawn((pillars, Transform::IDENTITY, ChildOf(root)));
    Ok(world
        .spawn((
            Mesh3d::from_mesh(block),
            amber,
            Transform {
                scale: Vec3::new(0.10, 0.88, 0.11),
                ..Transform::from_xyz(3.08, 2.0, 0.8)
            },
            ChildOf(root),
        ))
        .id())
}

fn lights_and_fog(world: &mut World, root: Entity) -> Result<(), Box<dyn Error>> {
    let cookie = ImageAsset::new(
        ImageExtent::new(16, 16),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        (0..16)
            .flat_map(|row| {
                (0..16).flat_map(move |column| {
                    if (row + column) % 8 < 4 {
                        [107, 207, 255, 255]
                    } else {
                        [237, 173, 98, 255]
                    }
                })
            })
            .collect(),
    )?;
    world.spawn((
        DirectionalLight {
            intensity: 2.7,
            shadows_enabled: true,
            ..Default::default()
        },
        LightCookie3d {
            directional_tile_size: Vec2::splat(9.0),
            intensity: 0.8,
            ..LightCookie3d::from_image(cookie)
        },
        Transform::from_translation(Vec3::new(-4.0, 7.0, 3.0))
            .try_looking_at(Vec3::ZERO, Vec3::Y)
            .ok_or("invalid sun pose")?,
        ChildOf(root),
    ));
    world.spawn(AmbientLight {
        color: Color::rgb(0.43, 0.62, 0.86),
        intensity: 0.45,
    });
    world.spawn((
        PointLight {
            color: Color::rgb(0.1, 0.63, 1.0),
            intensity: 72.0,
            range: 11.0,
            shadows_enabled: true,
        },
        Transform::from_xyz(-3.4, 2.2, -2.0),
        ChildOf(root),
    ));
    world.spawn((
        AreaLight3d {
            color: Color::rgb(1.0, 0.52, 0.18),
            intensity: 6.0,
            width: 3.8,
            height: 2.2,
            range: 13.0,
            ..Default::default()
        },
        Transform::from_translation(Vec3::new(4.2, 4.2, 1.0))
            .try_looking_at(Vec3::new(0.0, 1.0, 0.65), Vec3::Y)
            .ok_or("invalid area light pose")?,
        ChildOf(root),
    ));
    world.spawn(VolumetricFog3d {
        base_density: 0.045,
        height_falloff: 0.38,
        base_height: 1.0,
        max_distance: 31.0,
        sky_coupling: 0.0,
        grid_dimensions: FogGridDimensions([64, 48, 48]),
        ..Default::default()
    });
    world.spawn((
        FogVolume3d {
            shape: FogVolumeShape3d::Ellipsoid,
            half_extents: Vec3::new(3.1, 1.3, 3.25),
            density: 0.26,
            albedo: nara::core::LinearRgb::new(0.45, 0.76, 1.0),
            edge_falloff: 0.78,
            ..Default::default()
        },
        Transform::from_xyz(-2.25, 0.7, -1.1),
        ChildOf(root),
    ));
    Ok(())
}

fn crystal_mesh() -> Result<Arc<MeshAsset>, Box<dyn Error>> {
    let mut positions = Vec::new();
    let mut normals = Vec::new();
    let mut face = |[first, second, third]: [Vec3; 3]| {
        positions.extend([first, second, third]);
        normals.extend([(second - first).cross(third - first).normalize(); 3]);
    };
    let rim = |index: u32, height: f32| {
        let (sin, cos) = (index as f32 / 8.0 * TAU).sin_cos();
        Vec3::new(cos * 1.17, height, sin * 1.17)
    };
    for index in 0..8 {
        let next = (index + 1) % 8;
        let [lower, upper, lower_next, upper_next] = [
            rim(index, -0.58),
            rim(index, 0.62),
            rim(next, -0.58),
            rim(next, 0.62),
        ];
        face([lower, upper, upper_next]);
        face([lower, upper_next, lower_next]);
        face([upper, Vec3::Y * 2.0, upper_next]);
        face([lower, lower_next, Vec3::NEG_Y * 1.78]);
    }
    let indices = (0..positions.len() as u32).collect();
    Ok(Arc::new(MeshAsset::new(
        positions,
        indices,
        MeshAttributes {
            normals: Some(normals),
            ..Default::default()
        },
    )?))
}
