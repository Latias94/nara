use nara_app::{App, FixedTime};
use nara_core::{Quat, Vec3};
use nara_physics3d::{
    CharacterConfig3d, CharacterController3d, CharacterMotor3d, CharacterState3d, Collider3d,
    CompoundCollider3d, Physics3dPlugin, PhysicsPose3d, PhysicsQueryFilter3d, PhysicsWorld3d,
    RigidBody3d, Velocity3d,
};
use nara_scene::spatial::Transform;

const STEP: std::time::Duration = FixedTime::DEFAULT_TIMESTEP;

fn floor(second_height: Option<f32>) -> App {
    let mut app = App::new();
    app.add_plugin(Physics3dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let slab = |half_width| Collider3d::Cuboid {
        half_extents: Vec3::new(half_width, 0.5, 8.),
    };
    if let Some(height) = second_height {
        for (x, y) in [(8., 0.), (24., height)] {
            world.spawn((
                CompoundCollider3d::new([(PhysicsPose3d::IDENTITY, slab(8.))]).unwrap(),
                Transform::from_xyz(x, y - 0.5, 8.),
            ));
        }
    } else {
        world.spawn((slab(16.), Transform::from_xyz(16., -0.5, 8.)));
    }
    app.step_fixed(STEP).unwrap();
    app
}

#[test]
fn capsule_crosses_chunk_seam_without_autostep() {
    let controller = CharacterController3d::new(
        &Collider3d::CapsuleY {
            half_height: 0.5,
            radius: 0.5,
        },
        CharacterConfig3d {
            autostep: None,
            ..Default::default()
        },
    )
    .unwrap();
    let sweep = |split| {
        let app = floor(split);
        let physics = app.world().resource::<PhysicsWorld3d>();
        let mut pos = Vec3::new(14., 1.02, 8.);
        (0..40)
            .map(|_| {
                let movement = physics
                    .move_character(
                        &controller,
                        PhysicsPose3d::new(pos, Quat::IDENTITY),
                        Vec3::new(0.1, -0.04, 0.),
                        STEP,
                        PhysicsQueryFilter3d::default(),
                    )
                    .unwrap();
                assert!(
                    movement.grounded && movement.wall_normal.is_none(),
                    "{pos:?} {movement:?}"
                );
                pos += movement.translation;
                (pos, movement.ground_normal.unwrap())
            })
            .collect::<Vec<_>>()
    };
    let reference = sweep(None);
    assert!(reference.last().unwrap().0.x > 17.9);
    for ((pos, normal), (expected, up)) in sweep(Some(0.)).into_iter().zip(reference) {
        assert!(up.abs_diff_eq(Vec3::Y, 1e-4));
        assert!(pos.abs_diff_eq(expected, 1e-3), "{pos:?} vs {expected:?}");
        assert!(normal.abs_diff_eq(up, 1e-3), "{pos:?} {normal:?} vs {up:?}");
    }
}

fn roll(second_height: Option<f32>) -> Vec<(Vec3, Vec3)> {
    let mut app = floor(second_height);
    let ball = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Sphere { radius: 0.5 },
            Transform::from_xyz(14., 0.5, 8.),
            Velocity3d {
                linear: Vec3::X * 4.,
                angular: Vec3::NEG_Z * 8.,
            },
        ))
        .id();
    (0..60)
        .map(|_| {
            app.step_fixed(STEP).unwrap();
            let world = app.world();
            (
                world
                    .resource::<PhysicsWorld3d>()
                    .body_pose(ball)
                    .unwrap()
                    .translation,
                world.get::<Velocity3d>(ball).unwrap().linear,
            )
        })
        .collect::<Vec<_>>()
}

#[test]
fn raised_chunk_preserves_real_edge_impulses() {
    let trace = roll(Some(0.25));
    assert!(
        trace
            .iter()
            .any(|(pos, velocity)| pos.x < 16. && velocity.x < 3.)
    );
}

#[test]
fn rolling_sphere_crosses_chunk_seam_without_kick_or_snag() {
    let reference = roll(None);
    assert!(reference.last().unwrap().0.x > 17.5);
    for ((pos, velocity), (expected, speed)) in roll(Some(0.)).into_iter().zip(reference) {
        assert!(pos.abs_diff_eq(expected, 1e-3), "{pos:?} vs {expected:?}");
        assert!(
            velocity.abs_diff_eq(speed, 1e-3),
            "{pos:?} {velocity:?} vs {speed:?}"
        );
    }
}

#[test]
fn motor_observes_chunk_publication_on_the_next_tick() {
    let mut app = App::new();
    app.add_plugin(Physics3dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let actor = world
        .spawn((
            CharacterMotor3d::default(),
            Collider3d::Sphere { radius: 0.5 },
            Transform::from_xyz(8., 0.51, 8.),
        ))
        .id();
    let chunk = world
        .spawn((
            CompoundCollider3d::new([(
                PhysicsPose3d::IDENTITY,
                Collider3d::Cuboid {
                    half_extents: Vec3::new(8., 0.5, 8.),
                },
            )])
            .unwrap(),
            Transform::from_xyz(8., -0.5, 8.),
        ))
        .id();
    let support = |app: &App| {
        app.world()
            .get::<CharacterState3d>(actor)
            .unwrap()
            .movement
            .unwrap()
            .unwrap()
            .ground_entity
    };
    app.step_fixed(STEP).unwrap();
    assert_eq!(support(&app), None);
    assert!(
        app.world()
            .resource::<PhysicsWorld3d>()
            .body_pose(chunk)
            .is_some()
    );
    app.step_fixed(STEP).unwrap();
    assert_eq!(support(&app), Some(chunk));
}

#[cfg(feature = "rapier")]
#[test]
fn joint_disabling_previous_support_keeps_the_other_slabs_manifold() {
    use nara_physics3d::{Joint3d, JointKind3d};
    let run = |compound_support: bool| {
        let mut app = App::new();
        app.add_plugin(Physics3dPlugin::rapier()).unwrap();
        let world = app.world_mut().unwrap();
        let slab = Collider3d::cuboid(Vec3::new(16., 1., 16.));
        let compound = CompoundCollider3d::new([(PhysicsPose3d::IDENTITY, slab.clone())]).unwrap();
        // A plain cuboid is ineligible for seam suppression and supplies the reference impulse.
        let mut support = world.spawn(Transform::from_xyz(8., -0.5, 8.));
        if compound_support {
            support.insert(compound.clone());
        } else {
            support.insert(slab);
        }
        let a = support.id();
        world.spawn((compound, Transform::from_xyz(24., -0.5, 8.)));
        let ball = world
            .spawn((
                RigidBody3d::Dynamic,
                Collider3d::sphere(0.5),
                Transform::from_xyz(15.97, 0.5, 8.),
            ))
            .id();
        app.step_fixed(STEP).unwrap();
        let world = app.world_mut().unwrap();
        let physics = world.resource::<PhysicsWorld3d>();
        assert!(
            physics
                .contacts_with(ball)
                .iter()
                .any(|pair| pair.a == a || pair.b == a)
        );
        let joint = world
            .spawn(Joint3d::new(
                ball,
                a,
                JointKind3d::Spring {
                    rest_length: 8.,
                    stiffness: 0.001,
                    damping: 0.001,
                },
            ))
            .id();
        world.entity_mut(ball).insert(Velocity3d {
            linear: Vec3::X * 4.,
            angular: Vec3::NEG_Z * 8.,
        });
        app.step_fixed(STEP).unwrap();
        assert!(
            app.world()
                .resource::<PhysicsWorld3d>()
                .contains_joint(joint)
        );
        app.world().get::<Velocity3d>(ball).unwrap().linear
    };
    let reference = run(false);
    assert!(reference.y > -0.1, "{reference:?}");
    assert!(run(true).abs_diff_eq(reference, 1e-5));
}
