use std::{
    f32::consts::{FRAC_PI_2, PI, TAU},
    sync::Arc,
};

use nara::prelude::*;

use crate::{
    DemoResult,
    stage::{FLOOR, FLOOR_LABEL, Finish, Kit, ROAD, Shape, beam, label, pose},
};

const LANE: f32 = -7.45;
const X_START: f32 = -13.1;
const WHEEL_RADIUS: f32 = 0.429;
pub(crate) const REST_LENGTH: f32 = 0.46;

#[derive(Clone, Copy)]
#[cfg_attr(
    target_arch = "wasm32",
    expect(dead_code, reason = "native probes inspect these scene handles")
)]
pub(crate) struct Buggy {
    pub(crate) chassis: Entity,
    pub(crate) wheels: [Entity; 4],
    pub(crate) road: Entity,
}

impl Buggy {
    pub(crate) fn reset(self, world: &mut World) {
        world.entity_mut(self.chassis).insert((
            start_pose(),
            Teleport3d,
            Velocity3d::default(),
            VehicleInput3d {
                brake: 1.0,
                ..Default::default()
            },
        ));
    }
}

fn start_pose() -> Transform3d {
    Transform3d::from_xyz(X_START, 0.86, LANE).with_rotation(Quat::from_rotation_y(-FRAC_PI_2))
}

fn road_height(x: f32) -> f32 {
    let crest = |middle: f32, width: f32| {
        let t = ((x - middle) / width).abs().min(1.0);
        0.5 + 0.5 * (t * PI).cos()
    };
    0.042 + 0.54 * crest(-6.5, 4.0) + 0.43 * crest(4.8, 3.5)
}

fn road_strip(
    world: &mut World,
    extents: [f32; 2],
    lift: f32,
    finish: Finish,
) -> DemoResult<Entity> {
    const SAMPLES: u32 = 120;
    let mut positions = Vec::new();
    let mut normals = Vec::new();
    let mut triangles = Vec::new();
    for i in 0..=SAMPLES {
        let x = -15.0 + 30.0 * i as f32 / SAMPLES as f32;
        let y = road_height(x) + lift;
        positions.extend(extents.map(|z| Vec3::new(x, y, z)));
        let slope = (road_height(x + 0.01) - road_height(x - 0.01)) / 0.02;
        normals.extend([Vec3::new(-slope, 1.0, 0.0).normalize(); 2]);
        if i < SAMPLES {
            let v = i * 2;
            triangles.extend([[v, v + 1, v + 2], [v + 1, v + 3, v + 2]]);
        }
    }
    let mesh = MeshAsset::new(
        positions.clone(),
        triangles.iter().flatten().copied().collect(),
        MeshAttributes {
            normals: Some(normals),
            ..Default::default()
        },
    )?;
    let mut entity = world.spawn((
        Mesh3d::from_mesh(Arc::new(mesh)),
        finish.material(),
        Transform3d::IDENTITY,
    ));
    if lift == 0.0 {
        entity.insert((
            Collider3d::TriMesh {
                vertices: positions.into(),
                indices: triangles.into(),
            },
            CollisionGroups3d::new(ROAD, u32::MAX),
        ));
    } else {
        entity.insert(NotShadowCaster);
    }
    Ok(entity.id())
}

pub(crate) fn spawn(world: &mut World, kit: &Kit) -> DemoResult<Buggy> {
    let road = road_strip(world, [-10.75, -4.35], 0.0, Finish::Asphalt)?;
    world
        .entity_mut(road)
        .insert(Name::new("Ramp course collision surface"));
    for z in [-10.53, -4.57] {
        road_strip(world, [z - 0.036, z + 0.036], 0.009, Finish::AmberLight)?;
    }
    for i in -6..=6 {
        let x = i as f32 * 2.11;
        let slope = (road_height(x + 0.11) - road_height(x - 0.11)) / 0.22;
        kit.part(
            world,
            None,
            Shape::Box,
            Finish::Pale,
            pose(
                Vec3::new(x, road_height(x) + 0.018, LANE),
                Vec3::new(0.81, 0.022, 0.065),
                Quat::from_rotation_z(slope.atan()),
            ),
        );
    }
    for x in [-13.9, -9.0, -4.1, 1.0, 6.0, 11.0, 14.2] {
        for z in [-11.01, -4.0] {
            let p = Vec3::new(x, 0.23, z);
            kit.part(
                world,
                None,
                Shape::Bevel,
                Finish::Ink,
                pose(p, Vec3::new(0.30, 0.46, 0.30), Quat::IDENTITY),
            );
            kit.block(
                world,
                None,
                Finish::Orange,
                p + Vec3::Y * 0.17,
                Vec3::new(0.21, 0.11, 0.31),
            );
        }
    }
    label(
        world,
        None,
        "RAMP COURSE",
        Vec3::new(4.55, 0.022, -3.51),
        0.058,
        Finish::Ink,
        FLOOR_LABEL,
    )?;

    let chassis = world
        .spawn((
            Name::new("Raycast suspension buggy"),
            start_pose(),
            RaycastVehicle3d {
                ground_layers: CollisionLayerMask(ROAD | FLOOR),
                max_steering_angle: 0.53,
                ..Default::default()
            },
            VehicleInput3d {
                brake: 1.0,
                ..Default::default()
            },
            Collider3d::Cuboid {
                half_extents: Vec3::new(0.71, 0.19, 1.34),
            },
            CollisionGroups3d::new(1 << 4, u32::MAX),
            MassProperties3d::mass(1050.0),
            Damping3d {
                linear: 0.17,
                angular: 0.55,
            },
            Velocity3d::default(),
        ))
        .id();
    let parent = Some(chassis);
    for (shape, finish, center, size, pitch) in [
        (
            Shape::Bevel,
            Finish::Ink,
            Vec3::new(0.0, 0.065, 0.0),
            Vec3::new(1.54, 0.32, 2.72),
            0.0,
        ),
        (
            Shape::Bevel,
            Finish::Orange,
            Vec3::new(0.0, 0.31, -0.84),
            Vec3::new(1.37, 0.32, 1.18),
            -0.11,
        ),
        (
            Shape::Bevel,
            Finish::Orange,
            Vec3::new(0.0, 0.32, 0.96),
            Vec3::new(1.48, 0.33, 0.79),
            0.0,
        ),
        (
            Shape::Bevel,
            Finish::Ink,
            Vec3::new(0.0, 0.22, -1.42),
            Vec3::new(1.17, 0.23, 0.15),
            0.0,
        ),
        (
            Shape::Box,
            Finish::Alloy,
            Vec3::new(0.0, 0.08, -1.54),
            Vec3::new(1.63, 0.12, 0.16),
            0.0,
        ),
        (
            Shape::Box,
            Finish::Ink,
            Vec3::new(0.0, 1.09, 0.12),
            Vec3::new(1.21, 0.105, 1.17),
            0.0,
        ),
        (
            Shape::Bevel,
            Finish::Orange,
            Vec3::new(0.0, 1.161, 0.16),
            Vec3::new(1.10, 0.065, 1.00),
            0.0,
        ),
        (
            Shape::Bevel,
            Finish::Ink,
            Vec3::new(0.0, 0.36, -0.27),
            Vec3::new(1.14, 0.16, 0.29),
            0.0,
        ),
    ] {
        kit.part(
            world,
            parent,
            shape,
            finish,
            pose(center, size, Quat::from_rotation_x(pitch)),
        );
    }
    for side in [-1.0_f32, 1.0] {
        let at = |x: f32, y, z| Vec3::new(side * x, y, z);
        kit.part(
            world,
            parent,
            Shape::Bevel,
            Finish::Ink,
            pose(
                at(0.28, 0.41, 0.30),
                Vec3::new(0.42, 0.49, 0.16),
                Quat::from_rotation_x(-0.27),
            ),
        );
        kit.part(
            world,
            parent,
            Shape::Bevel,
            Finish::Orange,
            pose(
                at(0.77, 0.25, 0.0),
                Vec3::new(0.15, 0.32, 1.39),
                Quat::IDENTITY,
            ),
        );
        kit.block(
            world,
            parent,
            Finish::Pale,
            at(0.85, 0.25, -0.06),
            Vec3::new(0.016, 0.087, 0.89),
        );
        kit.block(
            world,
            parent,
            Finish::WhiteLight,
            at(0.41, 0.26, -1.505),
            Vec3::new(0.30, 0.086, 0.026),
        );
        kit.block(
            world,
            parent,
            Finish::AmberLight,
            at(0.54, 0.34, 1.361),
            Vec3::new(0.21, 0.09, 0.033),
        );
        for (a, b) in [
            (at(0.65, 0.25, -0.72), at(0.57, 1.10, -0.43)),
            (at(0.65, 0.26, 1.00), at(0.57, 1.10, 0.64)),
            (at(0.57, 1.10, -0.43), at(0.57, 1.10, 0.64)),
            (at(0.65, 0.27, 0.67), at(0.59, 0.77, 0.55)),
            (at(0.83, 0.08, -0.73), at(0.83, 0.08, 0.74)),
        ] {
            kit.part(
                world,
                parent,
                Shape::Cylinder,
                Finish::Alloy,
                beam(a, b, 0.076),
            );
        }
    }
    kit.part(
        world,
        parent,
        Shape::Ring,
        Finish::Ink,
        pose(
            Vec3::new(-0.25, 0.58, -0.17),
            Vec3::splat(0.28),
            Quat::from_rotation_x(0.91),
        ),
    );
    let wheels = [(-0.89, -1.02), (0.89, -1.02), (-0.89, 1.01), (0.89, 1.01)].map(|(x, z)| {
        let front = z < 0.0;
        let wheel = world
            .spawn((
                ChildOf(chassis),
                VehicleWheel3d {
                    mount: Vec3::new(x, -0.015, z),
                    axle: u16::from(!front),
                    steerable: front,
                    radius: WHEEL_RADIUS,
                    rest_length: REST_LENGTH,
                    drive_force: if front { 0.0 } else { 2400.0 },
                    handbrake_force: if front { 0.0 } else { 5100.0 },
                    ..Default::default()
                },
            ))
            .id();
        let rim_turn = Quat::from_rotation_z(FRAC_PI_2);
        let outer = x.signum();
        for (center, radius, width, finish) in [
            (0.0, WHEEL_RADIUS - 0.035, 0.348, Finish::Rubber),
            (0.176 * outer, 0.269, 0.044, Finish::Ink),
            (0.201 * outer, 0.202, 0.035, Finish::Alloy),
            (0.226 * outer, 0.104, 0.04, Finish::Orange),
        ] {
            kit.part(
                world,
                Some(wheel),
                Shape::Cylinder,
                finish,
                pose(
                    Vec3::X * center,
                    Vec3::new(radius * 2.0, width, radius * 2.0),
                    rim_turn,
                ),
            );
        }
        for i in 0..20 {
            let angle = i as f32 * TAU / 20.0;
            let turn = Quat::from_rotation_x(angle);
            let center = turn * (Vec3::Y * (WHEEL_RADIUS - 0.023));
            kit.part(
                world,
                Some(wheel),
                Shape::Bevel,
                Finish::Rubber,
                pose(
                    center,
                    Vec3::new(0.375, 0.046, 0.084),
                    turn * Quat::from_rotation_y(if i % 2 == 0 { 0.19 } else { -0.19 }),
                ),
            );
        }
        wheel
    });
    Ok(Buggy {
        chassis,
        wheels,
        road,
    })
}
