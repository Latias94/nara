use crate::Water3d;
use nara_app::FixedTime;
use nara_core::{Quat, Vec2};
use nara_physics3d::{Collider3d, Physics3dPlugin, PhysicsWorld3d};

use super::*;
use nara_scene::spatial::Transform;

#[test]
fn fft_buoyancy_samples_the_resolved_wind_and_integrated_clock() {
    use nara_core::Affine3A;
    use nara_render_data_3d::HydrologyWaterBody3d;
    use nara_scene::{
        EnvironmentFrame3d, EnvironmentHistory3d, WindPhase3d, WorldWind3d,
        spatial::wind3d::EnvironmentSnapshot3d,
    };

    let mut world = nara_ecs::World::new();
    let water = Water3d {
        infinite_ocean: true,
        wave_model: crate::WaterWaveModel::FftSpectrum(crate::OceanSpectrumConfig::default()),
        ..Default::default()
    };
    let point = Vec3::new(0.5, 0.0, 1.25);
    let wind = WorldWind3d {
        direction: Vec2::X,
        speed: 8.0,
        ..Default::default()
    };
    let phase = WindPhase3d::at_time(&wind, 3.0);
    world.spawn(wind);
    world.insert_resource(phase);
    let mut field = HydrologyField3d::default();
    for (speed, seconds) in [(8.0, 3.0), (4.0, 7.0)] {
        let expected_wind = WorldWind3d { speed, ..wind };
        if speed != wind.speed {
            world.insert_resource(EnvironmentHistory3d::new(EnvironmentFrame3d {
                wind: expected_wind,
                wind_phase: WindPhase3d::at_time(&expected_wind, seconds),
                ..Default::default()
            }));
        }
        let environment = EnvironmentSnapshot3d::capture(&world);
        let (time, wind) = water.environment_inputs(environment, 99.0);
        field.rebuild(
            [],
            [HydrologyWaterBody3d {
                water,
                world_from_local: Affine3A::IDENTITY,
                origin_offset: [0.0; 3],
                seconds: time,
                wind,
            }],
            environment.current(99.0),
        );
        let sample = field.sample_with_vertical_speed(point.as_dvec3().to_array());
        let expected = water.sample_transformed_surface_with_wind(
            Affine3A::IDENTITY,
            Vec2::new(point.x, point.z),
            seconds,
            Some(expected_wind),
        );
        let (sample, vertical) = sample.unwrap();
        let expected = expected.unwrap();
        assert_eq!(sample.surface_y, f64::from(expected.height));
        assert_eq!(
            Vec3::new(sample.flow_velocity.x, vertical, sample.flow_velocity.y),
            expected.velocity
        );
    }
}

#[test]
fn excluded_probe_falls_freely_while_one_tenth_meter_outside_floats() {
    use crate::{WaterExclusion3d, WaterExclusionShape3d};
    for shape in [
        WaterExclusionShape3d::Box {
            half_extents: Vec3::ONE,
        },
        WaterExclusionShape3d::Cylinder {
            radius: 1.0,
            half_height: 1.0,
        },
    ] {
        let mut app = App::new();
        // This first-tick assertion requires the spatial schedule to publish water
        // and apply buoyancy before the physics step.
        app.add_plugin(nara_scene::spatial::SpatialPlugin).unwrap();
        app.add_plugin(Physics3dPlugin).unwrap();
        crate::hydrology::install(&mut app).unwrap();
        install(&mut app).unwrap();
        let world = app.world_mut().unwrap();
        world.spawn(
            Water3d::default()
                .with_infinite_ocean(true)
                .with_wave_amplitude(0.0),
        );
        let center = Vec3::new(17.0, -0.75, 22.0);
        let rotation = Quat::from_rotation_y(0.7);
        world.spawn((
            WaterExclusion3d {
                shape,
                ..Default::default()
            },
            Transform {
                translation: center,
                rotation,
                scale: Vec3::new(2.0, 1.0, 0.5),
            },
        ));
        let [dry, wet, control] = [1.9, 2.1, 4.0].map(|x| {
            world
                .spawn((
                    Transform::from_translation(center + rotation * Vec3::X * x),
                    RigidBody3d::Dynamic,
                    Collider3d::Cuboid {
                        half_extents: Vec3::splat(0.025),
                    },
                    MassProperties3d::mass(1.0),
                    WaterFloater3d {
                        enabled: x < 4.0,
                        ..Default::default()
                    },
                ))
                .id()
        });
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        let velocity = |entity| app.world().get::<Velocity3d>(entity).unwrap().linear;
        assert!(velocity(control).y < 0.0);
        assert_eq!(velocity(dry), velocity(control));
        assert!(velocity(wet).y > 0.0);
    }
}

fn run_hull(water: Water3d, start: Vec3, drift: Vec3, steps: usize) -> (Vec3, Quat, Velocity3d) {
    let mut app = App::new();
    app.add_plugin(Physics3dPlugin).unwrap();
    crate::hydrology::install(&mut app).unwrap();
    install(&mut app).unwrap();
    let world = app.world_mut().unwrap();
    world.spawn(water);
    let hull = world
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Cuboid {
                half_extents: Vec3::new(0.6, 0.1, 0.6),
            },
            MassProperties3d::mass(1.0),
            Transform::from_translation(start),
            Velocity3d {
                linear: drift,
                angular: Vec3::ZERO,
            },
            WaterFloater3d {
                linear_drag: 12.0,
                angular_drag: 2.0,
                ..WaterFloater3d::hull_box(Vec3::splat(0.55), -0.1)
            },
        ))
        .id();
    for _ in 0..steps {
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    }
    let world = app.world();
    let pose = world.resource::<PhysicsWorld3d>().body_pose(hull).unwrap();
    (
        pose.translation,
        pose.rotation,
        *world.get::<Velocity3d>(hull).unwrap(),
    )
}

#[test]
fn dropped_hull_reaches_its_equilibrium_draft() {
    let (position, _, velocity) = run_hull(
        Water3d {
            wave_amplitude: 0.0,
            ..Default::default()
        },
        Vec3::Y * 2.0,
        Vec3::ZERO,
        420,
    );
    let equilibrium = 0.1 - 9.81 / WaterFloater3d::default().buoyancy_force;
    assert!((position.y - equilibrium).abs() < 0.01, "{position:?}");
    assert!(velocity.linear.length() < 0.01, "{velocity:?}");
}

#[test]
fn probes_pitch_and_roll_toward_the_wave_normal() {
    let water = Water3d {
        wave_speed: 0.0,
        wave_amplitude: 0.3,
        ..Default::default()
    };
    let (position, rotation, _) = run_hull(water, Vec3::Y, Vec3::ZERO, 420);
    let expected = water
        .sample_surface(Vec2::new(position.x, position.z), 0.0)
        .normal;
    let head = rotation * Vec3::Y;
    assert!(
        expected.x.abs() > 0.05 && expected.z.abs() > 0.05,
        "{expected:?}"
    );
    assert!(
        head.x * expected.x > 0.0 && head.z * expected.z > 0.0,
        "{head:?} vs {expected:?}"
    );
    assert!(head.dot(expected) > 0.998, "{head:?} vs {expected:?}");
}

#[test]
fn water_drag_damps_horizontal_drift() {
    let (position, _, velocity) = run_hull(
        Water3d {
            wave_amplitude: 0.0,
            ..Default::default()
        },
        -Vec3::Y * 0.2,
        Vec3::X * 3.0,
        180,
    );
    assert!((0.05..1.0).contains(&position.x), "{position:?}");
    assert!(velocity.linear.x.abs() < 0.025, "{velocity:?}");
}

#[test]
fn user_external_force_replacement_and_removal_preserve_buoyancy() {
    use nara_physics3d::ExternalForce3d;

    let mut app = App::new();
    app.add_plugin(Physics3dPlugin).unwrap();
    crate::hydrology::install(&mut app).unwrap();
    install(&mut app).unwrap();
    let world = app.world_mut().unwrap();
    world.spawn(Water3d {
        wave_amplitude: 0.0,
        ..Default::default()
    });
    let hull = world
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Cuboid {
                half_extents: Vec3::new(0.6, 0.1, 0.6),
            },
            MassProperties3d::mass(1.0),
            Transform::from_translation(Vec3::new(0.0, -0.2, 0.0)),
            ExternalForce3d {
                force: Vec3::new(4.0, 0.0, 0.0),
                torque: Vec3::ZERO,
            },
            WaterFloater3d {
                linear_drag: 12.0,
                angular_drag: 2.0,
                ..WaterFloater3d::hull_box(Vec3::splat(0.55), -0.1)
            },
        ))
        .id();

    for _ in 0..30 {
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    }
    // User ExternalForce3d must remain completely untouched by buoyancy.
    assert_eq!(
        app.world().get::<ExternalForce3d>(hull).unwrap().force,
        Vec3::new(4.0, 0.0, 0.0)
    );
    // Replace user ExternalForce3d, disable floater, and verify user force is not corrupted.
    app.world_mut()
        .unwrap()
        .entity_mut(hull)
        .insert(ExternalForce3d {
            force: Vec3::new(-2.0, 0.0, 0.0),
            torque: Vec3::ZERO,
        });
    app.world_mut()
        .unwrap()
        .get_mut::<WaterFloater3d>(hull)
        .unwrap()
        .enabled = false;
    for _ in 0..20 {
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    }
    assert_eq!(
        app.world().get::<ExternalForce3d>(hull).unwrap().force,
        Vec3::new(-2.0, 0.0, 0.0)
    );
    let vx_after_disable = app.world().get::<Velocity3d>(hull).unwrap().linear.x;
    let vy_after_disable = app.world().get::<Velocity3d>(hull).unwrap().linear.y;
    assert!(
        vy_after_disable < -1.0,
        "disabled floater must sink: {vy_after_disable}"
    );

    // Remove ExternalForce3d and re-enable buoyancy; hull must float back to equilibrium.
    app.world_mut()
        .unwrap()
        .entity_mut(hull)
        .remove::<ExternalForce3d>();
    app.world_mut()
        .unwrap()
        .get_mut::<WaterFloater3d>(hull)
        .unwrap()
        .enabled = true;
    for _ in 0..300 {
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    }
    let pose = app
        .world()
        .resource::<PhysicsWorld3d>()
        .body_pose(hull)
        .unwrap();
    let equilibrium = 0.1 - 9.81 / WaterFloater3d::default().buoyancy_force;
    assert!(
        (pose.translation.y - equilibrium).abs() < 0.02,
        "re-enabled buoyancy should recover equilibrium (vx_before={vx_after_disable}): {pose:?}"
    );
}

#[test]
fn removing_floater_immediately_stops_water_force() {
    let mut app = App::new();
    app.add_plugin(Physics3dPlugin).unwrap();
    crate::hydrology::install(&mut app).unwrap();
    install(&mut app).unwrap();
    let world = app.world_mut().unwrap();
    world.spawn(Water3d {
        wave_amplitude: 0.0,
        ..Default::default()
    });
    let hull = world
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Cuboid {
                half_extents: Vec3::new(0.6, 0.1, 0.6),
            },
            MassProperties3d::mass(1.0),
            Transform::from_translation(Vec3::new(0.0, -0.25, 0.0)),
            WaterFloater3d::hull_box(Vec3::splat(0.55), -0.1),
        ))
        .id();

    for _ in 0..120 {
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    }
    let settled_y = app
        .world()
        .resource::<PhysicsWorld3d>()
        .body_pose(hull)
        .unwrap()
        .translation
        .y;
    app.world_mut()
        .unwrap()
        .entity_mut(hull)
        .remove::<WaterFloater3d>();
    for _ in 0..30 {
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    }
    let after_y = app
        .world()
        .resource::<PhysicsWorld3d>()
        .body_pose(hull)
        .unwrap()
        .translation
        .y;
    let vel = *app.world().get::<Velocity3d>(hull).unwrap();
    assert!(
        after_y < settled_y - 0.8 && vel.linear.y < -3.0,
        "removing WaterFloater3d must stop buoyancy immediately: settled={settled_y}, after={after_y}, vel={vel:?}"
    );
}
