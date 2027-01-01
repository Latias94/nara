//! Willow Cafe and the lantern positions used by the painterly pass.

use super::{
    landscape::{CAFE, ground},
    models::{Group, Palette, Shapes, local_pose},
};
use crate::DemoResult;
use nara::prelude::*;
use std::sync::Arc;

pub(super) fn build_cafe(
    world: &mut World,
    shapes: &Shapes,
    palette: &Palette,
    field: &Heightfield3dAsset,
) -> DemoResult<[Vec3; 3]> {
    let site = ground(field, CAFE.x, CAFE.y);
    let mut cafe = Group::new(world, shapes, "Willow Cafe", site);
    cafe.block(
        Vec3::new(0., 0.01, 0.),
        Vec3::new(8.1, 0.75, 5.6),
        &palette.stone,
    );
    cafe.block(
        Vec3::new(0., 1.61, 0.),
        Vec3::new(7.7, 2.55, 5.16),
        &palette.plaster,
    );
    cafe.block(
        Vec3::new(0., 0.31, 3.08),
        Vec3::new(8.6, 0.22, 1.28),
        &palette.cedar,
    );
    for (y, z, depth) in [(0.06, 3.95, 0.47), (0.17, 3.71, 0.43)] {
        cafe.block(
            Vec3::new(0., y, z),
            Vec3::new(2.37, 0.13, depth),
            &palette.stone,
        );
    }
    for x in [-3.83, -2.55, -1.20, 1.20, 2.55, 3.83] {
        cafe.block(
            Vec3::new(x, 1.56, 2.62),
            Vec3::new(0.15, 2.59, 0.16),
            &palette.timber,
        );
    }
    for y in [0.44, 1.02, 2.33, 2.82] {
        cafe.block(
            Vec3::new(0., y, 2.62),
            Vec3::new(7.84, 0.14, 0.15),
            &palette.timber,
        );
    }
    for x in [-2.94, -1.78, 1.78, 2.94] {
        shoji(
            &mut cafe,
            Vec3::new(x, 1.64, 2.67),
            &palette.shoji,
            &palette.timber,
        );
    }
    cafe.block(
        Vec3::new(0., 1.36, 2.655),
        Vec3::new(1.97, 1.96, 0.14),
        &palette.timber,
    );
    for x in [-0.49, 0.49] {
        shoji(
            &mut cafe,
            Vec3::new(x, 1.64, 2.75),
            &palette.shoji,
            &palette.cedar,
        );
        cafe.block(
            Vec3::new(x, 0.68, 2.76),
            Vec3::new(0.89, 0.52, 0.08),
            &palette.cedar,
        );
    }
    for x in [-0.12, 0.12] {
        cafe.block(
            Vec3::new(x, 1.19, 2.83),
            Vec3::new(0.055, 0.15, 0.055),
            &palette.metal,
        );
    }
    // Green noren with a small sun-and-water emblem over the double door.
    for x in [-0.65, 0., 0.65] {
        cafe.block(
            Vec3::new(x, 2.26, 2.91),
            Vec3::new(0.63, 0.48, 0.035),
            &palette.green,
        );
        cafe.ellipsoid(
            Vec3::new(x, 2.31, 2.934),
            Vec3::new(0.077, 0.077, 0.009),
            &palette.cream,
        );
        cafe.block(
            Vec3::new(x, 2.18, 2.934),
            Vec3::new(0.26, 0.024, 0.014),
            &palette.cream,
        );
    }
    cafe.strut(
        Vec3::new(-1.15, 2.52, 2.91),
        Vec3::new(1.15, 2.52, 2.91),
        0.039,
        &palette.cedar,
    );
    for z in [-1.48, 0.0, 1.48] {
        cafe.block(
            Vec3::new(3.89, 1.63, z),
            Vec3::new(0.13, 2.54, 0.13),
            &palette.timber,
        );
        let x = 3.97;
        cafe.block(
            Vec3::new(x, 1.6, z + 0.53),
            Vec3::new(0.10, 1.13, 0.83),
            &palette.shoji,
        );
        for y in [1.13, 1.59, 2.07] {
            cafe.block(
                Vec3::new(x + 0.053, y, z + 0.53),
                Vec3::new(0.05, 0.055, 0.94),
                &palette.timber,
            );
        }
    }
    for x in [-4.03, 4.03] {
        cafe.block(
            Vec3::new(x, 1.58, 3.40),
            Vec3::new(0.16, 2.48, 0.16),
            &palette.timber,
        );
    }
    cafe.block(
        Vec3::new(0., 2.77, 3.40),
        Vec3::new(8.7, 0.17, 0.18),
        &palette.timber,
    );

    // Triangular plaster gables, rolled tiles, eaves, and the center ridge cap.
    let eave = 2.88;
    let ridge = 4.46;
    let slope_depth = 3.62;
    let rise: f32 = ridge - eave;
    let roof_span = rise.hypot(slope_depth);
    for side in [-1.0, 1.0] {
        let x = side * 3.87;
        let mut vertices = vec![
            Vec3::new(x, eave - 0.08, -2.65),
            Vec3::new(x, ridge - 0.10, 0.0),
            Vec3::new(x, eave - 0.08, 2.65),
        ];
        if side < 0.0 {
            vertices.swap(0, 2);
        }
        let gable = MeshAsset::new(
            vertices,
            vec![0, 1, 2],
            MeshAttributes {
                normals: Some(vec![Vec3::X * side; 3]),
                ..Default::default()
            },
        )?;
        cafe.mesh(Arc::new(gable), &palette.plaster, Transform::default());
        let slab = local_pose(
            Vec3::new(0., (eave + ridge) * 0.5, side * slope_depth * 0.5),
            Quat::from_rotation_x(side * rise.atan2(slope_depth)),
            Vec3::new(9.0, 0.19, roof_span),
        );
        cafe.mesh(shapes.cube.clone(), &palette.roof, slab);
        cafe.block(
            Vec3::new(0., eave + 0.009, side * slope_depth),
            Vec3::new(9.14, 0.14, 0.14),
            &palette.roof_ridge,
        );
        for tile in -16..=16 {
            let x = tile as f32 * 0.277;
            cafe.strut(
                Vec3::new(x, ridge + 0.109, 0.0),
                Vec3::new(x, eave + 0.112, side * slope_depth),
                0.053,
                &palette.roof_ridge,
            );
        }
        for row in 1..7 {
            let f = row as f32 / 7.0;
            cafe.block(
                Vec3::new(0.0, ridge + 0.095 - rise * f, side * slope_depth * f),
                Vec3::new(9.00, 0.047, 0.046),
                &palette.roof,
            );
        }
    }
    cafe.strut(
        Vec3::new(-4.59, ridge + 0.13, 0.),
        Vec3::new(4.59, ridge + 0.13, 0.),
        0.145,
        &palette.roof_ridge,
    );
    for x in [-4.55, 4.55] {
        cafe.ellipsoid(
            Vec3::new(x, ridge + 0.18, 0.),
            Vec3::new(0.18, 0.22, 0.15),
            &palette.roof_ridge,
        );
    }

    let lamps = [
        Vec3::new(-2.98, 2.26, 3.18),
        Vec3::new(0.0, 2.58, 3.40),
        Vec3::new(2.98, 2.26, 3.18),
    ];
    for (index, p) in lamps.into_iter().enumerate() {
        cafe.strut(
            p + Vec3::Y * 0.21,
            p + Vec3::Y * 0.48,
            0.022,
            &palette.metal,
        );
        cafe.ellipsoid(p, Vec3::new(0.19, 0.25, 0.19), &palette.lantern);
        for y in [-0.205, 0.205] {
            cafe.column(p + Vec3::Y * y, 0.123, 0.042, &palette.timber);
        }
        for y in [-0.088, 0.0, 0.088] {
            cafe.column(p + Vec3::Y * y, 0.192 - y.abs() * 0.13, 0.015, &palette.red);
        }
        cafe.world.spawn((
            ChildOf(cafe.parent),
            Transform::from_translation(p + Vec3::Z * 0.21),
            PointLight {
                color: Color::rgb(1.0, 0.49, 0.16),
                intensity: if index == 1 { 27.0 } else { 43.0 },
                range: 7.5,
                ..Default::default()
            },
        ));
    }
    Ok(lamps.map(|local| site + local))
}

fn shoji(group: &mut Group<'_>, p: Vec3, paper: &StandardMaterial, wood: &StandardMaterial) {
    group.block(p, Vec3::new(0.86, 1.20, 0.065), paper);
    for x in [-0.43, -0.14, 0.14, 0.43] {
        group.block(
            p + Vec3::new(x, 0., 0.047),
            Vec3::new(0.036, 1.26, 0.047),
            wood,
        );
    }
    for y in [-0.60, -0.30, 0.0, 0.30, 0.60] {
        group.block(
            p + Vec3::new(0., y, 0.049),
            Vec3::new(0.90, 0.036, 0.047),
            wood,
        );
    }
}
