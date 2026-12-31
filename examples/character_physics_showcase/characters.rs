#[cfg(not(target_arch = "wasm32"))]
use nara::physics3d::ragdoll::RagdollBodies3d;
use std::{f32::consts::FRAC_PI_2, sync::Arc};

use nara::{
    asset::model::{SkeletonAsset, SkeletonJoint, VertexSkin},
    prelude::*,
};

use crate::{
    Arena, DemoResult,
    stage::{FLOOR, Finish, Kit, Shape, beam, label, pose},
};

const ROBOT: Vec3 = Vec3::new(-10.5, 0.0, 1.25);
const SHOULDER: Vec3 = Vec3::new(0.42, 2.66, 0.0);
const SCARF_ANCHOR: Vec3 = Vec3::new(-0.31, 2.97, 0.25);
const SCARF_LINKS: usize = 6;
const SCARF_SEGMENT: f32 = 0.355;
const TORSO_CENTER: Vec3 = Vec3::new(-0.045, 2.56, 0.07);
pub(crate) const TORSO_RADIUS: f32 = 0.36;
// A swept joint needs room for the ribbon's width and for the span between joints.
pub(crate) const SCARF_RADIUS: f32 = 0.285;
pub(crate) const ARM_LENGTHS: [f32; 3] = [0.79, 0.73, 0.62];

#[derive(Clone, Copy)]
#[cfg_attr(
    target_arch = "wasm32",
    expect(dead_code, reason = "native probes inspect these scene handles")
)]
pub(crate) struct PoseLab {
    pub(crate) body: Entity,
    pub(crate) ankles: [Entity; 2],
    lift: Entity,
    pub(crate) arm: [Entity; 4],
    pub(crate) beacon: Entity,
    pub(crate) scarf: [Entity; SCARF_LINKS + 1],
    pub(crate) torso: Entity,
    pub(crate) ribbon: Entity,
    pub(crate) controls: Option<[Entity; 4]>,
}

pub(crate) fn spawn_pose_lab(world: &mut World, kit: &Kit, verify: bool) -> DemoResult<PoseLab> {
    let robot = world
        .spawn((
            Name::new("Wind and reach test rig"),
            Transform::from_translation(ROBOT),
        ))
        .id();
    let parent = Some(robot);
    for (y, size, finish) in [
        (0.11, Vec3::new(3.65, 0.22, 3.65), Finish::Ink),
        (0.24, Vec3::new(3.46, 0.09, 3.46), Finish::Orange),
        (0.32, Vec3::new(3.35, 0.09, 3.35), Finish::Pale),
    ] {
        kit.part(
            world,
            parent,
            Shape::Cylinder,
            finish,
            pose(Vec3::Y * y, size, Quat::IDENTITY),
        );
    }
    let plate = kit.block(
        world,
        parent,
        Finish::Ink,
        Vec3::new(0.0, 0.52, 1.62),
        Vec3::new(1.88, 0.34, 0.12),
    );
    label(
        world,
        None,
        "POSE LAB",
        ROBOT + Vec3::new(0.0, 0.52, 1.688),
        0.031,
        Finish::WhiteLight,
        Quat::IDENTITY,
    )?;
    world.entity_mut(plate).insert(NotShadowCaster);
    let body = world
        .spawn((
            ChildOf(robot),
            Transform::from_xyz(0., 1.87, 0.),
            Collider3d::Cuboid {
                half_extents: Vec3::new(0.445, 0.125, 0.305),
            },
        ))
        .id();
    let ankles = [-0.34, 0.34].map(|x| spawn_leg(world, kit, robot, x));
    kit.solid(
        world,
        Finish::Ink,
        ROBOT + Vec3::new(-0.34, 0.43, 0.),
        Vec3::new(0.66, 0.14, 1.05),
        FLOOR,
    );
    kit.solid(
        world,
        Finish::Alloy,
        ROBOT + Vec3::new(0.34, 0.50, 0.),
        Vec3::new(0.50, 0.28, 0.81),
        FLOOR,
    );
    let lift = kit.solid(
        world,
        Finish::Teal,
        ROBOT + Vec3::new(0.34, 0.67, 0.),
        Vec3::new(0.66, 0.24, 1.05),
        FLOOR,
    );
    world
        .entity_mut(lift)
        .insert(RigidBody3d::KinematicPosition);
    kit.part(
        world,
        parent,
        Shape::Bevel,
        Finish::Ink,
        pose(Vec3::Y * 1.87, Vec3::new(0.89, 0.25, 0.61), Quat::IDENTITY),
    );
    kit.part(
        world,
        parent,
        Shape::Cylinder,
        Finish::Alloy,
        pose(Vec3::Y * 2.00, Vec3::new(0.47, 0.29, 0.47), Quat::IDENTITY),
    );
    let torso = world
        .spawn((
            SpringCollider3d::Sphere {
                offset: Vec3::ZERO,
                radius: TORSO_RADIUS,
            },
            Transform::from_translation(TORSO_CENTER),
            ChildOf(robot),
        ))
        .id();
    kit.part(
        world,
        Some(torso),
        Shape::Ball,
        Finish::Pale,
        pose(Vec3::ZERO, Vec3::splat(TORSO_RADIUS * 2.0), Quat::IDENTITY),
    );
    kit.part(
        world,
        parent,
        Shape::Bevel,
        Finish::Ink,
        pose(
            Vec3::new(0.10, 2.55, 0.39),
            Vec3::new(0.39, 0.29, 0.13),
            Quat::IDENTITY,
        ),
    );
    for i in 0..3 {
        kit.block(
            world,
            parent,
            Finish::MintLight,
            Vec3::new(0.014 + i as f32 * 0.085, 2.59, 0.461),
            Vec3::new(0.036, 0.072, 0.013),
        );
    }
    kit.part(
        world,
        parent,
        Shape::Cylinder,
        Finish::Alloy,
        pose(Vec3::Y * 3.0, Vec3::new(0.26, 0.24, 0.26), Quat::IDENTITY),
    );
    kit.part(
        world,
        parent,
        Shape::Bevel,
        Finish::Pale,
        pose(Vec3::Y * 3.22, Vec3::new(0.62, 0.47, 0.50), Quat::IDENTITY),
    );
    kit.part(
        world,
        parent,
        Shape::Bevel,
        Finish::Ink,
        pose(
            Vec3::new(0.0, 3.25, 0.252),
            Vec3::new(0.50, 0.20, 0.13),
            Quat::IDENTITY,
        ),
    );
    kit.block(
        world,
        parent,
        Finish::MintLight,
        Vec3::new(0.0, 3.26, 0.325),
        Vec3::new(0.35, 0.043, 0.019),
    );
    kit.part(
        world,
        parent,
        Shape::Cylinder,
        Finish::Alloy,
        beam(
            Vec3::new(-0.24, 3.39, -0.06),
            Vec3::new(-0.35, 3.79, -0.09),
            0.045,
        ),
    );
    kit.part(
        world,
        parent,
        Shape::Ball,
        Finish::AmberLight,
        pose(
            Vec3::new(-0.35, 3.79, -0.09),
            Vec3::splat(0.115),
            Quat::IDENTITY,
        ),
    );

    let mut arm_parent = robot;
    let arm = std::array::from_fn(|i| {
        let offset = if i == 0 {
            SHOULDER
        } else {
            Vec3::X * ARM_LENGTHS[i - 1]
        };
        let joint = world
            .spawn((Transform::from_translation(offset), ChildOf(arm_parent)))
            .id();
        arm_parent = joint;
        let scale = 0.39 - 0.067 * i as f32;
        kit.part(
            world,
            Some(joint),
            Shape::Ball,
            Finish::Ink,
            pose(Vec3::ZERO, Vec3::splat(scale), Quat::IDENTITY),
        );
        kit.part(
            world,
            Some(joint),
            Shape::Cylinder,
            Finish::Orange,
            pose(
                Vec3::Z * 0.09,
                Vec3::new(scale * 0.76, 0.15, scale * 0.76),
                Quat::from_rotation_x(FRAC_PI_2),
            ),
        );
        if let Some(&length) = ARM_LENGTHS.get(i) {
            kit.part(
                world,
                Some(joint),
                Shape::Bevel,
                Finish::Pale,
                pose(
                    Vec3::X * (length * 0.5),
                    Vec3::new(length * 0.92, scale * 0.54, scale * 0.60),
                    Quat::IDENTITY,
                ),
            );
            kit.part(
                world,
                Some(joint),
                Shape::Cylinder,
                Finish::Alloy,
                beam(
                    Vec3::new(0.08, -scale * 0.30, 0.0),
                    Vec3::new(length - 0.08, -scale * 0.30, 0.0),
                    0.072,
                ),
            );
            kit.block(
                world,
                Some(joint),
                Finish::Orange,
                Vec3::new(length * 0.51, 0.0, scale * 0.32),
                Vec3::new(length * 0.57, 0.069, 0.024),
            );
        }
        joint
    });
    let beacon = world
        .spawn((
            Name::new("Orbiting FABRIK target"),
            Transform::from_translation(beacon_position(0.0)),
        ))
        .id();
    kit.part(
        world,
        Some(beacon),
        Shape::Ball,
        Finish::MintLight,
        pose(Vec3::ZERO, Vec3::splat(0.24), Quat::IDENTITY),
    );
    for rotation in [
        Quat::from_rotation_x(FRAC_PI_2),
        Quat::from_rotation_z(0.82),
    ] {
        kit.part(
            world,
            Some(beacon),
            Shape::Ring,
            Finish::Alloy,
            pose(Vec3::ZERO, Vec3::splat(0.46), rotation),
        );
    }
    world.spawn(FabrikIk3d {
        target_entity: Some(beacon.into()),
        pole: Some(IkPole3d::WorldPosition(arm_pole())),
        ..FabrikIk3d::new(arm, Vec3::ZERO)
    });
    world.spawn(WorldWind3d {
        direction: Vec2::new(-0.87, 0.49).normalize(),
        speed: 7.0,
        gust_strength: 0.56,
        gust_frequency: 0.52,
        turbulence: 0.32,
        ..Default::default()
    });

    let scarf = scarf_chain(world, robot, torso, 2.8);
    let ribbon = attach_ribbon(world, robot, scarf)?;
    let controls = verify.then(|| {
        let free = scarf_chain(world, robot, beacon, 2.8);
        [
            free[1],
            free[SCARF_LINKS],
            scarf_chain(world, robot, torso, 0.0)[SCARF_LINKS],
            scarf_chain(world, robot, beacon, 0.0)[SCARF_LINKS],
        ]
    });
    Ok(PoseLab {
        body,
        ankles,
        lift,
        arm,
        beacon,
        scarf,
        torso,
        ribbon,
        controls,
    })
}

pub(crate) const SOLE: f32 = 0.14;

fn spawn_leg(world: &mut World, kit: &Kit, robot: Entity, x: f32) -> Entity {
    const LINK: f32 = 0.65;
    let hip = world
        .spawn((ChildOf(robot), Transform::from_xyz(x, 1.83, 0.)))
        .id();
    let knee = world
        .spawn((ChildOf(hip), Transform::from_xyz(0., -LINK, 0.)))
        .id();
    let ankle = world
        .spawn((ChildOf(knee), Transform::from_xyz(0., -LINK, 0.)))
        .id();
    for (joint, finish) in [(hip, Finish::Alloy), (knee, Finish::Ink)] {
        kit.part(
            world,
            Some(joint),
            Shape::Ball,
            Finish::Orange,
            pose(Vec3::ZERO, Vec3::splat(0.26), Quat::IDENTITY),
        );
        kit.part(
            world,
            Some(joint),
            Shape::Bevel,
            finish,
            pose(
                Vec3::NEG_Y * (LINK * 0.5),
                Vec3::new(0.22, LINK - 0.09, 0.22),
                Quat::IDENTITY,
            ),
        );
    }
    kit.block(
        world,
        Some(knee),
        Finish::AmberLight,
        Vec3::new(0., -0.32, 0.115),
        Vec3::new(0.045, 0.37, 0.022),
    );
    kit.block(
        world,
        Some(ankle),
        Finish::Orange,
        Vec3::new(0., -0.04, 0.075),
        Vec3::new(0.35, 0.20, 0.55),
    );
    let target = ROBOT + Vec3::new(x, 0.65, 0.);
    let mut ik = TwoBoneIk3d::new(hip, knee, ankle, target)
        .with_pole(IkPole3d::WorldPosition(target + Vec3::Z));
    ik.align_tip_rotation = Some(Quat::IDENTITY);
    world.entity_mut(ankle).insert(ik);
    ankle
}

pub(crate) fn lift_step(arena: Res<Arena>, time: Res<FixedTime>, mut poses: Query<&mut Transform>) {
    poses.get_mut(arena.pose.lift).unwrap().translation.y =
        0.67 + 0.08 * (time.elapsed_seconds() as f32 * 2.4).sin();
}

pub(crate) fn plant_feet(
    arena: Res<Arena>,
    physics: Res<PhysicsWorld3d>,
    mut legs: Query<&mut TwoBoneIk3d>,
) -> SystemResult {
    use nara::animation::SpatialQuery;
    let ground = physics
        .afterpose_query_with_filter(PhysicsQueryFilter3d {
            exclude: Some(arena.pose.body),
            ..Default::default()
        })?
        .ok_or("the pose lab requires Baryx")?;
    for ankle in arena.pose.ankles {
        let mut leg = legs.get_mut(ankle)?;
        let origin = leg.target.with_y(2.1);
        if let Some(hit) = ground.cast_ray(origin, Vec3::NEG_Y, 2.1) {
            leg.target = hit.point + Vec3::Y * SOLE;
        }
    }
    Ok(())
}

pub(crate) fn shoulder_mount() -> Vec3 {
    ROBOT + SHOULDER
}

pub(crate) fn arm_pole() -> Vec3 {
    shoulder_mount() + Vec3::new(5.0, 2.0, -1.15)
}

fn beacon_position(time: f32) -> Vec3 {
    let (s, c) = (time * 1.42).sin_cos();
    shoulder_mount() + Vec3::new(1.52 + 0.15 * c, 0.20 + 0.40 * s, 0.40 + 0.30 * c)
}

pub(crate) fn orbit_beacon(
    time: Res<VirtualTime>,
    arena: Res<Arena>,
    mut transforms: Query<&mut Transform>,
) {
    transforms.get_mut(arena.pose.beacon).unwrap().translation =
        beacon_position(time.elapsed_seconds() as f32);
}

fn scarf_step() -> Vec3 {
    Vec3::new(-0.29, -0.94, 0.13).normalize() * SCARF_SEGMENT
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn scarf_bind_tip() -> Vec3 {
    ROBOT + SCARF_ANCHOR + scarf_step() * SCARF_LINKS as f32
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn scarf_max_reach() -> f32 {
    TORSO_CENTER.distance(SCARF_ANCHOR) + SCARF_LINKS as f32 * SCARF_SEGMENT + 0.18
}

fn scarf_chain(
    world: &mut World,
    robot: Entity,
    collider: Entity,
    wind_sensitivity: f32,
) -> [Entity; SCARF_LINKS + 1] {
    let mut parent = robot;
    let joints = std::array::from_fn(|i| {
        let offset = if i == 0 { SCARF_ANCHOR } else { scarf_step() };
        parent = world
            .spawn((Transform::from_translation(offset), ChildOf(parent)))
            .id();
        parent
    });
    world.spawn(SpringBone3d {
        colliders: vec![collider.into()],
        stiffness: 22.0,
        drag: 6.4,
        radius: SCARF_RADIUS,
        wind_sensitivity,
        ..SpringBone3d::new(joints)
    });
    joints
}

fn attach_ribbon(
    world: &mut World,
    robot: Entity,
    joints: [Entity; SCARF_LINKS + 1],
) -> DemoResult<Entity> {
    let step = scarf_step();
    let side = Vec3::Z.cross(step).normalize();
    let normal = step.cross(side).normalize();
    let skeleton = Arc::new(SkeletonAsset::new(
        (0..=SCARF_LINKS)
            .map(|i| SkeletonJoint {
                name: format!("scarf_{i}"),
                parent: i.checked_sub(1).map(|p| p as u32),
                local_transform: Affine3A::from_translation(if i == 0 {
                    SCARF_ANCHOR
                } else {
                    step
                }),
                inverse_bind: Affine3A::from_translation(-SCARF_ANCHOR - step * i as f32),
            })
            .collect(),
    )?);
    let mut positions = Vec::new();
    let mut colors = Vec::new();
    let mut skin = Vec::new();
    let mut indices = Vec::new();
    const SUBDIVISIONS: usize = 4;
    const ROWS: usize = SCARF_LINKS * SUBDIVISIONS;
    for row in 0..=ROWS {
        let distance = row as f32 / SUBDIVISIONS as f32;
        let t = row as f32 / ROWS as f32;
        let center = SCARF_ANCHOR + step * distance;
        let first_joint = row / SUBDIVISIONS;
        let blend = (row % SUBDIVISIONS) as f32 / SUBDIVISIONS as f32;
        for width in [-1.0_f32, -0.78, -0.61, 0.64, 0.79, 1.0] {
            let ripple = (t * 12.0 + width * 2.0).sin() * t * 0.022;
            positions.push(center + side * width * (0.174 - t * 0.038) + normal * ripple);
            let color = if width.abs() >= 0.99 {
                Vec4::new(1.0, 0.40, 0.09, 1.0)
            } else if width.abs() >= 0.75 || row >= ROWS - 1 {
                Vec4::new(0.96, 0.76, 0.44, 1.0)
            } else {
                Vec4::new(0.80, 0.080 + 0.068 * t, 0.042, 1.0)
            };
            colors.push(color);
            skin.push(VertexSkin {
                joints: [
                    first_joint as u16,
                    (first_joint + 1).min(SCARF_LINKS) as u16,
                    0,
                    0,
                ],
                weights: [1.0 - blend, blend, 0.0, 0.0],
            });
        }
        if row < ROWS {
            for col in 0..5 {
                let i = (row * 6 + col) as u32;
                indices.extend([i, i + 6, i + 7, i, i + 7, i + 1]);
            }
        }
    }
    let mesh = MeshAsset::new(
        positions,
        indices,
        MeshAttributes {
            normals: Some(vec![normal; colors.len()]),
            colors: Some(colors),
            skin: Some(skin),
            ..Default::default()
        },
    )?;
    mesh.validate_skin(&skeleton)?;
    let fabric =
        StandardMaterial::from_asset(Arc::new(Material3dAsset::new(Material3dDescriptor {
            roughness: 0.83,
            double_sided: true,
            use_vertex_colors: true,
            ..Default::default()
        })?));
    Ok(world
        .spawn((
            Name::new("Skinned spring-bone scarf"),
            Mesh3d::from_mesh(Arc::new(mesh)),
            MeshSkin3d::new(skeleton, joints)?,
            fabric,
            Transform::IDENTITY,
            ChildOf(robot),
        ))
        .id())
}

pub(crate) const BONE_COUNT: usize = 15;
const DUMMY: Vec3 = Vec3::new(-6.00, 0.55, 4.47);
const DUMMY_DAMPING: Damping3d = Damping3d {
    linear: 0.85,
    angular: 2.9,
};
const DUMMY_MATERIAL: PhysicsMaterial = PhysicsMaterial {
    friction: 0.86,
    restitution: 0.0,
};

#[derive(Clone, Copy)]
#[cfg_attr(
    target_arch = "wasm32",
    expect(dead_code, reason = "native probes inspect these scene handles")
)]
pub(crate) struct Dummy {
    pub(crate) root: Entity,
    pub(crate) bones: [Entity; BONE_COUNT],
    pub(crate) supports: [Entity; 3],
    pub(crate) bind_pose: [PhysicsPose3d; BONE_COUNT],
}

#[derive(Default, Component)]
pub(crate) struct DummyMotion {
    seconds: f32,
    hold_ticks: u8,
}

impl Dummy {
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn proxy_bodies(self, world: &World) -> Option<[Entity; BONE_COUNT]> {
        proxy_bodies(world.resource::<RagdollBodies3d>(), self.bones)
    }

    pub(crate) fn release(self, world: &mut World) {
        world.get_mut::<Ragdoll3d>(self.root).unwrap().mode = RagdollMode::Physical;
    }

    pub(crate) fn reset(self, world: &mut World) {
        world.get_mut::<Ragdoll3d>(self.root).unwrap().mode = RagdollMode::Kinematic;
        world.entity_mut(self.root).insert((
            dummy_pose(0.0),
            Teleport3d,
            DummyMotion {
                hold_ticks: 3,
                ..Default::default()
            },
        ));
    }
}

fn dummy_pose(seconds: f32) -> Transform {
    Transform::from_translation(
        DUMMY + Vec3::new(0.30 * (seconds * 1.8).sin(), 0.0, 0.08 * seconds.sin()),
    )
    .with_rotation(
        Quat::from_rotation_y(0.17 * (seconds * 1.42).sin()) * Quat::from_rotation_z(-0.19),
    )
}

#[cfg(not(target_arch = "wasm32"))]
fn proxy_bodies(
    proxies: &RagdollBodies3d,
    mut bones: [Entity; BONE_COUNT],
) -> Option<[Entity; BONE_COUNT]> {
    for bone in &mut bones {
        *bone = proxies.body(*bone)?;
    }
    Some(bones)
}

pub(crate) fn animate_dummy(
    time: Res<FixedTime>,
    mut rigs: Query<(&Ragdoll3d, &mut DummyMotion, &mut Transform)>,
) {
    for (rig, mut motion, mut transform) in &mut rigs {
        if rig.mode == RagdollMode::Kinematic {
            if motion.hold_ticks > 0 {
                motion.hold_ticks -= 1;
            } else {
                motion.seconds += time.delta().as_secs_f32();
                *transform = dummy_pose(motion.seconds);
            }
        }
    }
}

struct Bone {
    center: Vec3,
    size: Vec3,
    pivot: Vec3,
    parent: usize,
    tilt: f32,
    joint: JointKind3d,
    finish: Finish,
}

pub(crate) fn spawn_dummy(world: &mut World, kit: &Kit) -> DemoResult<Dummy> {
    let supports = [
        kit.solid(
            world,
            Finish::Ink,
            Vec3::new(-5.95, 0.073, 4.32),
            Vec3::new(5.02, 0.146, 4.10),
            FLOOR,
        ),
        kit.solid(
            world,
            Finish::Pale,
            Vec3::new(-5.95, 0.263, 4.27),
            Vec3::new(4.58, 0.34, 3.23),
            FLOOR,
        ),
        kit.solid(
            world,
            Finish::Concrete,
            Vec3::new(-5.95, 0.18, 5.98),
            Vec3::new(4.58, 0.23, 0.60),
            FLOOR,
        ),
    ];
    for x in [-7.98, -4.01] {
        kit.block(
            world,
            None,
            Finish::Orange,
            Vec3::new(x, 0.302, 6.04),
            Vec3::new(0.31, 0.014, 0.38),
        );
    }
    label(
        world,
        None,
        "RAGDOLL",
        Vec3::new(-5.95, 0.211, 6.285),
        0.029,
        Finish::Ink,
        Quat::IDENTITY,
    )?;
    let bind_root = dummy_pose(0.0);
    let root = world
        .spawn((
            Name::new("Articulated impact dummy"),
            Ragdoll3d::default(),
            RigidBody3d::KinematicPosition,
            DummyMotion::default(),
            bind_root,
        ))
        .id();
    let chest = Vec3::new(0.0, 1.77, 0.0);
    let hips = Vec3::Y * 1.31;
    let ball = JointKind3d::Spherical;
    let hinge = JointKind3d::Revolute {
        limits: Some([-0.15, 1.75]),
    };
    let mut spec = vec![
        Bone {
            center: hips,
            size: Vec3::new(0.64, 0.30, 0.42),
            pivot: hips,
            parent: 0,
            tilt: 0.0,
            joint: ball,
            finish: Finish::Ink,
        },
        Bone {
            center: chest,
            size: Vec3::new(0.79, 0.61, 0.46),
            pivot: Vec3::Y * 1.50,
            parent: 0,
            tilt: 0.0,
            joint: ball,
            finish: Finish::Orange,
        },
        Bone {
            center: Vec3::Y * 2.31,
            size: Vec3::new(0.44, 0.40, 0.46),
            pivot: Vec3::Y * 2.10,
            parent: 1,
            tilt: 0.0,
            joint: ball,
            finish: Finish::Pale,
        },
    ];
    for sign in [-1.0, 1.0] {
        let pt = |x, y, z| Vec3::new(sign * x, y, z);
        let base = spec.len();
        spec.extend([
            Bone {
                center: pt(0.53, 1.77, 0.02),
                size: Vec3::new(0.24, 0.45, 0.27),
                pivot: pt(0.43, 1.98, 0.02),
                parent: 1,
                tilt: -sign * 0.30,
                joint: ball,
                finish: Finish::Pale,
            },
            Bone {
                center: pt(0.65, 1.36, 0.095),
                size: Vec3::new(0.215, 0.38, 0.24),
                pivot: pt(0.60, 1.56, 0.05),
                parent: base,
                tilt: -sign * 0.12,
                joint: hinge,
                finish: Finish::Orange,
            },
            Bone {
                center: pt(0.69, 1.105, 0.13),
                size: Vec3::new(0.19, 0.16, 0.22),
                pivot: pt(0.68, 1.18, 0.12),
                parent: base + 1,
                tilt: 0.0,
                joint: ball,
                finish: Finish::Ink,
            },
            Bone {
                center: pt(0.207, 1.00, -0.035),
                size: Vec3::new(0.265, 0.48, 0.29),
                pivot: pt(0.20, 1.24, 0.0),
                parent: 0,
                tilt: -sign * 0.07,
                joint: ball,
                finish: Finish::Pale,
            },
            Bone {
                center: pt(0.243, 0.51, 0.017),
                size: Vec3::new(0.22, 0.44, 0.25),
                pivot: pt(0.229, 0.75, -0.028),
                parent: base + 3,
                tilt: 0.0,
                joint: JointKind3d::Revolute {
                    limits: Some([-1.88, 0.12]),
                },
                finish: Finish::Orange,
            },
            Bone {
                center: pt(0.25, 0.233, 0.13),
                size: Vec3::new(0.26, 0.185, 0.44),
                pivot: pt(0.25, 0.30, 0.026),
                parent: base + 4,
                tilt: 0.0,
                joint: ball,
                finish: Finish::Ink,
            },
        ]);
    }
    let mut bones = [root; BONE_COUNT];
    for (i, bone) in spec.iter().enumerate() {
        let parent = bones[bone.parent];
        let parent_center = if i == 0 {
            Vec3::ZERO
        } else {
            spec[bone.parent].center
        };
        let joint = (i != 0).then(|| PhysicalBoneJoint3d {
            frames: Some([
                PhysicsPose3d::new(bone.pivot - parent_center, Quat::IDENTITY),
                PhysicsPose3d::new(bone.pivot - bone.center, Quat::IDENTITY),
            ]),
            cone_limit: (bone.joint == ball).then_some(1.15),
            ..PhysicalBoneJoint3d::new(parent, bone.joint)
        });
        let rotation = Quat::from_rotation_z(bone.tilt);
        let physical = PhysicalBone3d {
            joint,
            collider_offset: PhysicsPose3d::new(Vec3::ZERO, rotation),
            mass: (bone.size.x * bone.size.y * bone.size.z * 70.0).max(0.38),
            ..PhysicalBone3d::new(
                root,
                PhysicalBoneShape3d::Cuboid {
                    half_extents: bone.size * 0.5,
                },
            )
            .with_damping(DUMMY_DAMPING)
            .with_material(DUMMY_MATERIAL)
        };
        let anchor = world
            .spawn((
                physical,
                Transform::from_translation(bone.center - parent_center),
                ChildOf(parent),
            ))
            .id();
        bones[i] = anchor;
        kit.part(
            world,
            Some(anchor),
            Shape::Bevel,
            bone.finish,
            pose(Vec3::ZERO, bone.size, rotation),
        );
        if i >= 3 {
            let size = bone.size.x * 0.67;
            kit.part(
                world,
                Some(anchor),
                Shape::Cylinder,
                Finish::Alloy,
                pose(
                    bone.pivot - bone.center,
                    Vec3::new(size, bone.size.x * 1.02, size),
                    Quat::from_rotation_z(FRAC_PI_2),
                ),
            );
        }
    }
    kit.part(
        world,
        Some(bones[1]),
        Shape::Bevel,
        Finish::Ink,
        pose(
            Vec3::new(0.0, 0.05, 0.236),
            Vec3::new(0.49, 0.25, 0.05),
            Quat::IDENTITY,
        ),
    );
    for x in [-0.124, 0.124] {
        kit.block(
            world,
            Some(bones[1]),
            Finish::AmberLight,
            Vec3::new(x, 0.05, 0.263),
            Vec3::new(0.066, 0.145, 0.014),
        );
    }
    kit.block(
        world,
        Some(bones[2]),
        Finish::Ink,
        Vec3::new(0.0, 0.024, 0.232),
        Vec3::new(0.32, 0.115, 0.041),
    );
    kit.block(
        world,
        Some(bones[2]),
        Finish::AmberLight,
        Vec3::new(0.0, 0.024, 0.257),
        Vec3::new(0.215, 0.031, 0.015),
    );
    Ok(Dummy {
        root,
        bones,
        supports,
        bind_pose: std::array::from_fn(|index| {
            PhysicsPose3d::new(
                bind_root.transform_point(spec[index].center),
                bind_root.orientation(),
            )
        }),
    })
}

#[cfg(test)]
mod tests {
    use nara::{
        ecs::IntoScheduleConfigs, physics3d::Physics3dPlugin, physics3d::ragdoll::Ragdoll3dPlugin,
        scene::spatial::SpatialPlugin,
    };

    use super::*;
    use crate::STEP;

    #[test]
    fn early_release_configures_all_proxies_before_switching_to_physical() -> DemoResult {
        let mut app = App::new();
        app.add_plugins((SpatialPlugin, Physics3dPlugin::baryx(), Ragdoll3dPlugin))?;
        app.insert_resource(FixedTime::new(STEP)?)?;
        app.add_systems(FixedUpdate, animate_dummy.in_set(FixedUpdateSet::Prepare))?;
        let world = app.world_mut()?;
        let dummy = spawn_dummy(world, &Kit::new()?)?;
        assert!(dummy.proxy_bodies(world).is_none());
        dummy.release(world);

        app.step_fixed(STEP)?;
        let bodies = dummy
            .proxy_bodies(app.world())
            .ok_or("first tick did not initialize ragdoll proxies")?;
        for body in bodies {
            let world = app.world();
            assert_eq!(world.get::<RigidBody3d>(body), Some(&RigidBody3d::Dynamic));
            assert_eq!(world.get::<Damping3d>(body), Some(&DUMMY_DAMPING));
            assert_eq!(world.get::<PhysicsMaterial>(body), Some(&DUMMY_MATERIAL));
        }

        app.step_fixed(STEP)?;
        assert_eq!(dummy.proxy_bodies(app.world()), Some(bodies));
        for body in bodies {
            let world = app.world();
            assert_eq!(world.get::<RigidBody3d>(body), Some(&RigidBody3d::Dynamic));
            assert_eq!(world.get::<Damping3d>(body), Some(&DUMMY_DAMPING));
            assert_eq!(world.get::<PhysicsMaterial>(body), Some(&DUMMY_MATERIAL));
        }
        Ok(())
    }
}
