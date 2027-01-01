//! Lighthouse, landing, mooring post and instanced basalt along the shore.

use nara::prelude::*;
use std::f32::consts::TAU;

use crate::DemoResult;

use super::parts::{Primitives, matte, part, rod};
use super::{
    lighting::{Lamp, lantern},
    terrain::LIGHTHOUSE,
};

pub(super) fn spawn_lighthouse(
    world: &mut World,
    field: &Heightfield3dAsset,
    props: &Primitives,
) -> DemoResult {
    let peak = field
        .sample_height(LIGHTHOUSE.x, LIGHTHOUSE.y)
        .ok_or("missing lighthouse terrace")?;
    let tower = world
        .spawn((
            Name::new("Crescent Point lighthouse"),
            ShadowMobility3d::Static,
            Transform::from_xyz(LIGHTHOUSE.x, peak - 0.24, LIGHTHOUSE.y),
        ))
        .id();
    let ivory = matte([0.91, 0.86, 0.71], 0.67);
    let coral_red = matte([0.61, 0.047, 0.029], 0.62);
    let iron = matte([0.053, 0.083, 0.093], 0.47).metallic(0.38);
    let stone = matte([0.22, 0.205, 0.18], 0.92);
    part(
        world,
        tower,
        &props.cylinder,
        &stone,
        Vec3::Y * 0.35,
        Vec3::new(7.0, 0.9, 7.0),
    );
    for (i, diameter) in [5.25, 5.05, 4.85, 4.65, 4.45].into_iter().enumerate() {
        let color = if i % 2 == 0 { &ivory } else { &coral_red };
        part(
            world,
            tower,
            &props.cylinder,
            color,
            Vec3::Y * (1.82 + 2.08 * i as f32),
            Vec3::new(diameter, 2.08, diameter),
        );
    }
    part(
        world,
        tower,
        &props.cylinder,
        &ivory,
        Vec3::Y * 11.38,
        Vec3::new(6.05, 0.62, 6.05),
    );
    part(
        world,
        tower,
        &props.cylinder,
        &iron,
        Vec3::Y * 11.74,
        Vec3::new(4.0, 0.25, 4.0),
    );
    lantern(
        world,
        tower,
        &props.post,
        Lamp {
            position: Vec3::Y * 12.70,
            size: Vec3::new(3.26, 1.90, 3.26),
            power: 340.0,
            range: 31.0,
        },
    );
    part(
        world,
        tower,
        &props.cylinder,
        &iron,
        Vec3::Y * 13.69,
        Vec3::new(4.10, 0.27, 4.10),
    );
    part(
        world,
        tower,
        &props.cone,
        &coral_red,
        Vec3::Y * 14.67,
        Vec3::new(4.88, 1.78, 4.88),
    );
    part(
        world,
        tower,
        &props.sphere,
        &iron,
        Vec3::Y * 15.60,
        Vec3::splat(0.34),
    );
    for spoke in 0..12 {
        let (s, c) = (spoke as f32 * TAU / 12.0).sin_cos();
        let (sn, cn) = ((spoke + 1) as f32 * TAU / 12.0).sin_cos();
        let at = Vec3::new(c, 0.0, s);
        let next = Vec3::new(cn, 0.0, sn);
        part(
            world,
            tower,
            &props.post,
            &iron,
            at * 1.71 + Vec3::Y * 12.67,
            Vec3::new(0.13, 1.92, 0.13),
        );
        part(
            world,
            tower,
            &props.post,
            &iron,
            at * 2.77 + Vec3::Y * 12.20,
            Vec3::new(0.105, 1.12, 0.105),
        );
        for y in [12.17, 12.71] {
            rod(
                world,
                tower,
                &props.post,
                &iron,
                at * 2.77 + Vec3::Y * y,
                next * 2.77 + Vec3::Y * y,
                0.07,
            );
        }
    }
    part(
        world,
        tower,
        &props.cube,
        &iron,
        Vec3::new(2.57, 1.82, 0.0),
        Vec3::new(0.27, 2.42, 1.16),
    );
    for y in [4.6, 8.12] {
        part(
            world,
            tower,
            &props.cube,
            &iron,
            Vec3::new(2.36 - 0.025 * y, y, 0.28),
            Vec3::new(0.42, 0.88, 0.45),
        );
    }
    Ok(())
}

const PIER_HALF_WIDTH: f32 = 1.42;
const MOORING_POST_Z: f32 = -3.5;
const ROPE_HEIGHT: f32 = 1.43;
pub(super) const MOORING_ANCHOR: Vec3 = Vec3::new(
    PIER_X + PIER_HALF_WIDTH,
    ROPE_HEIGHT,
    PIER_CENTER_Z + MOORING_POST_Z,
);
const PIER_X: f32 = 5.0;
const PIER_CENTER_Z: f32 = 38.9;

pub(super) fn spawn_coastal_details(world: &mut World, props: &Primitives) {
    let dock = world
        .spawn((
            Name::new("Cove landing"),
            ShadowMobility3d::Static,
            Transform::from_xyz(PIER_X, 0.0, PIER_CENTER_Z),
        ))
        .id();
    let timbers = [
        matte([0.26, 0.122, 0.053], 0.87),
        matte([0.31, 0.177, 0.086], 0.82),
        matte([0.36, 0.202, 0.105], 0.86),
    ];
    let piling = matte([0.155, 0.082, 0.047], 0.95);
    let braiding = matte([0.38, 0.33, 0.19], 1.0);
    let mut rng = DeterministicRng::from_seed(8533);
    for i in 0..44 {
        let z = (i as f32 - 22.0) * 0.34;
        part(
            world,
            dock,
            &props.cube,
            &timbers[rng.next_u32_bounded(3) as usize],
            Vec3::new(rng.range_f32(-0.05, 0.05), 0.95, z),
            Vec3::new(3.5, 0.17, 0.324),
        );
    }
    for x in [-PIER_HALF_WIDTH, PIER_HALF_WIDTH] {
        part(
            world,
            dock,
            &props.cube,
            &piling,
            Vec3::new(x, 0.70, -0.18),
            Vec3::new(0.22, 0.36, 15.0),
        );
        for z in [-6.85, MOORING_POST_Z, -0.12, 3.25, 6.5] {
            part(
                world,
                dock,
                &props.post,
                &piling,
                Vec3::new(x, -0.97, z),
                Vec3::new(0.34, 5.55, 0.34),
            );
            for y in [ROPE_HEIGHT, 1.52] {
                part(
                    world,
                    dock,
                    &props.post,
                    &braiding,
                    Vec3::new(x, y, z),
                    Vec3::new(0.379, 0.045, 0.379),
                );
            }
        }
    }
    for z in [-5.8, 4.7] {
        let base = Vec3::new(-1.41, 1.17, z);
        part(
            world,
            dock,
            &props.post,
            &piling,
            base + Vec3::Y * 0.93,
            Vec3::new(0.15, 1.86, 0.15),
        );
        lantern(
            world,
            dock,
            &props.post,
            Lamp {
                position: base + Vec3::Y * 1.99,
                size: Vec3::new(0.33, 0.31, 0.33),
                power: 11.0,
                range: 6.0,
            },
        );
        part(
            world,
            dock,
            &props.cone,
            &piling,
            base + Vec3::Y * 2.20,
            Vec3::new(0.45, 0.19, 0.45),
        );
    }
}

pub(super) fn spawn_basalt(world: &mut World, field: &Heightfield3dAsset) -> DemoResult<Entity> {
    let mesh = add_asset(world, basalt_mesh()?)?;
    let mut rng = DeterministicRng::from_seed(8_535);
    let mut instances = Vec::with_capacity(384);
    for (center, spread, elevations, count) in [
        (
            Vec2::new(-49.0, 23.0),
            Vec2::new(23.0, 18.0),
            -1.2..=24.0,
            104,
        ),
        (
            Vec2::new(26.0, -34.0),
            Vec2::new(24.0, 22.0),
            -1.5..=10.0,
            108,
        ),
        (
            Vec2::new(53.0, 35.5),
            Vec2::new(17.0, 12.0),
            -0.55..=5.0,
            100,
        ),
        (Vec2::new(8.0, 42.0), Vec2::new(15.0, 12.0), -0.38..=4.0, 72),
    ] {
        let start = instances.len();
        for _ in 0..count * 36 {
            if instances.len() == start + count {
                break;
            }
            let offset = Vec2::new(rng.range_f32(-1.0, 1.0), rng.range_f32(-1.0, 1.0));
            let point = center + spread * offset;
            let Some(height) = field.sample_height(point.x, point.y) else {
                continue;
            };
            if !elevations.contains(&height) {
                continue;
            }
            let at_dock = (point.x - PIER_X).abs() < 2.0 && (point.y - PIER_CENTER_Z).abs() < 7.8;
            if at_dock {
                continue;
            }
            let size = 0.36 + 3.8 * rng.range_f32(0.0, 1.0).powi(3);
            let scale = Vec3::new(
                rng.range_f32(0.87, 1.57),
                rng.range_f32(0.62, 1.02),
                rng.range_f32(0.65, 1.25),
            ) * size;
            let rotation = Quat::from_rotation_y(rng.range_f32(0.0, TAU))
                * Quat::from_rotation_z(rng.range_f32(-0.36, 0.36));
            let translation = Vec3::new(point.x, height - size * 0.13, point.y);
            let tint = rng.range_f32(0.53, 1.0);
            instances.push(MultiMesh3dInstance {
                transform: Affine3A::from_scale_rotation_translation(scale, rotation, translation),
                color: Vec4::new(tint, tint * rng.range_f32(0.88, 1.0), tint * 0.93, 1.0),
                ..Default::default()
            });
        }
        if instances.len() != start + count {
            return Err(format!("could not place {count} basalt fragments near {center}").into());
        }
    }
    Ok(world
        .spawn((
            Name::new("Instanced basalt talus and reef debris"),
            ShadowMobility3d::Static,
            MultiMesh3d::new(mesh, MultiMesh3dInstances::new(instances)?),
            matte([0.095, 0.088, 0.079], 0.83),
        ))
        .id())
}

fn basalt_mesh() -> DemoResult<MeshAsset> {
    let source = geometry::icosphere(0.5, 1)?;
    let indices: Vec<_> = source.indices().iter().collect();
    let mut positions = Vec::with_capacity(indices.len());
    let mut normals = Vec::with_capacity(indices.len());
    let (faces, []) = indices.as_chunks::<3>() else {
        return Err("basalt source must contain complete triangles".into());
    };
    for face in faces {
        let corner = |index: u32| {
            let point = source.positions()[index as usize];
            let warp = 1.0 + 0.24 * (point.dot(Vec3::new(10.1, -8.7, 13.7))).sin();
            (point * warp).with_y((point.y * warp).clamp(-0.36, 0.38))
        };
        let corners = [corner(face[0]), corner(face[1]), corner(face[2])];
        let [first, second, third] = corners;
        let normal = (second - first).cross(third - first).normalize_or(Vec3::Y);
        positions.extend(corners);
        normals.extend(corners.map(|point| normal.lerp(point.normalize(), 0.24).normalize()));
    }
    let indices = (0..positions.len() as u32).collect();
    Ok(MeshAsset::new(
        positions,
        indices,
        MeshAttributes {
            normals: Some(normals),
            ..Default::default()
        },
    )?)
}
