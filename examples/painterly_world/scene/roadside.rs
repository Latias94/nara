//! Footbridge, roadside props and catenary power lines.

use super::{
    landscape::{POND, POND_RADII, WATER_LEVEL, ground, lane_x},
    models::{Group, Palette, Shapes, local_pose},
};
use crate::DemoResult;
use nara::prelude::*;
use std::{
    f32::consts::{FRAC_PI_2, TAU},
    sync::Arc,
};

pub(super) fn build_bridge(
    world: &mut World,
    shapes: &Shapes,
    palette: &Palette,
    field: &Heightfield3dAsset,
) {
    let z = -10.5;
    let a = ground(field, -2.6, z) + Vec3::Y * 0.13;
    let b = ground(field, 12.2, z) + Vec3::Y * 0.12;
    let deck = |t: f32| a.lerp(b, t) + Vec3::Y * ((t * std::f32::consts::PI).sin() * 1.25);
    let mut bridge = Group::new(world, shapes, "Arched cedar footbridge", Vec3::ZERO);
    let planks = 35;
    let pitch = (b.x - a.x) / planks as f32;
    for i in 0..planks {
        let t = (i as f32 + 0.5) / planks as f32;
        let p = deck(t);
        let axis = deck((i + 1) as f32 / planks as f32) - deck(i as f32 / planks as f32);
        let plank = local_pose(
            p,
            Quat::from_rotation_z(axis.y.atan2(axis.x)),
            Vec3::new(pitch * 0.965, 0.105, 2.02),
        );
        bridge.mesh(
            shapes.cube.clone(),
            if i % 5 == 1 {
                &palette.timber
            } else {
                &palette.cedar
            },
            plank,
        );
    }
    for side in [-0.92, 0.92] {
        let offset = Vec3::Z * side;
        for i in 0..14 {
            let a = deck(i as f32 / 14.0) + offset;
            let b = deck((i + 1) as f32 / 14.0) + offset;
            for (height, width) in [(-0.14, 0.21), (0.45, 0.092), (0.86, 0.14)] {
                bridge.beam(
                    a + Vec3::Y * height,
                    b + Vec3::Y * height,
                    width,
                    &palette.timber,
                );
            }
        }
        for i in 0..=7 {
            let p = deck(i as f32 / 7.0) + offset;
            bridge.block(
                p + Vec3::Y * 0.36,
                Vec3::new(0.15, 1.16, 0.15),
                &palette.timber,
            );
            bridge.block(
                p + Vec3::Y * 0.95,
                Vec3::new(0.22, 0.075, 0.22),
                &palette.cedar,
            );
        }
        for t in [0.12, 0.88] {
            let p = deck(t) + offset;
            bridge.beam(
                p - Vec3::Y * 0.12,
                Vec3::new(p.x, WATER_LEVEL - 0.5, p.z),
                0.24,
                &palette.timber,
            );
        }
    }
    for p in [a, b] {
        bridge.block(
            p - Vec3::Y * 0.14,
            Vec3::new(0.85, 0.24, 2.11),
            &palette.stone,
        );
    }
}

pub(super) fn build_roadside(
    world: &mut World,
    shapes: &Shapes,
    palette: &Palette,
    field: &Heightfield3dAsset,
) -> DemoResult<()> {
    let mut rng = DeterministicRng::from_seed(0x9E1A_1124);
    let mut road = Group::new(world, shapes, "Lane markers and verge flowers", Vec3::ZERO);
    for z in [-24.1, -15.5, -5.9, 0.9, 8.8, 15.6, 22.8] {
        let p = ground(field, lane_x(z) - 1.92, z);
        road.block(
            p + Vec3::Y * 0.16,
            Vec3::new(0.28, 0.49, 0.29),
            &palette.stone,
        );
        road.block(
            p + Vec3::Y * 0.36,
            Vec3::new(0.27, 0.10, 0.28),
            &palette.porcelain,
        );
    }
    for _ in 0..53 {
        let z = rng.range_f32(-13.0, 17.0);
        let side = if rng.next_u32().is_multiple_of(2) {
            -1.0
        } else {
            1.0
        };
        let x = lane_x(z) + rng.range_f32(1.85, 4.35) * side;
        let p = ground(field, x, z);
        if p.y < 0.20 {
            continue;
        }
        let h = rng.range_f32(0.16, 0.44);
        let stalk = p + Vec3::new(0.035, h, 0.018);
        road.strut(p, stalk, 0.013, &palette.green);
        for i in 0..4 {
            let angle = i as f32 * FRAC_PI_2;
            let offset = Vec3::new(angle.cos(), 0., angle.sin()) * 0.045;
            road.ellipsoid(
                stalk + offset,
                Vec3::new(0.044, 0.025, 0.044),
                &palette.cream,
            );
        }
        road.ellipsoid(stalk + Vec3::Y * 0.021, Vec3::splat(0.029), &palette.straw);
    }
    for _ in 0..33 {
        let angle = rng.range_f32(0.0, TAU);
        let p = POND + Vec2::new(angle.cos(), angle.sin()) * POND_RADII * rng.range_f32(0.94, 1.12);
        let p = ground(field, p.x, p.y);
        let size = rng.range_f32(0.11, 0.38);
        road.ellipsoid(p, Vec3::new(size * 1.5, size * 0.50, size), &palette.stone);
    }

    let origin = ground(field, lane_x(8.4) + 2.08, 8.4);
    let mut mail = Group::new(road.world, shapes, "Vermilion postbox", origin);
    mail.column(Vec3::new(0., 0.12, 0.), 0.32, 0.24, &palette.stone);
    mail.column(Vec3::new(0., 0.64, 0.), 0.24, 1.10, &palette.red);
    mail.ellipsoid(
        Vec3::new(0., 1.19, 0.),
        Vec3::new(0.279, 0.095, 0.279),
        &palette.red,
    );
    mail.block(
        Vec3::new(0.04, 0.99, 0.219),
        Vec3::new(0.29, 0.065, 0.069),
        &palette.rubber,
    );
    for (y, width) in [(0.85, 0.13), (0.80, 0.13), (0.76, 0.025)] {
        mail.block(
            Vec3::new(0.035, y, 0.230),
            Vec3::new(width, 0.025, 0.02),
            &palette.cream,
        );
    }

    let z = 2.0;
    let site = ground(field, lane_x(z) - 3.79, z);
    let mut stop = Group::new(mail.world, shapes, "Countryside bus stop", site);
    stop.block(
        Vec3::new(0., 0.035, 0.),
        Vec3::new(2.35, 0.17, 1.30),
        &palette.stone,
    );
    for x in [-1.04, 1.04] {
        for z in [-0.55, 0.55] {
            stop.block(
                Vec3::new(x, 1.12, z),
                Vec3::new(0.13, 2.22, 0.13),
                &palette.timber,
            );
        }
    }
    stop.mesh(
        shapes.cube.clone(),
        &palette.roof,
        local_pose(
            Vec3::new(0., 2.26, 0.),
            Quat::from_rotation_x(-0.15),
            Vec3::new(2.71, 0.16, 1.64),
        ),
    );
    for i in 0..9 {
        stop.block(
            Vec3::new(i as f32 * 0.226 - 0.90, 1.02, -0.55),
            Vec3::new(0.210, 1.52, 0.082),
            &palette.cedar,
        );
    }
    stop.block(
        Vec3::new(0., 0.51, -0.18),
        Vec3::new(1.88, 0.12, 0.48),
        &palette.timber,
    );
    stop.block(
        Vec3::new(0., 0.77, -0.39),
        Vec3::new(1.88, 0.13, 0.11),
        &palette.timber,
    );
    stop.column(Vec3::new(1.62, 0.95, 0.22), 0.046, 1.9, &palette.metal);
    stop.ellipsoid(
        Vec3::new(1.62, 1.91, 0.22),
        Vec3::new(0.24, 0.29, 0.043),
        &palette.green,
    );
    stop.block(
        Vec3::new(1.62, 1.95, 0.26),
        Vec3::new(0.24, 0.090, 0.020),
        &palette.porcelain,
    );
    for x in [1.55, 1.70] {
        stop.ellipsoid(
            Vec3::new(x, 1.885, 0.267),
            Vec3::new(0.027, 0.027, 0.014),
            &palette.porcelain,
        );
    }
    power_lines(stop.world, shapes, palette, field)
}

fn power_lines(
    world: &mut World,
    shapes: &Shapes,
    palette: &Palette,
    field: &Heightfield3dAsset,
) -> DemoResult<()> {
    let mut utility = Group::new(world, shapes, "Catenary power line", Vec3::ZERO);
    let poles = [23.0, 11.5, -1.9, -17.0, -35.1, -56.3, -74.0];
    let mut tops = Vec::with_capacity(poles.len());
    for (i, z) in poles.into_iter().enumerate() {
        let p = ground(field, lane_x(z) - 2.65, z);
        let top = p + Vec3::Y * (5.9 + (i % 3) as f32 * 0.32);
        utility.strut(
            p - Vec3::Y * 0.14,
            top + Vec3::Y * 0.29,
            0.132,
            &palette.timber,
        );
        utility.column(p + Vec3::Y * 0.20, 0.174, 0.58, &palette.stone);
        utility.block(top, Vec3::new(1.42, 0.125, 0.15), &palette.timber);
        utility.beam(
            top - Vec3::Y * 0.49,
            top + Vec3::X * 0.53,
            0.07,
            &palette.timber,
        );
        utility.beam(
            top - Vec3::Y * 0.49,
            top - Vec3::X * 0.53,
            0.07,
            &palette.timber,
        );
        let insulators = [
            Vec3::new(-0.56, 0.21, 0.),
            Vec3::new(0., 0.46, 0.),
            Vec3::new(0.56, 0.21, 0.),
        ]
        .map(|offset| top + offset);
        for p in insulators {
            utility.column(p - Vec3::Y * 0.062, 0.069, 0.138, &palette.porcelain);
            utility.ellipsoid(
                p - Vec3::Y * 0.021,
                Vec3::new(0.094, 0.039, 0.094),
                &palette.porcelain,
            );
        }
        tops.push(insulators);
    }
    for pairs in tops.windows(2) {
        for (a, b) in pairs[0].into_iter().zip(pairs[1]) {
            let length = Vec2::new(b.x - a.x, b.z - a.z).length();
            let sag = 0.06 * length;
            let catenary_scale = length * length / (8.0 * sag);
            const CONTROL_POINTS: usize = 7;
            let points = std::array::from_fn::<_, CONTROL_POINTS, _>(|i| {
                let t = i as f32 / (CONTROL_POINTS - 1) as f32;
                let y = catenary_scale
                    * (((t - 0.5) * length / catenary_scale).cosh()
                        - (0.5 * length / catenary_scale).cosh());
                a.lerp(b, t) + Vec3::Y * y
            });
            let spline = Spline3d::try_catmull_rom(points, CatmullRomKind::Centripetal, false)?;
            let cable = cable_mesh(&spline)?;
            utility.mesh(Arc::new(cable), &palette.rubber, Transform::default());
        }
    }
    Ok(())
}

fn cable_mesh(path: &Spline3d) -> DemoResult<MeshAsset> {
    const SIDES: u32 = 6;
    const SEGMENTS: u32 = 26;
    let vertices = ((SEGMENTS + 1) * SIDES) as usize;
    let mut positions = Vec::with_capacity(vertices);
    let mut normals = Vec::with_capacity(vertices);
    let mut indices = Vec::with_capacity((SEGMENTS * SIDES * 6) as usize);
    for segment in 0..=SEGMENTS {
        let frame = path.sample_frame(segment as f32 / SEGMENTS as f32);
        for side in 0..SIDES {
            let (s, c) = (TAU * side as f32 / SIDES as f32).sin_cos();
            let normal = frame.normal * c + frame.binormal * s;
            positions.push(frame.position + normal * 0.023);
            normals.push(normal.normalize());
            if segment < SEGMENTS {
                let a = segment * SIDES + side;
                let b = segment * SIDES + (side + 1) % SIDES;
                indices.extend_from_slice(&[a, b, a + SIDES, b, b + SIDES, a + SIDES]);
            }
        }
    }
    Ok(MeshAsset::new(
        positions,
        indices,
        MeshAttributes {
            normals: Some(normals),
            ..Default::default()
        },
    )?)
}
