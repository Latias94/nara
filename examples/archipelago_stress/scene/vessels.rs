//! Parametric hulls, deck fittings and wind-animated sails.

use crate::DemoResult;
use nara::{asset::model::MeshAssetError, prelude::*};
use std::{f32::consts::PI, sync::Arc};

use super::lighting::{Lamp, lantern};
use super::parts::{Primitives, matte, part, rod};

#[derive(Component)]
pub(super) struct SailRig;

pub(super) const SKIFF_SCALE: f32 = 0.56;

pub(super) fn build_vessels(
    world: &mut World,
    props: &Primitives,
    sailboat: Entity,
    skiff: Entity,
) -> DemoResult {
    let painted = matte([0.11, 0.28, 0.30], 0.59);
    let cedar = matte([0.30, 0.115, 0.043], 0.76);
    let cream = matte([0.85, 0.77, 0.56], 0.62);
    let trim = matte([0.55, 0.065, 0.039], 0.65);
    let planking = [
        matte([0.36, 0.207, 0.097], 0.84),
        matte([0.46, 0.267, 0.122], 0.86),
    ];
    // Two painted strakes and two pale gunwales wrap a lower hull of varnished cedar.
    for (from, to, finish, skiff_finish) in [
        (0.0, 0.039, &cream, &cream),
        (0.039, 0.145, &painted, &trim),
        (0.145, 0.855, &cedar, &cedar),
        (0.855, 0.961, &painted, &trim),
        (0.961, 1.0, &cream, &cream),
    ] {
        let mesh = grid_mesh(8, 42, |u, v| hull_point(from + (to - from) * u, v))?;
        part(world, sailboat, &mesh, finish, Vec3::ZERO, Vec3::ONE);
        part(
            world,
            skiff,
            &mesh,
            skiff_finish,
            Vec3::ZERO,
            Vec3::splat(SKIFF_SCALE),
        );
    }
    for stern in [true, false] {
        let cap = grid_mesh(16, 2, |u, v| {
            let t = if stern { u } else { 1.0 - u };
            let surface = hull_point(t, if stern { 0.0 } else { 1.0 });
            let (_, y, _) = hull_section(if stern { 0.0 } else { 1.0 });
            Vec3::new(surface.x, y + (surface.y - y) * v, surface.z)
        })?;
        part(world, sailboat, &cap, &cedar, Vec3::ZERO, Vec3::ONE);
        part(
            world,
            skiff,
            &cap,
            &cedar,
            Vec3::ZERO,
            Vec3::splat(SKIFF_SCALE),
        );
    }
    for i in 0..9 {
        let deck = grid_mesh(1, 42, |u, v| {
            let (z, sheer, radius) = hull_section(v);
            let across = ((i as f32 + 0.018 + u * 0.964) / 9.0).mul_add(-2.0, 1.0);
            Vec3::new(
                across * radius,
                sheer - 0.047 + 0.035 * (1.0 - across.abs()),
                z,
            )
        })?;
        part(
            world,
            sailboat,
            &deck,
            &planking[i % planking.len()],
            Vec3::ZERO,
            Vec3::ONE,
        );
    }
    for z in [-1.65, 0.05, 1.60] {
        part(
            world,
            skiff,
            &props.cube,
            &planking[1],
            Vec3::new(0.0, 0.25, z * SKIFF_SCALE),
            Vec3::new(1.06, 0.11, 0.32),
        );
    }
    let keel = part(
        world,
        sailboat,
        &props.stone,
        &cedar,
        Vec3::new(0.0, -0.66, -0.30),
        Vec3::new(0.30, 0.75, 4.8),
    );
    world.entity_mut(keel).insert(Name::new("Ballasted keel"));
    part(
        world,
        sailboat,
        &props.cube,
        &cedar,
        Vec3::new(0.0, 0.74, -1.42),
        Vec3::new(1.46, 0.43, 1.66),
    );
    part(
        world,
        sailboat,
        &props.cube,
        &cream,
        Vec3::new(0.0, 0.99, -1.42),
        Vec3::new(1.58, 0.10, 1.74),
    );
    let window = matte([0.022, 0.068, 0.091], 0.23).metallic(0.27);
    for x in [-0.746, 0.746] {
        for z in [-1.91, -1.42, -0.93] {
            part(
                world,
                sailboat,
                &props.cube,
                &window,
                Vec3::new(x, 0.81, z),
                Vec3::new(0.043, 0.16, 0.33),
            );
        }
    }
    part(
        world,
        sailboat,
        &props.post,
        &cedar,
        Vec3::new(0.0, 1.0, -3.16),
        Vec3::new(0.12, 0.98, 0.12),
    );
    lantern(
        world,
        sailboat,
        &props.post,
        Lamp {
            position: Vec3::new(0.0, 1.59, -3.16),
            size: Vec3::new(0.29, 0.36, 0.29),
            power: 16.0,
            range: 8.0,
        },
    );
    part(
        world,
        sailboat,
        &props.cone,
        &cedar,
        Vec3::new(0.0, 1.85, -3.16),
        Vec3::new(0.39, 0.19, 0.39),
    );
    spawn_sails(world, sailboat, props, &cedar, &trim)
}

// (Longitudinal position, sheer height, half beam, draft) from transom to stem.
const HULL_SECTIONS: [(f32, f32, f32, f32); 8] = [
    (-3.75, 0.73, 0.73, 0.63),
    (-3.25, 0.65, 0.92, 0.92),
    (-2.18, 0.56, 1.22, 1.23),
    (-0.62, 0.52, 1.37, 1.33),
    (0.95, 0.56, 1.30, 1.32),
    (2.42, 0.66, 0.94, 1.15),
    (3.33, 0.82, 0.46, 0.91),
    (3.89, 0.98, 0.07, 0.47),
];

fn section(v: f32) -> (f32, f32, f32, f32) {
    let p = v * (HULL_SECTIONS.len() - 1) as f32;
    let i = (p as usize).min(HULL_SECTIONS.len() - 2);
    let [a, b] = [HULL_SECTIONS[i], HULL_SECTIONS[i + 1]];
    let t = p - i as f32;
    let lerp = |a, b| a + (b - a) * t;
    (
        lerp(a.0, b.0),
        lerp(a.1, b.1),
        lerp(a.2, b.2),
        lerp(a.3, b.3),
    )
}

fn hull_section(v: f32) -> (f32, f32, f32) {
    let (z, y, beam, _) = section(v);
    (z, y, beam)
}

fn hull_point(u: f32, v: f32) -> Vec3 {
    let (z, y, half_beam, draft) = section(v);
    let (s, c) = (u * PI).sin_cos();
    Vec3::new(-half_beam * c, y - draft * s, z)
}

/// Samples an indexed parametric surface with smooth finite-difference normals.
fn grid_mesh(
    columns: u32,
    rows: u32,
    position: impl Fn(f32, f32) -> Vec3,
) -> Result<Arc<MeshAsset>, MeshAssetError> {
    let stride = columns + 1;
    let count = (stride * (rows + 1)) as usize;
    let mut positions = Vec::with_capacity(count);
    let mut normals = Vec::with_capacity(count);
    let mut indices = Vec::with_capacity((columns * rows * 6) as usize);
    for row in 0..=rows {
        let v = row as f32 / rows as f32;
        for col in 0..=columns {
            let u = col as f32 / columns as f32;
            positions.push(position(u, v));
            let du = position((u + 0.002).min(1.0), v) - position((u - 0.002).max(0.0), v);
            let dv = position(u, (v + 0.002).min(1.0)) - position(u, (v - 0.002).max(0.0));
            normals.push(du.cross(dv).normalize_or(Vec3::Y));
            if row < rows && col < columns {
                let corner = row * stride + col;
                indices.extend([
                    corner,
                    corner + 1,
                    corner + stride,
                    corner + 1,
                    corner + stride + 1,
                    corner + stride,
                ]);
            }
        }
    }
    Ok(Arc::new(MeshAsset::new(
        positions,
        indices,
        MeshAttributes {
            normals: Some(normals),
            ..Default::default()
        },
    )?))
}

fn spawn_sails(
    world: &mut World,
    hull: Entity,
    props: &Primitives,
    wood: &StandardMaterial,
    trim: &StandardMaterial,
) -> DemoResult {
    let mast = Vec3::new(0.0, 0.0, 0.78);
    rod(
        world,
        hull,
        &props.post,
        wood,
        mast + Vec3::Y * 0.48,
        mast + Vec3::Y * 8.55,
        0.20,
    );
    let rig = world
        .spawn((ChildOf(hull), SailRig, Transform::from_translation(mast)))
        .id();
    rod(
        world,
        rig,
        &props.post,
        wood,
        Vec3::new(0.0, 1.46, 0.0),
        Vec3::new(0.21, 1.57, -4.02),
        0.125,
    );
    let canvas = matte([0.88, 0.79, 0.62], 0.86).double_sided(true);
    let seam = matte([0.69, 0.61, 0.47], 0.90).double_sided(true);
    let red = trim.clone().double_sided(true);
    let mainsail = |u: f32, t: f32| {
        let foot = 0.085 + 4.0 * (1.0 - t).powf(0.90);
        Vec3::new(
            0.83 * (PI * u).sin() * (0.34 + 0.66 * (PI * t).sin()) + u * 0.23,
            1.48 + 6.46 * t + 0.16 * u * (1.0 - t),
            -0.06 - foot * u,
        )
    };
    for (low, high, cloth) in [
        (0.0, 0.054, &canvas),
        (0.054, 0.148, &red),
        (0.148, 0.42, &canvas),
        (0.42, 0.427, &seam),
        (0.427, 0.69, &canvas),
        (0.69, 0.697, &seam),
        (0.697, 1.0, &canvas),
    ] {
        let mesh = grid_mesh(18, 9, |u, v| mainsail(u, low + (high - low) * v))?;
        part(world, rig, &mesh, cloth, Vec3::ZERO, Vec3::ONE);
    }
    let jib = grid_mesh(14, 24, |u, v| {
        let leech = 0.64 + v * 0.09;
        let luff = 3.56 - 2.78 * v;
        Vec3::new(
            0.61 * (PI * u).sin() * (1.0 - v * 0.83),
            0.95 + 6.56 * v + u * 0.37 * (1.0 - v),
            leech + u * (luff - leech),
        )
    })?;
    part(world, hull, &jib, &canvas, Vec3::ZERO, Vec3::ONE);
    let pennant = grid_mesh(12, 3, |u, v| {
        Vec3::new(
            0.055 + 0.15 * (6.3 * u).sin(),
            8.24 + v * (0.34 - 0.27 * u),
            0.78 - 1.17 * u,
        )
    })?;
    part(world, hull, &pennant, &red, Vec3::ZERO, Vec3::ONE);
    let rope = matte([0.26, 0.193, 0.12], 0.94);
    let crown = mast + Vec3::Y * 8.24;
    for end in [
        Vec3::new(0.0, 1.04, 3.72),
        Vec3::new(-1.25, 0.56, -0.66),
        Vec3::new(1.25, 0.56, -0.66),
        Vec3::new(0.0, 0.72, -3.72),
    ] {
        rod(world, hull, &props.post, &rope, crown, end, 0.039);
    }
    Ok(())
}

pub(super) fn billow_sails(
    time: Res<VirtualTime>,
    wind: Query<(Entity, &WorldWind3d)>,
    mut rigs: Query<&mut Transform, nara::ecs::With<SailRig>>,
) {
    let seconds = time.elapsed_seconds() as f32;
    let breeze = WorldWind3d::select(wind.iter())
        .unwrap_or_default()
        .sample_wind(Vec2::ZERO, seconds);
    for mut pose in &mut rigs {
        pose.rotation = Quat::from_rotation_y(-0.15 + 0.11 * (seconds * 2.2).sin());
        pose.scale.x = 0.90 + 0.018 * breeze.length();
    }
}
