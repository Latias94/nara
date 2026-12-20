use nara_app::{App, CoreStage, FixedUpdateSet, PluginError};
use nara_core::Vec3;
use nara_ecs::{
    Entity, bevy_ecs,
    prelude::{Commands, IntoScheduleConfigs, Query, Res},
    resource_exists,
};
use nara_physics3d::{
    MassProperties3d, Physics3dSet, PhysicsWorld3d, RigidBody3d, StepForce3d, Velocity3d,
};
use nara_render_data::HydrologySample3d;
use nara_scene::{WorldOriginOffset3d, spatial::GlobalTransform3d};

use crate::{HydrologyField3d, WORLD_3D_SIMULATION_PLUGIN_ID, WaterFloater3d};

pub(crate) fn install(app: &mut App) -> Result<(), PluginError> {
    app.register_required_components::<WaterFloater3d, Velocity3d>(WORLD_3D_SIMULATION_PLUGIN_ID)?;
    app.add_systems(
        CoreStage::FixedUpdate,
        apply_water_forces
            .in_set(FixedUpdateSet::Simulate)
            .after(crate::hydrology::update_water)
            .before(Physics3dSet::Step)
            .run_if(resource_exists::<PhysicsWorld3d>),
    )?;
    Ok(())
}

#[derive(nara_ecs::bevy_ecs::query::QueryData)]
#[query_data(mutable)]
struct FloaterBody {
    entity: Entity,
    floater: &'static WaterFloater3d,
    transform: &'static GlobalTransform3d,
    body: &'static RigidBody3d,
    velocity: &'static Velocity3d,
    mass: Option<&'static MassProperties3d>,
    step_force: Option<&'static mut StepForce3d>,
}

fn apply_water_forces(
    mut commands: Commands,
    field: Res<HydrologyField3d>,
    origin: Option<Res<WorldOriginOffset3d>>,
    mut hulls: Query<FloaterBody>,
) {
    let origin = origin.as_deref().copied().unwrap_or_default();
    for hull in &mut hulls {
        let floater = hull.floater;
        let mut force = Vec3::ZERO;
        let mut torque = Vec3::ZERO;

        if floater.enabled
            && !floater.sample_points.is_empty()
            && *hull.body == RigidBody3d::Dynamic
        {
            let density = positive(floater.fluid_density);
            let depth = positive(floater.max_submersion_depth);
            if density > 0.0 && depth > 0.0 {
                let transform = hull.transform.affine();
                let center = hull.mass.and_then(|mass| mass.center_of_mass).map_or_else(
                    || hull.transform.translation(),
                    |center| transform.transform_point3(center),
                );
                let weight = density / floater.sample_points.len() as f32;
                for &local in &floater.sample_points {
                    let point = transform.transform_point3(local);
                    let world_point = origin.local_to_world_f64(point);
                    let Some((surface, vertical_speed)) =
                        field.sample_with_vertical_speed(world_point)
                    else {
                        continue;
                    };
                    let solid = surface.ice_thickness >= HydrologySample3d::SOLID_ICE_THICKNESS;
                    let submerged = ((surface.surface_y - world_point[1]) as f32).clamp(0.0, depth);
                    if submerged <= 0.0 {
                        continue;
                    }
                    let support_depth = if solid { depth.min(0.035) } else { depth };
                    let immersed = (submerged / support_depth).min(1.0) * weight;
                    // Apply hydrostatic buoyancy at the submerged column midpoint along +Y
                    // (projected onto the probe column) for physically stable righting torque.
                    let buoyancy_point = point + Vec3::Y * (0.5 * submerged);
                    let arm = buoyancy_point - center;
                    let flow = if solid {
                        Vec3::ZERO
                    } else {
                        Vec3::new(
                            surface.flow_velocity.x,
                            vertical_speed,
                            surface.flow_velocity.y,
                        )
                    };
                    let relative = hull.velocity.linear + hull.velocity.angular.cross(arm) - flow;
                    let drag =
                        relative * (positive(floater.linear_drag) * (1.0 + relative.length()));
                    let load = (Vec3::Y * positive(floater.buoyancy_force) - drag) * immersed;
                    force += load;
                    torque += arm.cross(load)
                        - hull.velocity.angular * (positive(floater.angular_drag) * immersed);
                }
            }
        }

        if !force.is_finite()
            || !torque.is_finite()
            || (force == Vec3::ZERO && torque == Vec3::ZERO)
        {
            continue;
        }
        if let Some(mut step_force) = hull.step_force {
            step_force.force += force;
            step_force.torque += torque;
        } else {
            commands
                .entity(hull.entity)
                .insert(StepForce3d { force, torque });
        }
    }
}

fn positive(value: f32) -> f32 {
    if value.is_finite() {
        value.max(0.0)
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use crate::Water3d;
    use nara_app::FixedTime;
    use nara_core::{Quat, Vec2};
    use nara_physics3d::{Collider3d, Physics3dPlugin, PhysicsWorld3d};

    use super::*;
    use nara_scene::spatial::Transform3d;

    #[test]
    fn fft_buoyancy_samples_the_resolved_wind_and_integrated_clock() {
        use nara_core::Affine3A;
        use nara_render_data::HydrologyWaterBody3d;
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
                Transform3d {
                    translation: center,
                    rotation,
                    scale: Vec3::new(2.0, 1.0, 0.5),
                },
            ));
            let [dry, wet, control] = [1.9, 2.1, 4.0].map(|x| {
                world
                    .spawn((
                        Transform3d::from_translation(center + rotation * Vec3::X * x),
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
                Collider3d::Cuboid {
                    half_extents: Vec3::new(0.6, 0.1, 0.6),
                },
                MassProperties3d::mass(1.0),
                Transform3d::from_translation(start),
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
                Transform3d::from_translation(Vec3::new(0.0, -0.2, 0.0)),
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
                Transform3d::from_translation(Vec3::new(0.0, -0.25, 0.0)),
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
}
