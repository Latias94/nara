//! Geometry and placement for the Wave 2C LOD props and Wave 3 material exhibits.

use std::{error::Error, f32::consts::FRAC_PI_2, sync::Arc};

use nara::{
    asset::{
        add_asset,
        model::{AlphaMode, MeshAsset, MeshAssetError, MeshAttributes},
    },
    prelude::*,
    render3d::{LodSettings3d, ShadowLodPolicy, geometry},
};

use crate::materials::{CONTAINMENT_CUTOFF, FoundryMaterials, HARMONIC_CHANNELS};

pub const REACTOR_CENTER: Vec3 = Vec3::new(0.0, 2.22, 0.0);

#[derive(Component)]
pub struct ReactorCore;

pub fn spawn_material_exhibits(
    world: &mut World,
    materials: FoundryMaterials,
    chassis: &StandardMaterial,
) -> Result<(), Box<dyn Error>> {
    let FoundryMaterials {
        reactor,
        containment,
        prism,
        diagnostic,
        harmonics,
    } = materials;
    world.spawn((
        Name::new("HeroReactorCore"),
        Mesh3d::from_mesh(geometry::sphere(1.13, 80, 48)?),
        StandardMaterial::from_color(Color::rgb(0.12, 0.24, 0.32))
            .metallic(0.78)
            .roughness(0.25),
        reactor,
        ReactorCore,
        Outline3d::VISIBLE,
        Transform3d::from_translation(REACTOR_CENTER),
    ));

    let guard = StandardMaterial::from_color(Color::rgb(0.055, 0.29, 0.34))
        .metallic(0.58)
        .roughness(0.36)
        .alpha_mode(AlphaMode::Mask {
            cutoff: CONTAINMENT_CUTOFF,
        })
        .double_sided(true);
    for (name, start, end) in [
        ("ContainmentShroudWest", 2.22, 3.54),
        ("ContainmentShroudEast", -0.40, 0.92),
    ] {
        world.spawn((
            Name::new(name),
            Mesh3d::from_mesh(containment_mesh(start, end)?),
            guard.clone(),
            containment.clone(),
            Outline3d::VISIBLE,
            Transform3d::from_translation(REACTOR_CENTER),
        ));
    }

    let lens_position = Vec3::new(-3.24, 1.28, -2.75);
    world.spawn((
        Name::new("OpaquePlasmaPrism"),
        Mesh3d::from_mesh(prism_mesh()?),
        StandardMaterial::from_color(Color::rgb(0.12, 0.34, 0.56))
            .metallic(0.21)
            .roughness(0.15),
        prism,
        NotShadowCaster,
        Transform3d::from_translation(lens_position)
            .with_rotation(Quat::from_rotation_y(-0.46))
            .with_scale(Vec3::splat(0.84)),
    ));
    world.spawn((
        Name::new("PrismSocket"),
        Mesh3d::from_mesh(geometry::cylinder(0.60, 0.45, 8)?),
        chassis.clone(),
        Transform3d::from_translation(Vec3::new(lens_position.x, 0.225, lens_position.z)),
    ));

    let diagnostic_size = Vec2::new(3.05, 1.78);
    let diagnostic_mount = Transform3d::from_translation(Vec3::new(-4.18, 1.67, -0.67))
        .with_rotation(Quat::from_rotation_y(0.21));
    world.spawn((
        Name::new("ArrayDiagnosticDisplay"),
        Mesh3d::from_mesh(geometry::quad(diagnostic_size)?),
        StandardMaterial::from_color(Color::rgb(0.012, 0.019, 0.028))
            .metallic(0.28)
            .roughness(0.44),
        diagnostic,
        NotShadowCaster,
        diagnostic_mount,
    ));
    world.spawn((
        Name::new("ArrayDiagnosticHousing"),
        Mesh3d::from_mesh(geometry::cuboid(
            (diagnostic_size + Vec2::splat(0.15)).extend(0.20),
        )?),
        chassis.clone(),
        Transform3d {
            translation: diagnostic_mount.translation - diagnostic_mount.rotation * Vec3::Z * 0.13,
            ..diagnostic_mount
        },
    ));

    let meter = Transform3d::from_translation(Vec3::new(5.28, 1.36, 0.96))
        .with_rotation(Quat::from_rotation_y(-0.22));
    world.spawn((
        Name::new("StorageHarmonicColumns"),
        Mesh3d::from_mesh(harmonic_columns()?),
        StandardMaterial::matte(Color::rgb(0.022, 0.032, 0.067), 0.60),
        harmonics,
        NotShadowCaster,
        meter,
    ));
    world.spawn((
        Name::new("HarmonicRail"),
        Mesh3d::from_mesh(geometry::cuboid(Vec3::new(2.32, 0.26, 0.50))?),
        chassis.clone(),
        Transform3d {
            translation: meter.translation - Vec3::Y * 0.86,
            ..meter
        },
    ));
    let foot = geometry::cuboid(Vec3::new(0.28, 0.40, 0.48))?;
    for x in [-0.83, 0.83] {
        world.spawn((
            Name::new("HarmonicRailFoot"),
            Mesh3d::from_mesh(foot.clone()),
            chassis.clone(),
            Transform3d {
                translation: meter.translation + meter.rotation * Vec3::new(x, -1.16, 0.0),
                ..meter
            },
        ));
    }
    Ok(())
}

pub fn spawn_lod_beacons(
    world: &mut World,
    chassis: &StandardMaterial,
) -> Result<(), Box<dyn Error>> {
    let high = beacon_high()?;
    let middle = beacon_mid()?;
    let far = geometry::cuboid(Vec3::new(0.47, 1.04, 0.47))?;
    let levels = [
        (
            7.62,
            high,
            Color::rgb(0.14, 0.66, 0.73),
            Vec3::new(0.02, 0.36, 0.53),
        ),
        (
            12.65,
            middle,
            Color::rgb(0.70, 0.40, 0.12),
            Vec3::new(0.48, 0.17, 0.025),
        ),
        (
            f32::INFINITY,
            far.clone(),
            Color::rgb(0.34, 0.25, 0.64),
            Vec3::new(0.18, 0.09, 0.43),
        ),
    ]
    .into_iter()
    .map(|(max_distance, mesh, color, emissive)| {
        Ok::<_, Box<dyn Error>>(LodLevel3dHandles {
            max_distance,
            mesh: add_asset(world, (*mesh).clone())?.into(),
            material: Some(
                StandardMaterial::from_color(color)
                    .metallic(0.61)
                    .roughness(0.34)
                    .emissive(emissive)
                    .0,
            ),
        })
    })
    .collect::<Result<Vec<_>, _>>()?;

    let socket = geometry::cylinder(0.51, 0.78, 10)?;
    let stem = geometry::cylinder(0.21, 0.44, 10)?;
    for (name, position) in [
        ("InspectionBeaconA", Vec3::new(2.95, 1.52, 0.22)),
        ("InspectionBeaconB", Vec3::new(5.15, 1.52, -2.05)),
    ] {
        world.spawn((
            Name::new(name),
            Mesh3d::from_mesh(far.clone()),
            chassis.clone(),
            LodGroup3d {
                hysteresis: 0.15,
                ..Default::default()
            },
            LodGroup3dHandles(levels.clone()),
            LodSettings3d {
                transition_width: 0.85,
                shadow_lod: ShadowLodPolicy::HighestDetail,
            },
            Transform3d::from_translation(position).with_rotation(Quat::from_rotation_y(0.27)),
        ));
        world.spawn((
            Name::new("BeaconSocket"),
            Mesh3d::from_mesh(socket.clone()),
            chassis.clone(),
            Transform3d::from_translation(Vec3::new(position.x, 0.39, position.z)),
        ));
        world.spawn((
            Name::new("BeaconStem"),
            Mesh3d::from_mesh(stem.clone()),
            chassis.clone(),
            Transform3d::from_translation(Vec3::new(position.x, 0.95, position.z)),
        ));
    }
    Ok(())
}

fn containment_mesh(start: f32, end: f32) -> Result<Arc<MeshAsset>, MeshAssetError> {
    const SEGMENTS: u32 = 24;
    let mut geometry = MeshParts::default();
    for i in 0..=SEGMENTS {
        let u = i as f32 / SEGMENTS as f32;
        let (s, c) = (start + (end - start) * u).sin_cos();
        let n = Vec3::new(c, 0.0, s);
        for (height, v) in [(1.02, 0.0), (-1.02, 1.0)] {
            geometry.positions.push(n * 1.83 + Vec3::Y * height);
            geometry.normals.push(n);
            geometry.uvs.push(Vec2::new(u, v));
        }
        if i != SEGMENTS {
            let base = i * 2;
            geometry
                .indices
                .extend([base, base + 2, base + 3, base, base + 3, base + 1]);
        }
    }
    Ok(Arc::new(geometry.finish(None)?))
}

fn prism_mesh() -> Result<Arc<MeshAsset>, MeshAssetError> {
    let profile = [
        (-0.64, 0.18),
        (-0.43, 0.36),
        (0.43, 0.36),
        (0.64, 0.18),
        (0.64, -0.18),
        (0.43, -0.36),
        (-0.43, -0.36),
        (-0.64, -0.18),
    ];
    cut_prism(
        &profile,
        [(-1.16, 0.42), (-0.75, 1.0), (0.76, 1.0), (1.24, 0.16)],
        0.10,
    )
}

pub fn crystal_mesh() -> Result<Arc<MeshAsset>, MeshAssetError> {
    let profile = [
        (-0.66, 0.20),
        (-0.42, 0.46),
        (0.32, 0.49),
        (0.67, 0.26),
        (0.61, -0.23),
        (0.35, -0.48),
        (-0.38, -0.42),
        (-0.66, -0.20),
    ];
    cut_prism(
        &profile,
        [(-1.05, 0.28), (-0.60, 1.0), (0.64, 0.94), (1.12, 0.34)],
        0.19,
    )
}

fn cut_prism(
    profile: &[(f32, f32)],
    rings: [(f32, f32); 4],
    lean: f32,
) -> Result<Arc<MeshAsset>, MeshAssetError> {
    let position = |(y, scale): (f32, f32), side: usize| {
        let (x, z) = profile[side % profile.len()];
        Vec3::new(scale * x + y * lean, y, scale * z)
    };
    let mut mesh = MeshParts::default();
    for ring in rings.windows(2) {
        for side in 0..profile.len() {
            let corners = [
                position(ring[0], side),
                position(ring[0], side + 1),
                position(ring[1], side + 1),
                position(ring[1], side),
            ];
            let normal = (corners[1] - corners[0])
                .cross(corners[3] - corners[0])
                .normalize();
            let base = mesh.positions.len() as u32;
            mesh.positions.extend(corners);
            mesh.normals.extend([normal; 4]);
            mesh.uvs
                .extend([Vec2::new(0.0, 1.0), Vec2::ONE, Vec2::X, Vec2::ZERO]);
            mesh.indices
                .extend([base, base + 1, base + 2, base, base + 2, base + 3]);
        }
    }
    for (ring, normal) in [(rings[0], Vec3::NEG_Y), (rings[3], Vec3::Y)] {
        let base = mesh.positions.len() as u32;
        for side in 0..profile.len() {
            mesh.positions.push(position(ring, side));
            mesh.normals.push(normal);
            mesh.uvs.push(Vec2::splat(0.5));
        }
        for corner in 1..profile.len() as u32 - 1 {
            let a = base + corner;
            let b = a + 1;
            mesh.indices.extend(if normal.y > 0.0 {
                [base, a, b]
            } else {
                [base, b, a]
            });
        }
    }
    Ok(Arc::new(mesh.finish(None)?))
}

fn harmonic_columns() -> Result<Arc<MeshAsset>, Box<dyn Error>> {
    const HEIGHT: f32 = 1.49;
    let mut mesh = MeshParts::default();
    let bar = geometry::cuboid(Vec3::new(0.15, HEIGHT, 0.21))?;
    let mut channel_uvs = Vec::new();
    for channel in 0..HARMONIC_CHANNELS {
        let x = (channel as f32 - (HARMONIC_CHANNELS - 1) as f32 * 0.5) * 0.178;
        mesh.append(&bar, Quat::IDENTITY, Vec3::X * x);
        channel_uvs.extend(
            bar.positions()
                .iter()
                .map(|p| Vec2::new(channel as f32, p.y / HEIGHT + 0.5)),
        );
    }
    Ok(Arc::new(mesh.finish(Some(channel_uvs))?))
}

fn beacon_high() -> Result<Arc<MeshAsset>, Box<dyn Error>> {
    let mut mesh = MeshParts::default();
    let core = geometry::icosphere(0.43, 3)?;
    let halo = geometry::torus(0.54, 0.043, 48, 10)?;
    mesh.append(&core, Quat::IDENTITY, Vec3::ZERO);
    for rotation in [Quat::from_rotation_x(0.42), Quat::from_rotation_z(1.02)] {
        mesh.append(&halo, rotation, Vec3::ZERO);
    }
    Ok(Arc::new(mesh.finish(None)?))
}

fn beacon_mid() -> Result<Arc<MeshAsset>, Box<dyn Error>> {
    let mut mesh = MeshParts::default();
    let tip = geometry::cone(0.48, 0.52, 4)?;
    let collar = geometry::cylinder(0.40, 0.11, 8)?;
    let yaw = Quat::from_rotation_y(FRAC_PI_2 * 0.5);
    mesh.append(&tip, yaw, Vec3::Y * 0.316);
    mesh.append(
        &tip,
        yaw * Quat::from_rotation_x(std::f32::consts::PI),
        Vec3::NEG_Y * 0.316,
    );
    mesh.append(&collar, Quat::IDENTITY, Vec3::ZERO);
    Ok(Arc::new(mesh.finish(None)?))
}

#[derive(Default)]
struct MeshParts {
    positions: Vec<Vec3>,
    indices: Vec<u32>,
    normals: Vec<Vec3>,
    uvs: Vec<Vec2>,
}

impl MeshParts {
    fn append(&mut self, mesh: &MeshAsset, rotation: Quat, offset: Vec3) {
        let base = self.positions.len() as u32;
        let attributes = mesh.attributes();
        let normals = attributes
            .normals
            .as_ref()
            .expect("procedural primitive normals");
        let uvs = attributes
            .tex_coords_0
            .as_ref()
            .expect("procedural primitive UVs");
        self.positions
            .extend(mesh.positions().iter().map(|&p| rotation * p + offset));
        self.normals.extend(normals.iter().map(|&n| rotation * n));
        self.uvs.extend_from_slice(uvs);
        self.indices.extend(mesh.indices().iter().map(|i| base + i));
    }

    fn finish(self, tex_coords_1: Option<Vec<Vec2>>) -> Result<MeshAsset, MeshAssetError> {
        MeshAsset::new(
            self.positions,
            self.indices,
            MeshAttributes {
                normals: Some(self.normals),
                tex_coords_0: Some(self.uvs),
                tex_coords_1,
                ..Default::default()
            },
        )
    }
}
