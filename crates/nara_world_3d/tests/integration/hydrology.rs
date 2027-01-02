use nara_core::{Vec2, Vec3};
use nara_scene::EnvironmentFrame3d;
use nara_world_3d::{
    HydrologyField3d, River3d, RiverControlPoint3d, WaterPhase3d, WaterSurfaceQuery,
};

pub(super) fn winter() -> EnvironmentFrame3d {
    let mut frame = EnvironmentFrame3d {
        temperature_c: -16.0,
        ..Default::default()
    };
    frame.surface_targets.frost = 1.0;
    frame
}

#[test]
fn river_spline_crosses_authored_knots_with_continuous_tangent() {
    let river = River3d {
        points: [
            Vec3::ZERO,
            Vec3::new(3.0, 1.0, 5.0),
            Vec3::new(-2.0, 2.0, 10.0),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, position)| RiverControlPoint3d {
            position,
            half_width: 1.0 + i as f32,
            ..Default::default()
        })
        .collect(),
        ..Default::default()
    };
    for (i, point) in river.points.iter().enumerate() {
        assert_eq!(river.sample(i as f32), Some(*point));
    }
    let [a, b, c] = [0.999, 1.0, 1.001].map(|t| river.sample(t).unwrap().position);
    assert!((b - a).normalize().dot((c - b).normalize()) > 0.999);
    assert_eq!(river.sample(0.5).unwrap().half_width, 1.5);
    assert!(river.sample(f32::NAN).is_none());
}

#[test]
fn hydrology_freezes_shallow_banks_first_and_preserves_channel_flow() {
    let river = River3d::default();
    let mut field = HydrologyField3d::default();
    field.rebuild([&river], [], EnvironmentFrame3d::default());
    let summer = field.sample_water([0.0, -0.1, 4.0]).unwrap();
    assert!(summer.is_submerged(-0.1));
    assert_eq!(summer.surface_y, 0.0);
    assert_eq!(summer.horizontal_velocity(), Vec2::Y);
    field.rebuild([&river], [], winter());
    let bank = field.sample_water([1.85, 0.1, 4.0]).unwrap();
    let center = field.sample_water([0.0, -0.1, 4.0]).unwrap();
    assert!(!bank.is_submerged(0.1));
    assert!(bank.bank_distance < 0.2 && bank.depth < 0.15);
    // Verify solid ice AND independent observable attenuation corresponding to > 60% ice coverage:
    // wave_transmission drops below 0.5 and rapids foam (authored 0.25) is suppressed below 0.10.
    assert!(
        bank.is_solid_ice() && bank.wave_transmission() < 0.5 && bank.foam < 0.10,
        "{bank:?}"
    );
    assert!(bank.horizontal_velocity().length() < 0.03, "{bank:?}");
    assert_eq!(center.ice_thickness, 0.0);
    assert!(center.velocity.z > 0.3);
    assert!(field.sample_water([2.1, 0.0, 4.0]).is_none());
}

#[test]
fn water_phase_integrates_through_season_changes() {
    let mut clock = WaterPhase3d::default();
    clock.advance_environment(10_000_000.0, EnvironmentFrame3d::default());
    let summer = clock;
    clock.advance_environment(0.0, winter());
    assert_eq!(clock, summer);
    clock.advance_environment(0.01, winter());
    assert!((clock.flow - summer.flow - 0.0035).abs() < 1e-8);
    assert!((clock.ripple - summer.ripple - 0.0055).abs() < 1e-8);
}

#[test]
fn hydrology_publishes_rebased_water_and_exclusions_inside_the_origin_barrier() {
    use nara_app::{App, CoreStage, FixedTime, RuntimeTimeSettings};
    use nara_asset::AssetPlugin;
    use nara_ecs::{
        ChildOf, Component, Disabled, IntoScheduleConfigs, Res, ResMut, Resource, World,
        bevy_ecs::schedule::{LogLevel, ScheduleBuildSettings},
    };
    use nara_scene::{
        FloatingOrigin3d, FloatingOriginSettings3d, WorldOriginOffset3d, WorldOriginRebase,
        spatial::{OriginExempt, OriginRebaseHandlerSet, SpatialPlugin, Transform},
    };
    use nara_world_3d::{Water3d, WaterExclusion3d, World3dSimulationPlugin};

    #[derive(Component)]
    struct InactiveSource;
    #[derive(Default, Resource)]
    struct ObservedGenerations(Vec<u64>);

    fn assert_field(field: &HydrologyField3d, origin: WorldOriginOffset3d) {
        let exempt_wet = [4.0, -0.5, 0.0];
        let exempt_dry = [0.0, -0.5, 0.0];
        assert_eq!(field.sample_mean_water(exempt_wet).unwrap().surface_y, 0.0);
        assert!(
            field
                .sample(exempt_wet)
                .unwrap()
                .is_submerged(exempt_wet[1])
        );
        assert!(field.is_excluded(exempt_dry));
        assert!(field.sample(exempt_dry).is_none());
        assert!(field.sample_mean_water(exempt_dry).is_none());

        assert_eq!(field.sample([82.0, 1.5, 0.0]).unwrap().surface_y, 2.0);
        assert!(field.is_excluded([78.0, 1.5, 0.0]));
        assert!(field.sample([78.0, 1.5, 0.0]).is_none());
        assert!(
            field
                .sample_river([-24.0, -0.5, 4.0])
                .unwrap()
                .is_submerged(-0.5)
        );
        if origin.generation != 0 {
            assert!(!field.is_excluded(origin.local_to_world_f64(Vec3::new(0., -0.5, 0.))));
            assert!(
                field
                    .sample_mean_water(origin.local_to_world_f64(Vec3::new(4., -0.5, 0.)))
                    .is_none()
            );
        }
    }

    fn wave_at_exempt_body(world: &World) -> nara_world_3d::WaterSample3d {
        world
            .resource::<HydrologyField3d>()
            .sample([4., -0.5, 0.])
            .unwrap()
    }

    let mut app = App::new();
    app.add_plugins((AssetPlugin, SpatialPlugin, World3dSimulationPlugin))
        .unwrap();
    let strict = || ScheduleBuildSettings {
        ambiguity_detection: LogLevel::Error,
        ..Default::default()
    };
    app.set_schedule_build_settings(CoreStage::FixedUpdate, strict())
        .unwrap()
        .set_schedule_build_settings(CoreStage::PostUpdate, strict())
        .unwrap()
        .set_schedule_build_settings(WorldOriginRebase, strict())
        .unwrap()
        .init_resource::<ObservedGenerations>()
        .unwrap()
        .add_systems(
            WorldOriginRebase,
            (|field: Res<HydrologyField3d>,
              origin: Res<WorldOriginOffset3d>,
              mut generations: ResMut<ObservedGenerations>| {
                assert_field(&field, *origin);
                generations.0.push(origin.generation);
            })
            .in_set(OriginRebaseHandlerSet::Observers),
        )
        .unwrap();

    let world = app.world_mut().unwrap();
    world.register_disabling_component::<InactiveSource>();
    *world.resource_mut::<FloatingOriginSettings3d>() = FloatingOriginSettings3d {
        enabled: false,
        rebase_threshold: 8.0,
        ..Default::default()
    };
    let anchor = world
        .spawn((FloatingOrigin3d, Transform::from_xyz(64.0, 0.0, 0.0)))
        .id();
    let exempt = world.spawn((OriginExempt, Disabled)).id();
    let relay = world.spawn(ChildOf(exempt)).id();
    let basin = Water3d::default().with_size(Vec2::splat(10.0));
    world.spawn((basin, Transform::from_xyz(2.0, 0.0, 0.0), ChildOf(relay)));
    world.spawn((WaterExclusion3d::default(), ChildOf(relay)));
    world.spawn((
        basin.with_wave_amplitude(0.0),
        Transform::from_xyz(80.0, 2.0, 0.0),
    ));
    world.spawn((
        WaterExclusion3d::default(),
        Transform::from_xyz(78.0, 2.0, 0.0),
    ));
    world.spawn((
        basin,
        Transform::from_xyz(2.0, 1.0, 0.0),
        ChildOf(relay),
        Disabled,
    ));
    world.spawn((
        WaterExclusion3d::default(),
        Transform::from_xyz(4.0, 0.0, 0.0),
        ChildOf(relay),
        InactiveSource,
    ));
    let mut river = River3d::default();
    for point in &mut river.points {
        point.position.x = -24.0;
    }
    world.spawn(river);

    let step = FixedTime::DEFAULT_TIMESTEP;
    app.step_fixed(step).unwrap();
    let world = app.world();
    assert_field(world.resource(), *world.resource());
    let mut expected_phase = *world.resource::<WaterPhase3d>();

    app.world_mut()
        .unwrap()
        .resource_mut::<FloatingOriginSettings3d>()
        .enabled = true;
    app.step_fixed(step).unwrap();
    let world = app.world();
    expected_phase.advance_environment(step.as_secs_f64(), EnvironmentFrame3d::default());
    assert_eq!(*world.resource::<WaterPhase3d>(), expected_phase);
    assert_eq!(world.resource::<ObservedGenerations>().0, [1]);
    let first_wave = wave_at_exempt_body(world);

    let world = app.world_mut().unwrap();
    world
        .resource_mut::<RuntimeTimeSettings>()
        .set_time_scale(0.0)
        .unwrap();
    world.get_mut::<Transform>(anchor).unwrap().translation.x = 32.0;
    app.update_with_delta(step).unwrap();
    let world = app.world();
    assert_eq!(world.resource::<ObservedGenerations>().0, [1, 2]);
    assert_eq!(*world.resource::<WaterPhase3d>(), expected_phase);
    assert_eq!(wave_at_exempt_body(world), first_wave);

    app.step_fixed(step).unwrap();
    let world = app.world();
    expected_phase.advance_environment(step.as_secs_f64(), EnvironmentFrame3d::default());
    assert_eq!(*world.resource::<WaterPhase3d>(), expected_phase);
    assert_field(world.resource(), *world.resource());
    assert_ne!(wave_at_exempt_body(world), first_wave);
}
