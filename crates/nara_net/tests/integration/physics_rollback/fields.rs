//! Mutate one field between ticks. Waiting for the next solver step can mask a missing
//! digest input, particularly for impulses, one-shot flags and controller settings.
use super::*;
use nara_app::App;
use nara_ecs::{Component, Entity};
use nara_input::InputPlugin;

fn check<T: Component>(
    runner: &mut RollbackWorldRunner,
    e: Entity,
    before: T,
    after: T,
    label: &str,
) {
    runner
        .app_mut()
        .world_mut()
        .unwrap()
        .entity_mut(e)
        .insert(before);
    let original = runner.canonical_digest().unwrap();
    let checkpoint = runner.capture_checkpoint().unwrap();
    runner
        .app_mut()
        .world_mut()
        .unwrap()
        .entity_mut(e)
        .insert(after);
    assert_ne!(original, runner.canonical_digest().unwrap(), "{label}");
    runner.restore_checkpoint(&checkpoint).unwrap();
    assert_eq!(
        original,
        runner.canonical_digest().unwrap(),
        "restore {label}"
    );
}

macro_rules! changes {
    ($r:ident,$e:ident,$base:expr, $($($key:ident).+ = $value:expr),+ $(,)?) => {{
        let base = $base;
        $(
            let mut changed = Clone::clone(&base);
            changed.$($key).+ = $value;
            check(&mut $r, $e, Clone::clone(&base), changed,
                concat!(stringify!($base), ".", stringify!($($key).+)));
        )+
    }};
}

#[cfg(feature = "physics-2d")]
#[test]
fn pending_2d_fields_change_the_digest_and_restore() {
    use nara_core::Vec2;
    use nara_physics2d::*;
    let mut app = App::new();
    app.add_plugins((InputPlugin, Physics2dPlugin)).unwrap();
    let world = app.world_mut().unwrap();
    let a = world.spawn((identity(1), RigidBody2d::Dynamic)).id();
    let b = world.spawn((identity(2), RigidBody2d::Dynamic)).id();
    let c = world.spawn((identity(3), RigidBody2d::Dynamic)).id();
    let mut r = RollbackWorldRunner::new(app).unwrap();
    check(
        &mut r,
        a,
        GravityScale2d(1.),
        GravityScale2d(0.3),
        "gravity",
    );
    check(&mut r, a, Dominance2d(1), Dominance2d(-1), "dominance");
    check(
        &mut r,
        a,
        RigidBody2d::Dynamic,
        RigidBody2d::KinematicPosition,
        "mode",
    );
    changes!(
        r,
        a,
        CollisionGroups2d::default(),
        memberships = CollisionLayerMask(8),
        filters = CollisionLayerMask(16)
    );
    changes!(r, a, Velocity2d::default(), linear = Vec2::X, angular = 1.0);
    changes!(
        r,
        a,
        ExternalForce2d::default(),
        force = Vec2::X,
        torque = 1.0
    );
    changes!(
        r,
        a,
        ExternalImpulse2d::default(),
        impulse = Vec2::X,
        torque_impulse = 1.0
    );
    changes!(
        r,
        a,
        ExternalForceAtPoint2d::default(),
        force = Vec2::X,
        point = Vec2::Y
    );
    changes!(
        r,
        a,
        ExternalImpulseAtPoint2d::default(),
        impulse = Vec2::X,
        point = Vec2::Y
    );
    changes!(r, a, Damping2d::default(), linear = 0.8, angular = 0.8);
    changes!(
        r,
        a,
        PhysicsMaterial::default(),
        friction = 0.73,
        restitution = 0.73
    );
    changes!(
        r,
        a,
        MassProperties2d::default(),
        mass = ColliderMass2d::Mass(1.),
        center_of_mass = Some(Vec2::X)
    );
    changes!(
        r,
        a,
        PhysicsArea2d::default(),
        priority = 7,
        affected_layers = CollisionLayerMask(8),
        gravity_mode = PhysicsAreaOverrideMode::Replace,
        linear_damping_mode = PhysicsAreaOverrideMode::Replace,
        angular_damping_mode = PhysicsAreaOverrideMode::Replace,
        point_gravity = Some(PointGravity2d::default()),
        buoyancy = Some(Buoyancy2d::default()),
        gravity = Some(Vec2::X),
        wind_acceleration = Vec2::X,
        linear_damping = Some(0.5),
        angular_damping = Some(0.5),
        enabled = false
    );
    changes!(
        r,
        a,
        Joint2d::new(a, b, JointKind2d::Fixed),
        first = c,
        second = c,
        first_frame.translation = Vec2::X,
        second_frame.translation = Vec2::Y,
        contacts_enabled = true,
        kind = JointKind2d::Revolute {
            limits: Some([-1., 1.])
        }
    );
    changes!(
        r,
        a,
        CharacterMotor2d::default(),
        velocity = Vec2::X,
        filter.exclude = Some(b),
        filter.include_sensors = true,
        filter.groups = Some(CollisionGroups2d::default())
    );
    for label in ["sensor", "ccd", "teleport"] {
        let original = r.canonical_digest().unwrap();
        let checkpoint = r.capture_checkpoint().unwrap();
        let mut entity = r.app_mut().world_mut().unwrap().entity_mut(c);
        match label {
            "sensor" => entity.insert(Sensor2d),
            "ccd" => entity.insert(Ccd2d),
            _ => entity.insert(Teleport2d),
        };
        assert_ne!(original, r.canonical_digest().unwrap(), "{label}");
        r.restore_checkpoint(&checkpoint).unwrap();
        assert_eq!(original, r.canonical_digest().unwrap());
    }
    check(
        &mut r,
        a,
        Collider2d::circle(1.),
        Collider2d::circle(2.),
        "radius",
    );
    changes!(
        r,
        a,
        LockedAxes2d::default(),
        lock_translation_x = true,
        lock_translation_y = true,
        lock_rotation = true
    );
    changes!(
        r,
        a,
        OneWayCollider2d::default(),
        normal = Vec2::X,
        surface_tolerance = 0.2
    );
    changes!(
        r,
        a,
        OneWayPassThrough2d::default(),
        remaining_seconds = 0.3,
        ignored_platforms = vec![b]
    );
    changes!(
        r,
        a,
        CharacterMotor2d::default(),
        mode = CharacterMotorMode2d::TopDown { margin: 0.2 },
        mode = CharacterMotorMode2d::Platformer(PlatformerConfig::default())
    );
    check(
        &mut r,
        a,
        TopDownCharacter::new(Collider2d::circle(0.5), 0.01).unwrap(),
        TopDownCharacter::new(Collider2d::circle(0.5), 0.02).unwrap(),
        "top-down margin",
    );
    check(
        &mut r,
        a,
        PlatformerCharacter::new(Collider2d::circle(0.5), Default::default()).unwrap(),
        PlatformerCharacter::new(Collider2d::circle(0.6), Default::default()).unwrap(),
        "platformer hull",
    );
    changes!(
        r,
        a,
        CharacterState2d::default(),
        movement = Some(Ok(CharacterMovement2d::Platformer(PlatformerMovement {
            grounded: true,
            ..Default::default()
        })))
    );
}

#[cfg(feature = "physics-3d")]
#[test]
fn pending_3d_fields_change_the_digest_and_restore() {
    use nara_core::Vec3;
    use nara_physics3d::*;
    let mut app = App::new();
    app.add_plugins((InputPlugin, Physics3dPlugin)).unwrap();
    let world = app.world_mut().unwrap();
    let a = world.spawn((identity(1), RigidBody3d::Dynamic)).id();
    let b = world.spawn((identity(2), RigidBody3d::Dynamic)).id();
    let c = world.spawn((identity(3), RigidBody3d::Dynamic)).id();
    let mut r = RollbackWorldRunner::new(app).unwrap();
    check(
        &mut r,
        a,
        GravityScale3d(1.),
        GravityScale3d(0.3),
        "gravity",
    );
    check(&mut r, a, Dominance3d(1), Dominance3d(-1), "dominance");
    check(
        &mut r,
        a,
        RigidBody3d::Dynamic,
        RigidBody3d::KinematicPosition,
        "mode",
    );
    changes!(
        r,
        a,
        CollisionGroups3d::default(),
        memberships = CollisionLayerMask(8),
        filters = CollisionLayerMask(16)
    );
    changes!(
        r,
        a,
        Velocity3d::default(),
        linear = Vec3::X,
        angular = Vec3::Z
    );
    changes!(
        r,
        a,
        ExternalForce3d::default(),
        force = Vec3::X,
        torque = Vec3::Z
    );
    changes!(
        r,
        a,
        ExternalImpulse3d::default(),
        impulse = Vec3::X,
        torque_impulse = Vec3::Z
    );
    changes!(
        r,
        a,
        ExternalForceAtPoint3d::default(),
        force = Vec3::X,
        point = Vec3::Y
    );
    changes!(
        r,
        a,
        ExternalImpulseAtPoint3d::default(),
        impulse = Vec3::X,
        point = Vec3::Y
    );
    changes!(r, a, Damping3d::default(), linear = 0.8, angular = 0.8);
    changes!(
        r,
        a,
        PhysicsMaterial::default(),
        friction = 0.73,
        restitution = 0.73
    );
    changes!(
        r,
        a,
        MassProperties3d::default(),
        mass = ColliderMass3d::Mass(1.),
        center_of_mass = Some(Vec3::X)
    );
    changes!(
        r,
        a,
        PhysicsArea3d::default(),
        priority = 7,
        affected_layers = CollisionLayerMask(8),
        gravity_mode = PhysicsAreaOverrideMode::Replace,
        linear_damping_mode = PhysicsAreaOverrideMode::Replace,
        angular_damping_mode = PhysicsAreaOverrideMode::Replace,
        point_gravity = Some(PointGravity3d::default()),
        buoyancy = Some(Buoyancy3d::default()),
        gravity = Some(Vec3::X),
        wind_acceleration = Vec3::X,
        linear_damping = Some(0.5),
        angular_damping = Some(0.5),
        enabled = false
    );
    changes!(
        r,
        a,
        Joint3d::new(a, b, JointKind3d::Fixed),
        first = c,
        second = c,
        first_frame.translation = Vec3::X,
        second_frame.translation = Vec3::Y,
        contacts_enabled = true,
        kind = JointKind3d::Revolute {
            limits: Some([-1., 1.])
        }
    );
    changes!(
        r,
        a,
        CharacterMotor3d::default(),
        velocity = Vec3::X,
        filter.exclude = Some(b),
        filter.include_sensors = true,
        filter.groups = Some(CollisionGroups3d::default())
    );
    for label in ["sensor", "ccd", "teleport"] {
        let original = r.canonical_digest().unwrap();
        let checkpoint = r.capture_checkpoint().unwrap();
        let mut entity = r.app_mut().world_mut().unwrap().entity_mut(c);
        match label {
            "sensor" => entity.insert(Sensor3d),
            "ccd" => entity.insert(Ccd3d),
            _ => entity.insert(Teleport3d),
        };
        assert_ne!(original, r.canonical_digest().unwrap(), "{label}");
        r.restore_checkpoint(&checkpoint).unwrap();
        assert_eq!(original, r.canonical_digest().unwrap());
    }
    check(
        &mut r,
        a,
        Collider3d::Sphere { radius: 1. },
        Collider3d::Sphere { radius: 2. },
        "radius",
    );
    let mut digest = |mask: Option<[u8; 2]>| {
        r.app_mut()
            .world_mut()
            .unwrap()
            .entity_mut(a)
            .insert(Collider3d::Heightfield {
                rows: 4,
                columns: 4,
                heights: std::sync::Arc::from([0.; 16]),
                scale: Vec3::ONE,
                holes: mask.map(std::sync::Arc::from),
            });
        r.canonical_digest().unwrap()
    };
    let solid = digest(None);
    assert_eq!(solid, digest(Some([0, 0])));
    assert_eq!(solid, digest(Some([0, 0xfe])));
    assert_ne!(solid, digest(Some([0, 1])));
    assert_eq!(digest(Some([0, 1])), digest(Some([0, 0xff])));
    let field = |byte| Collider3d::Heightfield {
        rows: 3,
        columns: 3,
        heights: std::sync::Arc::from([0.; 9]),
        scale: Vec3::ONE,
        holes: Some(std::sync::Arc::from([byte])),
    };
    check(&mut r, a, field(1), field(2), "heightfield cell mask");
    changes!(
        r,
        a,
        LockedAxes3d::default(),
        lock_translation_x = true,
        lock_translation_y = true,
        lock_translation_z = true,
        lock_rotation_x = true,
        lock_rotation_y = true,
        lock_rotation_z = true
    );
    changes!(
        r,
        a,
        Joint3d::new(a, b, JointKind3d::Fixed),
        local_axis = Vec3::Z,
        cone_limit = Some(0.2)
    );
    changes!(
        r,
        a,
        StepForce3d::default(),
        force = Vec3::X,
        torque = Vec3::Y
    );
    changes!(
        r,
        a,
        Sleeping3d::default(),
        sleeping = true,
        can_sleep = false
    );
    changes!(
        r,
        a,
        JointMotor3d::default(),
        target_pos = 1.,
        target_vel = 1.,
        stiffness = 1.,
        damping = 1.,
        max_force = 1.
    );
    changes!(
        r,
        a,
        CharacterMotor3d::default(),
        config.margin = 0.24,
        config.up = Vec3::X,
        config.character_mass = Some(32.),
        config.push_dynamic_bodies = true,
        config.autostep = Some(CharacterAutostep3d {
            max_height: 0.5,
            min_width: 0.2,
            include_dynamic_bodies: true
        }),
        config.max_slope_climb_angle = 0.3,
        config.min_slope_slide_angle = 0.4,
        config.snap_to_ground = Some(0.6),
        gravity_scale = Some(0.4),
        filter.exclude_entities = [Some(c), None, None, None]
    );
    check(
        &mut r,
        a,
        CharacterController3d::new(&Collider3d::Sphere { radius: 0.5 }, Default::default())
            .unwrap(),
        CharacterController3d::new(&Collider3d::Sphere { radius: 0.6 }, Default::default())
            .unwrap(),
        "character hull",
    );
    check(
        &mut r,
        a,
        PhysicsBodyOwner3d(b),
        PhysicsBodyOwner3d(c),
        "owner",
    );
    check(
        &mut r,
        a,
        ColliderOffset3d(PhysicsPose3d::IDENTITY),
        ColliderOffset3d(PhysicsPose3d::new(Vec3::X, nara_core::Quat::IDENTITY)),
        "offset",
    );
    changes!(
        r,
        a,
        CharacterState3d::default(),
        movement = Some(Ok(CharacterMovement3d {
            grounded: true,
            ..Default::default()
        }))
    );
    changes!(
        r,
        a,
        VehicleInput3d::default(),
        throttle = 1.,
        steering = 1.,
        brake = 1.,
        handbrake = 1.
    );
    changes!(
        r,
        a,
        RaycastVehicle3d::default(),
        enabled = false,
        max_steering_angle = 0.19,
        ground_layers = CollisionLayerMask(4),
        anti_roll_stiffness = 0.33
    );
    changes!(
        r,
        a,
        VehicleWheel3d::default(),
        mount = Vec3::Y,
        radius = 0.93,
        axle = 9,
        steerable = true,
        rest_length = 0.6,
        max_compression = 0.43,
        max_droop = 0.89,
        spring_stiffness = 50.,
        compression_damping = 3.,
        rebound_damping = 5.,
        max_suspension_force = 110.,
        drive_force = 5.,
        brake_force = 6.,
        handbrake_force = 9.,
        longitudinal_grip = 0.98,
        lateral_grip = 0.75,
        peak_slip_angle = 0.44,
        sliding_grip = 0.38
    );
    changes!(
        r,
        a,
        VehicleWheelState3d::default(),
        active = true,
        spin_angle = 0.8,
        normal_load = 23.,
        suspension_length = 0.2,
        steering_angle = 0.34,
        angular_speed = 1.5,
        contact = Some(RayHit3d {
            entity: b,
            point: Vec3::Y,
            normal: Vec3::Z,
            distance: 3.
        })
    );
}

#[cfg(feature = "physics-2d")]
#[test]
fn custom_gravity_policy_changes_digest_even_at_the_default_acceleration() {
    use nara_physics2d::{Physics2dPlugin, PhysicsWorld2d};
    let mut app = App::new();
    app.add_plugins((InputPlugin, Physics2dPlugin)).unwrap();
    let mut runner = RollbackWorldRunner::new(app).unwrap();
    let before = runner.canonical_digest().unwrap();
    let checkpoint = runner.capture_checkpoint().unwrap();
    let mut physics = runner
        .app_mut()
        .world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld2d>();
    let gravity = physics.gravity();
    physics.set_gravity(gravity).unwrap();
    assert_ne!(before, runner.canonical_digest().unwrap());
    runner.restore_checkpoint(&checkpoint).unwrap();
    assert_eq!(before, runner.canonical_digest().unwrap());
}

#[cfg(all(feature = "physics-2d", feature = "physics-3d"))]
#[test]
fn both_plugins_checkpoint_the_same_contact_material() {
    use nara_physics2d::{Physics2dPlugin, PhysicsMaterial};
    use nara_physics3d::Physics3dPlugin;
    let mut app = App::new();
    app.add_plugins((InputPlugin, Physics2dPlugin, Physics3dPlugin))
        .unwrap();
    let e = app.world_mut().unwrap().spawn(identity(1)).id();
    let mut runner = RollbackWorldRunner::new(app).unwrap();
    let base: nara_physics3d::PhysicsMaterial = PhysicsMaterial::default();
    assert_eq!(base, PhysicsMaterial::new(0.5, 0.));
    changes!(runner, e, base, friction = 0.7, restitution = 0.1);
}
