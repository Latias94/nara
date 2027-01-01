//! The rider, bicycle and terrain-following animation along a closed spline.

use super::{
    landscape::{ground, lane_x},
    models::{Group, Palette, Shapes, local_pose, span},
};
use crate::DemoResult;
use nara::prelude::*;
use std::{
    f32::consts::{FRAC_PI_2, TAU},
    sync::Arc,
};

const WHEEL_RADIUS: f32 = 0.355;
const CYCLE_SPEED: f32 = 4.25;
const CRANK: Vec3 = Vec3::new(-0.13, 0.45, 0.0);
const SADDLE: Vec3 = Vec3::new(-0.32, 0.91, 0.0);
const REAR_HUB: Vec3 = Vec3::new(-0.73, WHEEL_RADIUS, 0.0);
const FRONT_HUB: Vec3 = Vec3::new(0.73, WHEEL_RADIUS, 0.0);

#[derive(Component)]
pub(super) struct Cyclist {
    route: Spline3d,
    field: Arc<Heightfield3dAsset>,
}

impl Cyclist {
    fn new(field: Arc<Heightfield3dAsset>) -> DemoResult<Self> {
        let lane = [
            (8.7, -0.26),
            (4.0, -0.24),
            (-4.5, -0.14),
            (-13.0, 0.32),
            (-23.0, 0.26),
            (-33.0, 0.05),
            (-39.0, -4.8),
            (-29.0, -7.5),
            (-15.0, -6.1),
            (-1.0, -6.15),
            (12.5, -5.9),
            (21.3, -2.4),
            (17.0, 0.35),
        ];
        let points = lane.map(|(z, offset)| ground(&field, lane_x(z) + offset, z));
        let route = Spline3d::try_catmull_rom(points, CatmullRomKind::Centripetal, true)?;
        Ok(Self { route, field })
    }

    fn pose(&self, distance: f32) -> Transform {
        let t = self.route.distance_to_t(distance);
        let p = self.route.sample_position(t);
        let direction = self.route.sample_tangent(t);
        let f = Vec3::new(direction.x, 0.0, direction.z).normalize();
        let position = ground(&self.field, p.x, p.z);
        let a = ground(&self.field, p.x - f.x * 0.63, p.z - f.z * 0.63);
        let b = ground(&self.field, p.x + f.x * 0.63, p.z + f.z * 0.63);
        let forward = (b - a).normalize();
        let side = forward.cross(Vec3::Y).normalize();
        let up = side.cross(forward);
        local_pose(
            position + Vec3::Y * 0.016,
            Quat::from_mat3(&Mat3::from_cols(forward, up, side)),
            Vec3::ONE,
        )
    }
}

#[derive(Clone, Copy, Component)]
pub(super) enum CyclePart {
    Wheel(Vec3),
    Thigh(f32),
    Calf(f32),
    Shoe(f32),
    Ribbon(f32),
}

impl CyclePart {
    fn pose(self, seconds: f32) -> Transform {
        let crank_angle = -seconds * 6.4 + 0.66;
        let leg = |side: f32| {
            let (s, c) = (crank_angle
                + if side < 0.0 {
                    std::f32::consts::PI
                } else {
                    0.0
                })
            .sin_cos();
            let hip = Vec3::new(-0.25, 1.03, side * 0.15);
            let ankle = CRANK + Vec3::new(c * 0.16 + 0.045, s * 0.16 + 0.061, side * 0.17);
            // Two equal-length segments bend the knee forward in the sagittal plane.
            let axis = ankle - hip;
            let flex = (0.361_f32.powi(2) - 0.25 * axis.length_squared())
                .max(0.0)
                .sqrt();
            let knee = hip.lerp(ankle, 0.5) + Vec3::new(-axis.y, axis.x, 0.0).normalize() * flex;
            (hip, knee, ankle)
        };
        match self {
            Self::Wheel(hub) => local_pose(
                hub,
                Quat::from_rotation_z(-CYCLE_SPEED * seconds / WHEEL_RADIUS),
                Vec3::ONE,
            ),
            Self::Thigh(side) => {
                let (hip, knee, _) = leg(side);
                span(hip, knee, 0.079, 0.081)
            }
            Self::Calf(side) => {
                let (_, knee, ankle) = leg(side);
                span(knee, ankle, 0.047, 0.049)
            }
            Self::Shoe(side) => {
                let (_, _, ankle) = leg(side);
                local_pose(
                    ankle + Vec3::new(0.039, -0.024, 0.0),
                    Quat::from_rotation_z(0.11 * crank_angle.sin()),
                    Vec3::new(0.143, 0.070, 0.104),
                )
            }
            Self::Ribbon(side) => {
                let start = Vec3::new(-0.081, 1.56, side * 0.041);
                let flutter = (seconds * 8.4 + side).sin() * 0.083;
                let end = Vec3::new(-0.49, 1.53 + flutter, side * 0.087 + flutter * 0.31);
                span(start, end, 0.027, 0.014)
            }
        }
    }
}

pub(super) fn build_cyclist(
    world: &mut World,
    shapes: &Shapes,
    palette: &Palette,
    field: Arc<Heightfield3dAsset>,
) -> DemoResult<()> {
    let cyclist = Cyclist::new(field)?;
    let transform = cyclist.pose(0.0);
    let mut bike = Group::new(
        world,
        shapes,
        "Cyclist on a vintage bicycle",
        transform.translation,
    );
    bike.mobility = ShadowMobility3d::Dynamic;
    bike.world
        .entity_mut(bike.parent)
        .insert((cyclist, transform));
    bike.world.spawn((
        ChildOf(bike.parent),
        Transform::from_translation(Vec3::new(0., 0.29, 0.)),
        WorldInteractor3d {
            shape: InteractorShape3d::Capsule {
                half_height: 0.73,
                radius: 0.66,
                axis: Vec3::X,
            },
            radius_falloff: 1.31,
            bend_strength: 1.6,
            wake_strength: 0.0,
            ..Default::default()
        },
    ));

    let tire = geometry::torus(0.329, 0.028, 36, 10)?;
    let rim = geometry::torus(0.312, 0.014, 34, 8)?;
    for hub in [REAR_HUB, FRONT_HUB] {
        let part = CyclePart::Wheel(hub);
        let root = bike
            .world
            .spawn((ChildOf(bike.parent), part, part.pose(0.0)))
            .id();
        let mut wheel = Group {
            world: bike.world,
            shapes,
            parent: root,
            mobility: bike.mobility,
        };
        let wheel_axis = Quat::from_rotation_x(FRAC_PI_2);
        wheel.mesh(
            tire.clone(),
            &palette.rubber,
            local_pose(Vec3::ZERO, wheel_axis, Vec3::ONE),
        );
        for z in [-0.025, 0.025] {
            wheel.mesh(
                rim.clone(),
                &palette.metal,
                local_pose(Vec3::Z * z, wheel_axis, Vec3::ONE),
            );
        }
        for i in 0..14 {
            let (s, c) = (TAU * i as f32 / 14.0).sin_cos();
            wheel.strut(
                Vec3::new(0.0, 0.0, if i % 2 == 0 { -0.054 } else { 0.054 }),
                Vec3::new(c * 0.307, s * 0.307, 0.0),
                0.0072,
                &palette.metal,
            );
        }
        wheel.mesh(
            shapes.cylinder.clone(),
            &palette.metal,
            local_pose(Vec3::ZERO, wheel_axis, Vec3::new(0.049, 0.146, 0.049)),
        );
    }
    let head_tube = Vec3::new(0.49, 0.79, 0.0);
    let stem = Vec3::new(0.42, 1.08, 0.0);
    for (a, b, radius) in [
        (SADDLE, CRANK, 0.042),
        (head_tube, CRANK, 0.040),
        (SADDLE, head_tube - Vec3::Y * 0.028, 0.033),
    ] {
        bike.strut(a, b, radius, &palette.green);
    }
    for z in [-0.060, 0.060] {
        let side = Vec3::Z * z;
        for (a, b) in [
            (CRANK, REAR_HUB),
            (SADDLE - Vec3::Y * 0.12, REAR_HUB),
            (head_tube, FRONT_HUB),
        ] {
            bike.strut(a + side, b + side, 0.024, &palette.green);
        }
    }
    bike.strut(head_tube, stem, 0.029, &palette.metal);
    bike.ellipsoid(
        SADDLE + Vec3::Y * 0.053,
        Vec3::new(0.142, 0.036, 0.092),
        &palette.rubber,
    );
    bike.mesh(
        shapes.cylinder.clone(),
        &palette.metal,
        local_pose(
            CRANK,
            Quat::from_rotation_x(FRAC_PI_2),
            Vec3::new(0.12, 0.043, 0.12),
        ),
    );
    for z in [-0.265, 0.265] {
        let grip = Vec3::new(0.43, 1.10, z);
        bike.strut(stem, grip, 0.021, &palette.metal);
        bike.strut(
            grip - Vec3::Z * z.signum() * 0.089,
            grip + Vec3::Z * z.signum() * 0.031,
            0.027,
            &palette.rubber,
        );
        let shoulder = Vec3::new(-0.15, 1.32, z.signum() * 0.125);
        let elbow = Vec3::new(0.053, 1.12, z.signum() * 0.225);
        bike.strut(shoulder, elbow, 0.059, &palette.sky_blue);
        bike.strut(elbow, grip, 0.035, &palette.skin);
        bike.ellipsoid(grip, Vec3::new(0.049, 0.043, 0.044), &palette.skin);
    }
    // Woven handlebar basket with open top and a small chrome headlamp below.
    let basket = Vec3::new(0.70, 0.96, 0.0);
    bike.block(
        basket - Vec3::Y * 0.11,
        Vec3::new(0.32, 0.045, 0.40),
        &palette.cedar,
    );
    for side in [-1.0, 1.0] {
        for i in 0..5 {
            let y = -0.093 + i as f32 * 0.049;
            let width = 0.167 + 0.18 * (y + 0.093);
            bike.block(
                basket + Vec3::new(0., y, side * (width + 0.027)),
                Vec3::new(width * 2.0, 0.033, 0.022),
                &palette.straw,
            );
            bike.block(
                basket + Vec3::new(side * width, y, 0.),
                Vec3::new(0.023, 0.032, (width + 0.027) * 2.0),
                &palette.cedar,
            );
        }
        for x in [-0.12, -0.06, 0.0, 0.06, 0.12] {
            bike.strut(
                basket + Vec3::new(x, -0.11, side * 0.184),
                basket + Vec3::new(x * 1.18, 0.116, side * 0.233),
                0.012,
                &palette.cedar,
            );
        }
    }
    bike.ellipsoid(
        Vec3::new(0.69, 0.73, 0.0),
        Vec3::new(0.065, 0.058, 0.061),
        &palette.metal,
    );
    bike.ellipsoid(
        Vec3::new(0.735, 0.739, 0.0),
        Vec3::new(0.026, 0.047, 0.051),
        &palette.cream,
    );

    bike.ellipsoid(
        Vec3::new(-0.24, 1.025, 0.0),
        Vec3::new(0.170, 0.098, 0.180),
        &palette.trousers,
    );
    bike.mesh(
        shapes.sphere.clone(),
        &palette.sky_blue,
        local_pose(
            Vec3::new(-0.12, 1.215, 0.0),
            Quat::from_rotation_z(-0.37),
            Vec3::new(0.132, 0.258, 0.175),
        ),
    );
    bike.strut(
        Vec3::new(-0.043, 1.36, 0.),
        Vec3::new(0.016, 1.47, 0.),
        0.048,
        &palette.skin,
    );
    bike.ellipsoid(
        Vec3::new(0.037, 1.515, 0.),
        Vec3::new(0.103, 0.128, 0.103),
        &palette.skin,
    );
    bike.ellipsoid(
        Vec3::new(-0.020, 1.545, 0.),
        Vec3::new(0.097, 0.110, 0.115),
        &palette.timber,
    );
    bike.ellipsoid(
        Vec3::new(0.127, 1.507, 0.),
        Vec3::new(0.034, 0.024, 0.025),
        &palette.skin,
    );
    for side in [-1.0, 1.0] {
        bike.ellipsoid(
            Vec3::new(0.100, 1.547, side * 0.074),
            Vec3::new(0.016, 0.013, 0.011),
            &palette.rubber,
        );
        for (part, mesh, material) in [
            (CyclePart::Thigh(side), &shapes.cylinder, &palette.trousers),
            (CyclePart::Calf(side), &shapes.cylinder, &palette.skin),
            (CyclePart::Shoe(side), &shapes.cube, &palette.cream),
            (CyclePart::Ribbon(side), &shapes.cube, &palette.red),
        ] {
            let entity = bike.mesh(mesh.clone(), material, part.pose(0.0));
            bike.world.entity_mut(entity).insert(part);
        }
    }
    bike.ellipsoid(
        Vec3::new(0.033, 1.602, 0.0),
        Vec3::new(0.216, 0.029, 0.193),
        &palette.straw,
    );
    bike.column(Vec3::new(0.033, 1.660, 0.), 0.117, 0.110, &palette.straw);
    bike.column(Vec3::new(0.033, 1.626, 0.), 0.120, 0.029, &palette.red);
    Ok(())
}

pub(super) fn animate_cyclist(
    time: Res<VirtualTime>,
    mut cyclists: Query<(&Cyclist, &mut Transform)>,
    mut parts: Query<(&CyclePart, &mut Transform), Without<Cyclist>>,
) {
    if time.delta.is_zero() {
        return;
    }
    let seconds = time.elapsed_seconds() as f32;
    for (cyclist, mut transform) in &mut cyclists {
        *transform = cyclist.pose(seconds * CYCLE_SPEED);
    }
    for (part, mut transform) in &mut parts {
        *transform = part.pose(seconds);
    }
}

#[test]
fn cyclist_stays_grounded_through_a_full_lap() {
    let field = Arc::new(super::landscape::heightfield().unwrap());
    let cyclist = Cyclist::new(field).unwrap();
    let length = cyclist.route.total_length();
    assert!(length > 0.0);
    for i in 0..=128 {
        let pose = cyclist.pose(length * i as f32 / 128.0);
        let p = pose.translation;
        let y = cyclist.field.sample_height(p.x, p.z).unwrap();
        assert!((p.y - y - 0.016).abs() < 1e-5);
        assert!(pose.rotation.is_normalized());
    }
    assert!(
        cyclist
            .pose(length)
            .translation
            .distance(cyclist.pose(0.0).translation)
            < 1e-4
    );
}
