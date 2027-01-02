use std::f32::consts::PI;

use crate::{BuoyancyPontoon3d, BuoyancyProbe3d, HydrostaticHull3d, Water3d};
use nara_app::FixedTime;
use nara_core::{Affine3A, Quat, Vec2};
use nara_physics3d::{
    BodyMassInput3d, Collider3d, ColliderOffset3d, CompoundCollider3d, Physics3dPlugin,
    PhysicsPose3d, PhysicsWorld3d, Teleport3d,
};

use super::*;
use nara_scene::spatial::Transform;

/// Solves `0.25 * a^2 * (3 - a) = fraction` for `a in [0, 2]` via bisection.
fn spherical_cap_ratio_for_fraction(fraction: f32) -> f32 {
    let mut lo = 0.0_f32;
    let mut hi = 2.0_f32;
    for _ in 0..64 {
        let mid = 0.5 * (lo + hi);
        if 0.25 * mid * mid * (3.0 - mid) < fraction {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    0.5 * (lo + hi)
}

#[test]
fn fft_buoyancy_samples_the_resolved_wind_and_integrated_clock() {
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
        let sample = field.sample(point.as_dvec3().to_array()).unwrap();
        let expected = water
            .sample_transformed_surface_with_wind(
                Affine3A::IDENTITY,
                Vec2::new(point.x, point.z),
                seconds,
                Some(expected_wind),
            )
            .unwrap();
        assert_eq!(sample.surface_y, f64::from(expected.height));
        assert_eq!(sample.velocity, expected.velocity);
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

fn run_hull(
    water: Water3d,
    start: Vec3,
    drift: Vec3,
    mass: MassProperties3d,
    collider: Collider3d,
    floater: WaterFloater3d,
    steps: usize,
) -> (Vec3, Quat, Velocity3d) {
    let mut app = App::new();
    app.add_plugin(Physics3dPlugin).unwrap();
    crate::hydrology::install(&mut app).unwrap();
    install(&mut app).unwrap();
    let world = app.world_mut().unwrap();
    world.spawn(water);
    let hull = world
        .spawn((
            RigidBody3d::Dynamic,
            collider,
            mass,
            Transform::from_translation(start),
            Velocity3d {
                linear: drift,
                angular: Vec3::ZERO,
            },
            floater,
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

#[derive(Default, nara_ecs::Resource)]
struct RecordedStepForce(Option<StepForce3d>);

fn capture_single_step_force(
    field: HydrologyField3d,
    origin_offset: [f64; 3],
    gravity: Vec3,
    spawn: impl FnOnce(&mut nara_ecs::World) -> Entity,
) -> (StepForce3d, Velocity3d) {
    use nara_ecs::{IntoScheduleConfigs, ResMut};

    let mut app = App::new();
    app.add_plugin(nara_scene::spatial::SpatialPlugin).unwrap();
    app.add_plugin(Physics3dPlugin).unwrap();
    install(&mut app).unwrap();
    app.init_resource::<RecordedStepForce>().unwrap();
    app.add_systems(
        CoreStage::FixedUpdate,
        (|q: Query<&StepForce3d>, mut recorded: ResMut<RecordedStepForce>| {
            if let Some(sf) = q.iter().next() {
                recorded.0 = Some(*sf);
            }
        })
        .after(SpatialFixedSet::ApplyWaterForces)
        .before(nara_physics3d::Physics3dSet::Step),
    )
    .unwrap();

    let world = app.world_mut().unwrap();
    world
        .resource_mut::<PhysicsWorld3d>()
        .set_gravity(gravity)
        .unwrap();
    world.insert_resource(field);
    world.insert_resource(WorldOriginOffset3d {
        accumulated_offset: origin_offset,
        generation: 1,
        ..Default::default()
    });
    let entity = spawn(world);
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    let recorded = app
        .world()
        .resource::<RecordedStepForce>()
        .0
        .unwrap_or_default();
    let vel = *app.world().get::<Velocity3d>(entity).unwrap();
    (recorded, vel)
}

#[test]
fn archimedes_exact_equilibrium_for_pontoons_hull_and_probes() {
    let calm_water = Water3d {
        wave_amplitude: 0.0,
        ..Default::default()
    };

    // 1. SpherePontoons: r = 0.5, m = 200 kg, rho = 1000 -> V_sub = 0.2 m^3.
    let r = 0.5_f32;
    let v_full = (4.0 / 3.0) * PI * r * r * r;
    let frac = (200.0 / WaterFloater3d::FRESH_WATER_DENSITY) / v_full;
    let a = spherical_cap_ratio_for_fraction(frac);
    let expected_pontoon_y = r - a * r;
    let (pos, _, vel) = run_hull(
        calm_water,
        Vec3::Y * 0.5,
        Vec3::ZERO,
        MassProperties3d::mass(200.0),
        Collider3d::Sphere { radius: r },
        WaterFloater3d {
            linear_drag: 2.0,
            quadratic_drag: 1.0,
            ..WaterFloater3d::from_pontoons(vec![BuoyancyPontoon3d {
                offset: Vec3::ZERO,
                radius: r,
            }])
        },
        480,
    );
    assert!(
        (pos.y - expected_pontoon_y).abs() < 0.005,
        "SpherePontoons equilibrium: actual={} expected={expected_pontoon_y}",
        pos.y
    );
    assert!(vel.linear.length() < 0.01, "{vel:?}");

    // 2. HydrostaticHull: 1m cube (V = 1.0 m^3), m = 350 kg, rho = 1000 -> draft = 0.35 m -> y = +0.15 m.
    //    Lowered keel COM (-0.2 m) gives positive metacentric height (GM = +0.113 m) so the cube
    //    floats stably upright instead of rolling onto a corner as a homogeneous SG=0.35 cube does.
    let hull_mesh = HydrostaticHull3d::from_box(Vec3::splat(0.5)).unwrap();
    let (pos, _, vel) = run_hull(
        calm_water,
        Vec3::Y * 0.6,
        Vec3::ZERO,
        MassProperties3d::mass(350.0).with_center_of_mass(Vec3::new(0.0, -0.2, 0.0)),
        Collider3d::Cuboid {
            half_extents: Vec3::splat(0.5),
        },
        WaterFloater3d {
            linear_drag: 2.0,
            quadratic_drag: 1.0,
            ..WaterFloater3d::from_hull(hull_mesh)
        },
        480,
    );
    let expected_hull_y = 0.5 - 350.0 / WaterFloater3d::FRESH_WATER_DENSITY;
    assert!(
        (pos.y - expected_hull_y).abs() < 0.005,
        "HydrostaticHull equilibrium: actual={} expected={expected_hull_y}",
        pos.y
    );
    assert!(vel.linear.length() < 0.01, "{vel:?}");

    // 3. PointProbes: 4 probes of V = 0.25 m^3 each (total 1.0 m^3), draft = 1.0 at y = -0.5,
    //    m = 400 kg, rho = 1000 -> sub = 0.40 m -> y = 0.5 - 0.40 = +0.10 m.
    let probes = [-0.4, 0.4]
        .into_iter()
        .flat_map(|x| {
            [-0.4, 0.4].into_iter().map(move |z| BuoyancyProbe3d {
                offset: Vec3::new(x, -0.5, z),
                volume: 0.25,
                draft: 1.0,
            })
        })
        .collect();
    let (pos, _, vel) = run_hull(
        calm_water,
        Vec3::Y * 0.5,
        Vec3::ZERO,
        MassProperties3d::mass(400.0),
        Collider3d::Cuboid {
            half_extents: Vec3::splat(0.5),
        },
        WaterFloater3d {
            linear_drag: 2.0,
            quadratic_drag: 1.0,
            ..WaterFloater3d::from_probes(probes)
        },
        480,
    );
    let expected_probe_y = 0.5 - 400.0 / WaterFloater3d::FRESH_WATER_DENSITY;
    assert!(
        (pos.y - expected_probe_y).abs() < 0.005,
        "PointProbes equilibrium: actual={} expected={expected_probe_y}",
        pos.y
    );
    assert!(vel.linear.length() < 0.01, "{vel:?}");
}

#[test]
fn high_speed_water_drop_has_zero_drag_overshoot() {
    let calm_water = Water3d {
        wave_amplitude: 0.0,
        ..Default::default()
    };
    let models = [
        WaterFloater3d {
            linear_drag: 50.0,
            quadratic_drag: 25.0,
            angular_drag: 20.0,
            ..WaterFloater3d::from_pontoons(vec![BuoyancyPontoon3d {
                offset: Vec3::ZERO,
                radius: 0.12,
            }])
        },
        WaterFloater3d {
            linear_drag: 50.0,
            quadratic_drag: 25.0,
            angular_drag: 20.0,
            ..WaterFloater3d::from_hull(HydrostaticHull3d::from_box(Vec3::splat(0.1)).unwrap())
        },
        WaterFloater3d {
            linear_drag: 50.0,
            quadratic_drag: 25.0,
            angular_drag: 20.0,
            ..WaterFloater3d::from_probes(vec![BuoyancyProbe3d {
                offset: Vec3::new(0.0, -0.1, 0.0),
                volume: 0.008,
                draft: 0.2,
            }])
        },
    ];

    for floater in models {
        let mut app = App::new();
        app.add_plugin(nara_scene::spatial::SpatialPlugin).unwrap();
        app.add_plugin(Physics3dPlugin).unwrap();
        crate::hydrology::install(&mut app).unwrap();
        install(&mut app).unwrap();
        let world = app.world_mut().unwrap();
        world.spawn(calm_water);
        let body = world
            .spawn((
                RigidBody3d::Dynamic,
                Collider3d::Sphere { radius: 0.12 },
                MassProperties3d::mass(1.0),
                Transform::from_xyz(0.0, -0.05, 0.0),
                Velocity3d {
                    linear: Vec3::new(0.0, -40.0, 0.0),
                    angular: Vec3::new(15.0, 0.0, -10.0),
                },
                floater,
            ))
            .id();

        let mut prev_vy = -40.0_f32;
        for step in 0..120 {
            app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
            let vel = *app.world().get::<Velocity3d>(body).unwrap();
            assert!(
                vel.linear.is_finite() && vel.angular.is_finite(),
                "non-finite velocity on step {step}: {vel:?}"
            );
            if step == 0 {
                assert!(
                    vel.linear.y <= 2.5 && vel.linear.y > prev_vy,
                    "drag overshot on high-speed impact: vy={}",
                    vel.linear.y
                );
            }
            assert!(
                vel.linear.y.abs() <= 45.0 && vel.angular.length() <= 20.0,
                "velocity exploded on step {step}: {vel:?}"
            );
            prev_vy = vel.linear.y;
        }
        let final_vel = *app.world().get::<Velocity3d>(body).unwrap();
        assert!(
            final_vel.linear.length() < 0.2,
            "high-speed drop must settle smoothly: {final_vel:?}"
        );
    }
}

#[test]
fn hull_pure_spin_and_offcenter_drag_never_reverse_in_single_step() {
    use nara_render_data_3d::HydrologyWaterBody3d;
    use nara_scene::EnvironmentFrame3d;

    let mut field = HydrologyField3d::default();
    field.rebuild(
        [],
        [HydrologyWaterBody3d {
            water: Water3d::default()
                .with_infinite_ocean(true)
                .with_wave_amplitude(0.0),
            world_from_local: Affine3A::IDENTITY,
            origin_offset: [0.0; 3],
            seconds: 0.0,
            wind: None,
        }],
        EnvironmentFrame3d::default(),
    );

    // 1. Exact audit trigger: fully submerged 1 m^3 cube, mass = 1 kg, sphere radius = 0.12 m,
    //    pure Z-spin, linear_drag = 50, quadratic_drag = 0, angular_drag = 0, zero gravity so
    //    buoyancy = 0 and only normal+tangential drag acts.
    let omega_z = 10.0_f32;
    let (_, vel) = capture_single_step_force(field.clone(), [0.0; 3], Vec3::ZERO, |world| {
        world
            .spawn((
                Transform::from_xyz(0.0, -5.0, 0.0),
                RigidBody3d::Dynamic,
                Collider3d::Sphere { radius: 0.12 },
                MassProperties3d::mass(1.0),
                Velocity3d {
                    linear: Vec3::ZERO,
                    angular: Vec3::new(0.0, 0.0, omega_z),
                },
                WaterFloater3d {
                    linear_drag: 50.0,
                    quadratic_drag: 0.0,
                    angular_drag: 0.0,
                    ..WaterFloater3d::from_hull(
                        HydrostaticHull3d::from_box(Vec3::splat(0.5)).unwrap(),
                    )
                },
            ))
            .id()
    });
    assert!(
        vel.angular.z > 0.0 && vel.angular.z < omega_z,
        "coupled normal+tangential drag must damp pure Z-spin without reversal: omega_after={:?}",
        vel.angular
    );

    // 2a. Off-center COM pure Z-spin must damp without reversing spin direction.
    let (_, vel_off_spin) =
        capture_single_step_force(field.clone(), [0.0; 3], Vec3::ZERO, |world| {
            world
                .spawn((
                    Transform::from_xyz(0.0, -5.0, 0.0),
                    RigidBody3d::Dynamic,
                    Collider3d::Cuboid {
                        half_extents: Vec3::splat(0.5),
                    },
                    MassProperties3d::mass(1.0).with_center_of_mass(Vec3::new(0.25, -0.2, 0.0)),
                    Velocity3d {
                        linear: Vec3::ZERO,
                        angular: Vec3::new(0.0, 0.0, 8.0),
                    },
                    WaterFloater3d {
                        linear_drag: 50.0,
                        quadratic_drag: 25.0,
                        angular_drag: 10.0,
                        ..WaterFloater3d::from_hull(
                            HydrostaticHull3d::from_box(Vec3::splat(0.5)).unwrap(),
                        )
                    },
                ))
                .id()
        });
    assert!(
        vel_off_spin.angular.z > 0.0 && vel_off_spin.angular.z < 8.0,
        "off-center pure spin must damp without reversal: {:?}",
        vel_off_spin
    );

    // 2b. Off-center COM with combined translation and spin must strictly dissipate total kinetic
    //     energy without reversing linear descent (upward drag on -X geometric offset physically
    //     induces weathercock -Z torque, so kinetic energy is the physical passivity invariant).
    let init_lin = Vec3::new(0.0, -25.0, 0.0);
    let init_ang = Vec3::new(0.0, 0.0, 8.0);
    let (_, vel_off) = capture_single_step_force(field, [0.0; 3], Vec3::ZERO, |world| {
        world
            .spawn((
                Transform::from_xyz(0.0, -5.0, 0.0),
                RigidBody3d::Dynamic,
                Collider3d::Cuboid {
                    half_extents: Vec3::splat(0.5),
                },
                MassProperties3d::mass(1.0).with_center_of_mass(Vec3::new(0.25, -0.2, 0.0)),
                Velocity3d {
                    linear: init_lin,
                    angular: init_ang,
                },
                WaterFloater3d {
                    linear_drag: 50.0,
                    quadratic_drag: 25.0,
                    angular_drag: 10.0,
                    ..WaterFloater3d::from_hull(
                        HydrostaticHull3d::from_box(Vec3::splat(0.5)).unwrap(),
                    )
                },
            ))
            .id()
    });
    let cube_inertia = 1.0_f32 / 6.0;
    let ke_before =
        0.5 * init_lin.length_squared() + 0.5 * cube_inertia * init_ang.length_squared();
    let ke_after = 0.5 * vel_off.linear.length_squared()
        + 0.5 * cube_inertia * vel_off.angular.length_squared();
    assert!(
        vel_off.linear.y <= 0.0 && vel_off.linear.y > init_lin.y,
        "off-center hull drag must not reverse linear descent: {:?}",
        vel_off.linear
    );
    assert!(
        ke_after < ke_before * 0.25 && vel_off.angular.is_finite(),
        "off-center combined drag must remain strictly dissipative: ke_before={ke_before} ke_after={ke_after} vel={vel_off:?}"
    );
}

#[test]
fn same_step_mass_edit_teleport_and_tick0_compound_offset_parity() {
    let mut app = App::new();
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

    // 1. Tick-0 parity: CompoundCollider3d + ColliderOffset3d + rotated pose + non-unit visual scale.
    let compound = CompoundCollider3d::new(vec![
        (
            PhysicsPose3d::new(Vec3::new(-0.4, 0.0, 0.0), Quat::IDENTITY),
            Collider3d::CapsuleY {
                half_height: 0.4,
                radius: 0.2,
            },
        ),
        (
            PhysicsPose3d::new(Vec3::new(0.5, 0.2, 0.0), Quat::from_rotation_z(0.4)),
            Collider3d::Cuboid {
                half_extents: Vec3::new(0.3, 0.2, 0.4),
            },
        ),
    ])
    .unwrap();
    let offset = ColliderOffset3d(PhysicsPose3d::new(
        Vec3::new(0.1, -0.15, 0.2),
        Quat::from_rotation_x(0.3),
    ));
    let pose = PhysicsPose3d::new(Vec3::new(0.0, 5.0, 0.0), Quat::from_rotation_y(0.6));
    let mass_override = MassProperties3d::density(2.5);
    let pre = world
        .resource::<PhysicsWorld3d>()
        .compute_body_mass_properties(BodyMassInput3d {
            body: RigidBody3d::Dynamic,
            pose,
            collider: None,
            compound: Some(&compound),
            collider_offset: Some(offset),
            mass: Some(mass_override),
            locked_axes: None,
        })
        .expect("compute_body_mass_properties must succeed for offset compound");
    let compound_entity = world
        .spawn((
            Transform {
                translation: pose.translation,
                rotation: pose.rotation,
                scale: Vec3::new(3.0, 2.0, 0.5),
            },
            RigidBody3d::Dynamic,
            compound,
            offset,
            mass_override,
        ))
        .id();

    // 2. Registered dynamic pontoon initially 100 kg, then mutated to 1 kg at -40 m/s on same step.
    let mut_entity = world
        .spawn((
            Transform::from_xyz(5.0, -5.0, 0.0),
            RigidBody3d::Dynamic,
            Collider3d::Sphere { radius: 0.12 },
            MassProperties3d::mass(100.0),
            Velocity3d::default(),
            WaterFloater3d {
                linear_drag: 50.0,
                quadratic_drag: 25.0,
                angular_drag: 0.0,
                ..WaterFloater3d::from_pontoons(vec![BuoyancyPontoon3d {
                    offset: Vec3::ZERO,
                    radius: 0.12,
                }])
            },
        ))
        .id();

    // Commit both entities into PhysicsWorld3d on step 1.
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    let committed_pose = app
        .world()
        .resource::<PhysicsWorld3d>()
        .body_pose(compound_entity)
        .unwrap();
    let committed_mp = app
        .world()
        .resource::<PhysicsWorld3d>()
        .body_mass_properties(compound_entity)
        .unwrap();
    // Recompute at committed pose (after 1 gravity tick) and compare bit-closely to committed state.
    let world_ref = app.world();
    let recomputed_mp = world_ref
        .resource::<PhysicsWorld3d>()
        .compute_body_mass_properties(BodyMassInput3d {
            body: RigidBody3d::Dynamic,
            pose: committed_pose,
            collider: None,
            compound: world_ref.get::<CompoundCollider3d>(compound_entity),
            collider_offset: world_ref.get::<ColliderOffset3d>(compound_entity).copied(),
            mass: world_ref.get::<MassProperties3d>(compound_entity).copied(),
            locked_axes: None,
        })
        .unwrap();
    assert!((pre.mass - committed_mp.mass).abs() < 1.0e-4);
    assert!(
        recomputed_mp
            .center_of_mass
            .distance(committed_mp.center_of_mass)
            < 1.0e-4,
        "COM parity failed: {:?} vs {:?}",
        recomputed_mp.center_of_mass,
        committed_mp.center_of_mass
    );
    assert!(
        (recomputed_mp.effective_world_inv_inertia - committed_mp.effective_world_inv_inertia)
            .abs()
            .x_axis
            .max_element()
            < 1.0e-4
    );

    // Mutate mass 100 kg -> 1 kg AND set v_y = -40 m/s on the same tick!
    let world = app.world_mut().unwrap();
    *world.get_mut::<MassProperties3d>(mut_entity).unwrap() = MassProperties3d::mass(1.0);
    world.get_mut::<Velocity3d>(mut_entity).unwrap().linear = Vec3::new(0.0, -40.0, 0.0);
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    let vel_after_mass_edit = *app.world().get::<Velocity3d>(mut_entity).unwrap();
    assert!(
        vel_after_mass_edit.linear.y <= 2.5 && vel_after_mass_edit.linear.y > -40.0,
        "same-step 100->1 kg edit must NOT use stale 100 kg drag budget: {:?}",
        vel_after_mass_edit
    );

    // 3. Same-step Teleport3d 100 m away must NOT generate a 100 m spurious lever-arm torque.
    let world = app.world_mut().unwrap();
    *world.get_mut::<Transform>(mut_entity).unwrap() = Transform {
        translation: Vec3::new(105.0, -5.0, 0.0),
        rotation: Quat::from_rotation_y(1.2),
        scale: Vec3::ONE,
    };
    *world.get_mut::<Velocity3d>(mut_entity).unwrap() = Velocity3d::default();
    world.entity_mut(mut_entity).insert(Teleport3d);
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    let vel_after_tp = *app.world().get::<Velocity3d>(mut_entity).unwrap();
    assert!(
        vel_after_tp.angular.length() < 1.0e-3,
        "same-step Teleport3d must update COM pose immediately (zero spurious torque): {:?}",
        vel_after_tp
    );
}

#[test]
fn bank_straddling_hull_clips_water_domain_and_produces_step1_support() {
    use crate::{River3d, RiverControlPoint3d};
    use nara_scene::EnvironmentFrame3d;

    let mut field = HydrologyField3d::default();
    let a = RiverControlPoint3d {
        half_width: 3.0,
        bed_depth: 2.0,
        flow_speed: 0.0,
        ..Default::default()
    };
    let river = River3d {
        points: vec![
            a,
            RiverControlPoint3d {
                position: Vec3::Z * 40.0,
                ..a
            },
        ],
        ..Default::default()
    };
    field.rebuild([&river], [], EnvironmentFrame3d::default());

    // 1 m^3 box centered at x = 2.6, y = 0.25 (bottom at -0.25): x spans [2.1, 3.1], straddling
    // the x = 3.0 riverbank so 90% of the bottom face is wet and outer vertices are dry.
    let (step_force, _) =
        capture_single_step_force(field, [0.0; 3], Vec3::new(0.0, -9.81, 0.0), |world| {
            world
                .spawn((
                    Transform::from_xyz(2.6, 0.25, 8.0),
                    RigidBody3d::Dynamic,
                    Collider3d::Cuboid {
                        half_extents: Vec3::splat(0.5),
                    },
                    MassProperties3d::mass(250.0),
                    Velocity3d::default(),
                    WaterFloater3d {
                        linear_drag: 0.0,
                        quadratic_drag: 0.0,
                        angular_drag: 0.0,
                        ..WaterFloater3d::from_hull(
                            HydrostaticHull3d::from_box(Vec3::splat(0.5)).unwrap(),
                        )
                    },
                ))
                .id()
        });
    // Expected wetted volume = 0.9 m * 1.0 m * 0.25 m = 0.225 m^3 -> F_y ~= 2207.25 N.
    let expected_fy = 1000.0 * 9.81 * 0.9 * 0.25;
    assert!(
        (step_force.force.y - expected_fy).abs() < 60.0,
        "bank-straddling hull must integrate clipped wetted bottom: actual={:?} expected_y={expected_fy}",
        step_force.force
    );
    assert!(
        step_force.force.x.abs() < 600.0 && step_force.force.z.abs() < 1.0,
        "lateral force must stay bounded: {:?}",
        step_force.force
    );
    assert!(
        step_force.torque.is_finite() && step_force.torque.length() < 600.0,
        "torque must stay bounded and sane: {:?}",
        step_force.torque
    );
}

#[test]
fn ice_support_blends_smoothly_across_threshold_and_preserves_partial_ice_pressure() {
    use crate::{River3d, RiverControlPoint3d};
    use nara_scene::EnvironmentFrame3d;

    // 1. Sample single-step upward support across frost levels crossing ice_thickness = 0.08 m.
    let a = RiverControlPoint3d {
        half_width: 3.0,
        bed_depth: 0.3,
        flow_speed: 0.0,
        shoreline_ice_bias: 1.0,
        ..Default::default()
    };
    let river = River3d {
        points: vec![
            a,
            RiverControlPoint3d {
                position: Vec3::Z * 40.0,
                ..a
            },
        ],
        ..Default::default()
    };
    let sample_at_frost = |frost: f32| -> (f32, f32) {
        let mut frame = EnvironmentFrame3d {
            temperature_c: -16.0,
            ..Default::default()
        };
        frame.surface_targets.frost = frost;
        let mut field = HydrologyField3d::default();
        field.rebuild([&river], [], frame);
        let ice_t = field.sample([0.0, 0.0, 8.0]).unwrap().ice_thickness;
        let (sf, _) =
            capture_single_step_force(field, [0.0; 3], Vec3::new(0.0, -9.81, 0.0), |world| {
                world
                    .spawn((
                        Transform::from_xyz(0.0, 0.25, 8.0),
                        RigidBody3d::Dynamic,
                        Collider3d::Cuboid {
                            half_extents: Vec3::splat(0.5),
                        },
                        MassProperties3d::mass(250.0),
                        Velocity3d::default(),
                        WaterFloater3d {
                            linear_drag: 0.0,
                            quadratic_drag: 0.0,
                            angular_drag: 0.0,
                            ..WaterFloater3d::from_hull(
                                HydrostaticHull3d::from_box(Vec3::splat(0.5)).unwrap(),
                            )
                        },
                    ))
                    .id()
            });
        (ice_t, sf.force.y)
    };

    // Frost values calibrated so ice_thickness spans ~0.072, ~0.080, ~0.088 m (crossing 0.08).
    let (t_lo, f_lo) = sample_at_frost(0.51);
    let (t_mid, f_mid) = sample_at_frost(0.54);
    let (t_hi, f_hi) = sample_at_frost(0.57);
    assert!(
        t_lo < 0.08 && t_hi > 0.08,
        "test must straddle 0.08 m threshold: {t_lo}, {t_mid}, {t_hi}"
    );
    assert!(
        f_lo <= f_mid && f_mid <= f_hi,
        "ice support must vary monotonically across 0.08 m threshold: {f_lo} <= {f_mid} <= {f_hi}"
    );
    // Bounded single-step cap must prevent 56,250 N explosion and avoid any > 3x jump across 0.08 m.
    assert!(
        f_hi < 12_000.0 && (f_hi - f_lo) < 3_500.0,
        "ice transition must stay smooth and impulse-bounded: ({t_lo}:{f_lo}) -> ({t_mid}:{f_mid}) -> ({t_hi}:{f_hi})"
    );

    // 2. Partial-ice mixed triangle: a tilted box straddling the frozen bank / unfrozen inner
    //    channel has one side on solid ice (> 0.08 m) and the other side in liquid water (0.0 m).
    //    Liquid lateral pressure must remain active (non-zero horizontal force on mixed side faces).
    let mut winter = EnvironmentFrame3d {
        temperature_c: -16.0,
        ..Default::default()
    };
    winter.surface_targets.frost = 1.0;
    let mixed_river = River3d {
        points: vec![
            RiverControlPoint3d {
                half_width: 3.0,
                bed_depth: 1.0,
                flow_speed: 1.0,
                shoreline_ice_bias: 0.8,
                ..Default::default()
            },
            RiverControlPoint3d {
                position: Vec3::Z * 40.0,
                half_width: 3.0,
                bed_depth: 1.0,
                flow_speed: 1.0,
                shoreline_ice_bias: 0.8,
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let mut mixed_field = HydrologyField3d::default();
    mixed_field.rebuild([&mixed_river], [], winter);
    // Box spans x in [1.8, 2.8]: inner edge x=1.8 is unfrozen/thin, outer edge x=2.8 is solid ice.
    let inner_ice = mixed_field.sample([1.8, 0.0, 8.0]).unwrap().ice_thickness;
    let outer_ice = mixed_field.sample([2.8, 0.0, 8.0]).unwrap().ice_thickness;
    assert!(
        inner_ice < 0.04 && outer_ice >= 0.08,
        "partial-ice test must straddle liquid/ice boundary: inner={inner_ice}, outer={outer_ice}"
    );
    let (mixed_sf, _) =
        capture_single_step_force(mixed_field, [0.0; 3], Vec3::new(0.0, -9.81, 0.0), |world| {
            world
                .spawn((
                    Transform {
                        translation: Vec3::new(2.3, 0.2, 8.0),
                        rotation: Quat::from_rotation_z(0.2),
                        scale: Vec3::ONE,
                    },
                    RigidBody3d::Dynamic,
                    Collider3d::Cuboid {
                        half_extents: Vec3::splat(0.5),
                    },
                    MassProperties3d::mass(250.0),
                    Velocity3d::default(),
                    WaterFloater3d {
                        linear_drag: 0.0,
                        quadratic_drag: 0.0,
                        angular_drag: 0.0,
                        ..WaterFloater3d::from_hull(
                            HydrostaticHull3d::from_box(Vec3::splat(0.5)).unwrap(),
                        )
                    },
                ))
                .id()
        });
    assert!(
        mixed_sf.force.y > 0.0 && mixed_sf.force.x.abs() > 10.0,
        "mixed ice/liquid hull must preserve both vertical support and liquid lateral pressure: {mixed_sf:?}"
    );
}

#[test]
fn probes_pitch_and_roll_toward_the_wave_normal() {
    // Original strict regression contract (threshold dot > 0.998).
    let water = Water3d {
        wave_speed: 0.0,
        wave_amplitude: 0.3,
        ..Default::default()
    };
    let probes = [-0.55, 0.55]
        .into_iter()
        .flat_map(|x| {
            [-0.55, 0.55].into_iter().map(move |z| BuoyancyProbe3d {
                offset: Vec3::new(x, -0.1, z),
                volume: 0.00075,
                draft: 1.0,
            })
        })
        .collect();
    let (position, rotation, _) = run_hull(
        water,
        Vec3::Y,
        Vec3::ZERO,
        MassProperties3d::mass(1.0),
        Collider3d::Cuboid {
            half_extents: Vec3::new(0.6, 0.1, 0.6),
        },
        WaterFloater3d {
            linear_drag: 4.0,
            quadratic_drag: 0.5,
            angular_drag: 2.0,
            ..WaterFloater3d::from_probes(probes)
        },
        420,
    );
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
fn hydrostatic_hull_wave_alignment_and_offcenter_com_heel() {
    // 1. Sloped static swell pitches and rolls both SpherePontoons and HydrostaticHull.
    let sloped_water = Water3d {
        wave_speed: 0.0,
        wave_amplitude: 0.45,
        wave_frequency: 0.35,
        ..Default::default()
    };
    let pontoon_floater = WaterFloater3d {
        linear_drag: 2.0,
        quadratic_drag: 1.0,
        angular_drag: 2.0,
        ..WaterFloater3d::box_pontoons(Vec3::splat(0.55), -0.1, 0.22)
    };
    let (pos, rot, _) = run_hull(
        sloped_water,
        Vec3::Y * 0.5,
        Vec3::ZERO,
        MassProperties3d::mass(80.0),
        Collider3d::Cuboid {
            half_extents: Vec3::new(0.6, 0.15, 0.6),
        },
        pontoon_floater,
        480,
    );
    let expected = sloped_water
        .sample_surface(Vec2::new(pos.x, pos.z), 0.0)
        .normal;
    let head = rot * Vec3::Y;
    assert!(
        head.x * expected.x > 0.0 && head.z * expected.z > 0.0 && head.dot(expected) > 0.99,
        "pontoons failed wave alignment: head={head:?} expected={expected:?}"
    );

    let hull_floater = WaterFloater3d {
        linear_drag: 2.0,
        quadratic_drag: 1.0,
        angular_drag: 2.0,
        ..WaterFloater3d::from_hull(HydrostaticHull3d::from_box(Vec3::new(0.6, 0.25, 0.6)).unwrap())
    };
    let (pos, rot, _) = run_hull(
        sloped_water,
        Vec3::Y * 0.5,
        Vec3::ZERO,
        MassProperties3d::mass(180.0),
        Collider3d::Cuboid {
            half_extents: Vec3::new(0.6, 0.25, 0.6),
        },
        hull_floater,
        480,
    );
    let expected = sloped_water
        .sample_surface(Vec2::new(pos.x, pos.z), 0.0)
        .normal;
    let head = rot * Vec3::Y;
    assert!(
        head.x * expected.x > 0.0 && head.z * expected.z > 0.0 && head.dot(expected) > 0.98,
        "hull failed wave alignment: head={head:?} expected={expected:?}"
    );

    // 2. Off-center MassProperties3d::center_of_mass produces physical heel torque on calm water.
    let calm_water = Water3d {
        wave_amplitude: 0.0,
        ..Default::default()
    };
    let (_, rot_heel, vel_heel) = run_hull(
        calm_water,
        Vec3::Y * 0.2,
        Vec3::ZERO,
        MassProperties3d::mass(350.0).with_center_of_mass(Vec3::new(0.22, -0.15, 0.0)),
        Collider3d::Cuboid {
            half_extents: Vec3::new(0.8, 0.4, 0.8),
        },
        WaterFloater3d {
            linear_drag: 2.0,
            quadratic_drag: 1.0,
            angular_drag: 2.5,
            ..WaterFloater3d::from_hull(
                HydrostaticHull3d::from_box(Vec3::new(0.8, 0.4, 0.8)).unwrap(),
            )
        },
        360,
    );
    let tilted_up = rot_heel * Vec3::Y;
    assert!(
        tilted_up.x > 0.10 && tilted_up.z.abs() < 0.02,
        "off-center +X COM must heel hull toward +X: up={tilted_up:?} vel={vel_heel:?}"
    );
}

#[test]
fn negative_and_singular_visual_scale_do_not_invert_or_break_hull_buoyancy() {
    use nara_render_data_3d::HydrologyWaterBody3d;
    use nara_scene::EnvironmentFrame3d;

    let mut field = HydrologyField3d::default();
    field.rebuild(
        [],
        [HydrologyWaterBody3d {
            water: Water3d::default()
                .with_infinite_ocean(true)
                .with_wave_amplitude(0.0),
            world_from_local: Affine3A::IDENTITY,
            origin_offset: [0.0; 3],
            seconds: 0.0,
            wind: None,
        }],
        EnvironmentFrame3d::default(),
    );

    let expected_fy = 1000.0 * 9.81 * 0.5; // Half-submerged 1 m^3 box = +4905 N.
    for scale in [Vec3::new(-1.0, 1.0, 1.0), Vec3::ZERO] {
        let (sf, _) = capture_single_step_force(
            field.clone(),
            [0.0; 3],
            Vec3::new(0.0, -9.81, 0.0),
            |world| {
                world
                    .spawn((
                        Transform {
                            translation: Vec3::ZERO,
                            rotation: Quat::IDENTITY,
                            scale,
                        },
                        RigidBody3d::Dynamic,
                        Collider3d::Cuboid {
                            half_extents: Vec3::splat(0.5),
                        },
                        MassProperties3d::mass(500.0),
                        Velocity3d::default(),
                        WaterFloater3d {
                            linear_drag: 0.0,
                            quadratic_drag: 0.0,
                            angular_drag: 0.0,
                            ..WaterFloater3d::from_hull(
                                HydrostaticHull3d::from_box(Vec3::splat(0.5)).unwrap(),
                            )
                        },
                    ))
                    .id()
            },
        );
        assert!(
            (sf.force.y - expected_fy).abs() < 1.0e-2 && sf.torque.length() < 1.0e-3,
            "scale={scale:?} must keep positive rigid buoyancy: actual={sf:?} expected_y={expected_fy}"
        );
    }
}

#[test]
fn deep_submersion_and_large_origin_offset_preserve_exact_hydrostatic_force_and_torque() {
    use nara_render_data_3d::HydrologyWaterBody3d;
    use nara_scene::EnvironmentFrame3d;

    let origin_offset = [1.0e7, 0.0, -1.0e7];
    let mut field = HydrologyField3d::default();
    field.rebuild(
        [],
        [HydrologyWaterBody3d {
            water: Water3d::default()
                .with_infinite_ocean(true)
                .with_wave_amplitude(0.0),
            world_from_local: Affine3A::IDENTITY,
            origin_offset,
            seconds: 0.0,
            wind: None,
        }],
        EnvironmentFrame3d::default(),
    );

    // 1. 1 m^3 cube at y = -10,000 m and 10,000 km world offset.
    let (recorded, _) = capture_single_step_force(
        field.clone(),
        origin_offset,
        Vec3::new(0.0, -9.81, 0.0),
        |world| {
            world
                .spawn((
                    Transform::from_xyz(0.0, -10_000.0, 0.0),
                    RigidBody3d::Dynamic,
                    Collider3d::Cuboid {
                        half_extents: Vec3::splat(0.5),
                    },
                    MassProperties3d::mass(500.0),
                    Velocity3d::default(),
                    WaterFloater3d {
                        linear_drag: 0.0,
                        quadratic_drag: 0.0,
                        angular_drag: 0.0,
                        ..WaterFloater3d::from_hull(
                            HydrostaticHull3d::from_box(Vec3::splat(0.5)).unwrap(),
                        )
                    },
                ))
                .id()
        },
    );
    let expected_force_y = WaterFloater3d::FRESH_WATER_DENSITY * 9.81 * 1.0;
    assert!(
        (recorded.force.y - expected_force_y).abs() < 1.0e-2
            && recorded.force.x.abs() < 1.0e-2
            && recorded.force.z.abs() < 1.0e-2,
        "deep submersion force error too large: actual={:?} expected_y={expected_force_y}",
        recorded.force
    );
    assert!(
        recorded.torque.length() < 1.0e-3,
        "deep submersion parasitic torque too large: {:?}",
        recorded.torque
    );

    // 2. Thin 0.02 m rotated box (volume = 0.02 m^3) at y = -10,000 m & 10,000 km offset.
    //    Must maintain < 1e-4 relative error (avoiding f32 quantization at y = -10,000 m).
    let thin_half = Vec3::new(0.5, 0.01, 0.5);
    let rot =
        Quat::from_rotation_x(0.35) * Quat::from_rotation_y(0.5) * Quat::from_rotation_z(-0.25);
    let (thin_sf, _) =
        capture_single_step_force(field, origin_offset, Vec3::new(0.0, -9.81, 0.0), |world| {
            world
                .spawn((
                    Transform {
                        translation: Vec3::new(0.0, -10_000.0, 0.0),
                        rotation: rot,
                        scale: Vec3::ONE,
                    },
                    RigidBody3d::Dynamic,
                    Collider3d::Cuboid {
                        half_extents: thin_half,
                    },
                    MassProperties3d::mass(20.0),
                    Velocity3d::default(),
                    WaterFloater3d {
                        linear_drag: 0.0,
                        quadratic_drag: 0.0,
                        angular_drag: 0.0,
                        ..WaterFloater3d::from_hull(HydrostaticHull3d::from_box(thin_half).unwrap())
                    },
                ))
                .id()
        });
    let expected_thin_y = WaterFloater3d::FRESH_WATER_DENSITY * 9.81 * 0.02;
    let rel_err = (thin_sf.force.y - expected_thin_y).abs() / expected_thin_y;
    assert!(
        rel_err < 1.0e-4 && thin_sf.force.x.abs() < 1.0e-2 && thin_sf.force.z.abs() < 1.0e-2,
        "thin rotated deep hull relative error too large: actual={:?} expected_y={expected_thin_y} rel_err={rel_err}",
        thin_sf.force
    );
    assert!(
        thin_sf.torque.length() < 1.0e-3,
        "thin rotated deep hull parasitic torque too large: {:?}",
        thin_sf.torque
    );
}

#[test]
fn extreme_area_ratio_multi_pontoon_drag_never_overshoots() {
    use nara_render_data_3d::HydrologyWaterBody3d;
    use nara_scene::EnvironmentFrame3d;

    let mut field = HydrologyField3d::default();
    field.rebuild(
        [],
        [HydrologyWaterBody3d {
            water: Water3d::default()
                .with_infinite_ocean(true)
                .with_wave_amplitude(0.0),
            world_from_local: Affine3A::IDENTITY,
            origin_offset: [0.0; 3],
            seconds: 0.0,
            wind: None,
        }],
        EnvironmentFrame3d::default(),
    );

    // Exact audit trigger: 1 fully submerged pontoon + 4096 barely-touching pontoons (h = 0.00006 m),
    // mass = 1 kg, v_y = -40 m/s, zero gravity so only drag acts. Must never overshoot past 0.
    let mut pontoons = Vec::with_capacity(4097);
    pontoons.push(BuoyancyPontoon3d {
        offset: Vec3::new(0.0, -0.5, 0.0),
        radius: 0.12,
    });
    for _ in 0..4096 {
        pontoons.push(BuoyancyPontoon3d {
            offset: Vec3::new(0.0, 0.12 - 0.00006, 0.0),
            radius: 0.12,
        });
    }
    let (_, vel) = capture_single_step_force(field, [0.0; 3], Vec3::ZERO, |world| {
        world
            .spawn((
                Transform::from_xyz(0.0, 0.0, 0.0),
                RigidBody3d::Dynamic,
                Collider3d::Sphere { radius: 0.12 },
                MassProperties3d::mass(1.0),
                Velocity3d {
                    linear: Vec3::new(0.0, -40.0, 0.0),
                    angular: Vec3::ZERO,
                },
                WaterFloater3d {
                    linear_drag: 50.0,
                    quadratic_drag: 25.0,
                    angular_drag: 0.0,
                    ..WaterFloater3d::from_pontoons(pontoons)
                },
            ))
            .id()
    });
    assert!(
        vel.linear.y <= 0.0 && vel.linear.y > -40.0,
        "extreme area-ratio multi-pontoon drag must never reverse velocity: {:?}",
        vel.linear
    );
}

#[test]
fn solid_ice_supports_hull_and_pontoons_without_sinking_or_drifting() {
    use crate::{River3d, RiverControlPoint3d};
    use nara_scene::{EnvironmentFrame3d, EnvironmentHistory3d};

    let mut winter = EnvironmentFrame3d {
        temperature_c: -16.0,
        ..Default::default()
    };
    winter.surface_targets.frost = 1.0;

    let mut app = App::new();
    app.add_plugin(nara_scene::spatial::SpatialPlugin).unwrap();
    app.add_plugin(Physics3dPlugin).unwrap();
    crate::hydrology::install(&mut app).unwrap();
    install(&mut app).unwrap();
    let world = app.world_mut().unwrap();
    world.insert_resource(EnvironmentHistory3d::new(winter));
    let a = RiverControlPoint3d {
        half_width: 5.0,
        bed_depth: 1.0,
        flow_speed: 0.9,
        shoreline_ice_bias: 1.0,
        ..Default::default()
    };
    world.spawn(River3d {
        points: vec![
            a,
            RiverControlPoint3d {
                position: Vec3::Z * 40.0,
                ..a
            },
        ],
        ..Default::default()
    });
    // Box hull (volume = 0.216 m^3, mass = 120 kg -> ~0.33 m draft in liquid water):
    // at bank shelf x = 4.3 (x in [4.0, 4.6]) all four corners rest on solid ice (> 0.12 m),
    // while at center x = 0.0 (depth = 1.0 m > 0.85 m) the river is 100% open flowing liquid.
    let ice_half = Vec3::splat(0.30);
    let hull_bank = world
        .spawn((
            Transform::from_xyz(4.3, 0.40, 8.0),
            RigidBody3d::Dynamic,
            Collider3d::Cuboid {
                half_extents: ice_half,
            },
            MassProperties3d::mass(120.0).with_center_of_mass(Vec3::new(0.0, -0.15, 0.0)),
            WaterFloater3d::from_hull(HydrostaticHull3d::from_box(ice_half).unwrap()),
        ))
        .id();
    let hull_center = world
        .spawn((
            Transform::from_xyz(0.0, 0.40, 8.0),
            RigidBody3d::Dynamic,
            Collider3d::Cuboid {
                half_extents: ice_half,
            },
            MassProperties3d::mass(120.0).with_center_of_mass(Vec3::new(0.0, -0.15, 0.0)),
            WaterFloater3d::from_hull(HydrostaticHull3d::from_box(ice_half).unwrap()),
        ))
        .id();

    for _ in 0..240 {
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    }
    let physics = app.world().resource::<PhysicsWorld3d>();
    let bank_pos = physics.body_pose(hull_bank).unwrap().translation;
    let center_pos = physics.body_pose(hull_center).unwrap().translation;
    assert!(
        bank_pos.y > center_pos.y + 0.15 && (bank_pos.z - 8.0).abs() < 0.15,
        "solid ice must support hull higher and prevent drift: bank={bank_pos:?} center={center_pos:?}"
    );
}

#[test]
fn water_drag_damps_horizontal_drift() {
    // Original strict regression contract: x in 0.05..1.0 and |vx| < 0.025.
    let (position, _, velocity) = run_hull(
        Water3d {
            wave_amplitude: 0.0,
            ..Default::default()
        },
        -Vec3::Y * 0.05,
        Vec3::X * 3.0,
        MassProperties3d::mass(80.0),
        Collider3d::Cuboid {
            half_extents: Vec3::new(0.6, 0.15, 0.6),
        },
        WaterFloater3d {
            linear_drag: 2.5,
            quadratic_drag: 1.5,
            angular_drag: 2.0,
            ..WaterFloater3d::box_pontoons(Vec3::splat(0.55), -0.1, 0.22)
        },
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
    let hull_mesh = HydrostaticHull3d::from_box(Vec3::splat(0.5)).unwrap();
    let hull = world
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Cuboid {
                half_extents: Vec3::splat(0.5),
            },
            MassProperties3d::mass(350.0).with_center_of_mass(Vec3::new(0.0, -0.2, 0.0)),
            Transform::from_translation(Vec3::new(0.0, 0.1, 0.0)),
            ExternalForce3d {
                force: Vec3::new(40.0, 0.0, 0.0),
                torque: Vec3::ZERO,
            },
            WaterFloater3d {
                linear_drag: 2.0,
                quadratic_drag: 1.0,
                ..WaterFloater3d::from_hull(hull_mesh)
            },
        ))
        .id();

    for _ in 0..30 {
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    }
    assert_eq!(
        app.world().get::<ExternalForce3d>(hull).unwrap().force,
        Vec3::new(40.0, 0.0, 0.0)
    );
    app.world_mut()
        .unwrap()
        .entity_mut(hull)
        .insert(ExternalForce3d {
            force: Vec3::new(-20.0, 0.0, 0.0),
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
        Vec3::new(-20.0, 0.0, 0.0)
    );
    let vx_after_disable = app.world().get::<Velocity3d>(hull).unwrap().linear.x;
    let vy_after_disable = app.world().get::<Velocity3d>(hull).unwrap().linear.y;
    assert!(
        vy_after_disable < -1.0,
        "disabled floater must sink: {vy_after_disable}"
    );

    app.world_mut()
        .unwrap()
        .entity_mut(hull)
        .remove::<ExternalForce3d>();
    app.world_mut()
        .unwrap()
        .get_mut::<WaterFloater3d>(hull)
        .unwrap()
        .enabled = true;
    for _ in 0..360 {
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    }
    let pose = app
        .world()
        .resource::<PhysicsWorld3d>()
        .body_pose(hull)
        .unwrap();
    let equilibrium = 0.5 - 350.0 / WaterFloater3d::FRESH_WATER_DENSITY;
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
                half_extents: Vec3::splat(0.5),
            },
            MassProperties3d::mass(350.0),
            Transform::from_translation(Vec3::new(0.0, 0.15, 0.0)),
            WaterFloater3d::from_hull(HydrostaticHull3d::from_box(Vec3::splat(0.5)).unwrap()),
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
