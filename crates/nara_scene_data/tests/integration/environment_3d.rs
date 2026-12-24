use glam::DVec2;
use nara_core::Vec2;
use nara_ecs::World;
use nara_scene_data::spatial::{
    EnvironmentFrame3d, EnvironmentHistory3d, SurfaceAccumulationTargets3d, WindPhase3d,
    WorldWind3d,
};

#[test]
fn wind_rate_changes_preserve_integrated_phase_after_ten_thousand_seconds() {
    let original = WorldWind3d {
        direction: Vec2::X,
        speed: 2.0,
        gust_frequency: 0.25,
        ..Default::default()
    };
    let mut phase = WindPhase3d::default();
    phase.advance(&original, 10_000.375);
    let previous = phase;
    let next = WorldWind3d {
        speed: 8.0,
        gust_frequency: 2.0,
        ..original
    };
    phase.advance(&next, 0.0);
    assert_eq!(phase, previous);
    phase.advance(&next, 0.5);
    assert_eq!(
        phase.advection() - previous.advection(),
        DVec2::new(4.0, 0.0)
    );
    assert_eq!(phase.wave_phase() - previous.wave_phase(), 4.0);
    assert_eq!(phase.gust_phase(), previous.gust_phase());
    phase.advance(&next, 0.125);
    assert_eq!(phase.gust_phase(), previous.gust_phase() + 0.25);
    assert_eq!(phase.virtual_seconds(), 10_001.0);

    let turned = WorldWind3d {
        direction: Vec2::Y,
        ..next
    };
    let previous = phase;
    phase.advance(&turned, 0.5);
    assert_eq!(
        phase.advection() - previous.advection(),
        DVec2::new(0.0, 4.0)
    );
    for invalid in [f64::NAN, f64::INFINITY, -1.0, f64::MAX] {
        let previous = phase;
        phase.advance(&turned, invalid);
        assert_eq!(phase, previous);
    }
}

#[test]
fn cyclic_climate_interpolates_smoothly_through_all_boundaries() {
    for phase in 0..4 {
        let (left, middle, right) = (-0.01, 0.0, 0.01);
        let weights = [left, middle, right].map(|delta| {
            let frame = EnvironmentFrame3d::from_cyclic_phase(phase as f32 + delta);
            assert!((0.0..4.0).contains(&frame.cyclic_phase));
            assert!((frame.climate_weights.iter().sum::<f32>() - 1.0).abs() < 1e-6);
            assert!(
                frame
                    .climate_weights
                    .iter()
                    .all(|w| (0.0..=1.0).contains(w))
            );
            frame.climate_weights
        });
        assert_eq!(weights[1][phase], 1.0);
        assert!(weights[0][(phase + 3) % 4] > 0.0);
        assert!(weights[2][(phase + 1) % 4] > 0.0);
        for state in 0..4 {
            assert!((weights[0][state] - weights[2][state]).abs() < 0.00031);
        }
    }
    assert_eq!(
        EnvironmentFrame3d::from_cyclic_phase(-0.01),
        EnvironmentFrame3d::from_cyclic_phase(3.99)
    );
    assert_eq!(
        EnvironmentFrame3d::from_cyclic_phase(f32::NAN),
        EnvironmentFrame3d::default()
    );
}

#[test]
fn history_publishes_one_sanitized_snapshot_and_retains_previous_inputs() {
    let initial = EnvironmentFrame3d::from_cyclic_phase(1.5);
    let mut world = World::new();
    world.insert_resource(EnvironmentHistory3d::new(initial));
    let mut history = world.resource_mut::<EnvironmentHistory3d>();
    let next = EnvironmentFrame3d {
        climate_weights: [f32::MAX, f32::MAX, f32::NAN, -1.0],
        cyclic_phase: 4.25,
        temperature_c: f32::NEG_INFINITY,
        moisture: 1.5,
        precipitation: f32::NAN,
        surface_targets: SurfaceAccumulationTargets3d {
            snow: 0.5,
            wetness: 2.0,
            litter: -1.0,
            frost: f32::INFINITY,
        },
        ..initial
    };
    history.advance_with(next, 0.25);
    let current = *history.current();
    assert_eq!(
        history.previous(),
        EnvironmentHistory3d::new(initial).current()
    );
    assert_eq!(current.wind_phase.virtual_seconds(), 0.25);
    assert_eq!(current.climate_weights, [0.5, 0.5, 0.0, 0.0]);
    assert_eq!(current.cyclic_phase, 0.25);
    assert_eq!(current.temperature_c, 20.0);
    assert_eq!([current.moisture, current.precipitation], [1.0, 0.0]);
    assert_eq!(
        current.surface_targets,
        SurfaceAccumulationTargets3d {
            snow: 0.5,
            wetness: 1.0,
            litter: 0.0,
            frost: 0.0
        }
    );
    history.advance(0.125);
    assert_eq!(*history.previous(), current);
    assert_eq!(history.current().wind_phase.virtual_seconds(), 0.375);
}

#[test]
fn immediate_environment_change_keeps_wind_phase_and_advances_at_new_rates() {
    let mut history = EnvironmentHistory3d::new(EnvironmentFrame3d {
        wind: WorldWind3d {
            direction: Vec2::X,
            speed: 4.0,
            gust_frequency: 0.5,
            ..Default::default()
        },
        ..Default::default()
    });
    history.advance(0.5);
    let phase = history.current().wind_phase;
    let new_wind = WorldWind3d {
        direction: Vec2::Y * 2.0,
        speed: 8.0,
        gust_frequency: 1.0,
        ..Default::default()
    };
    history.snap_preserving_wind_phase(EnvironmentFrame3d {
        wind: new_wind,
        wind_phase: WindPhase3d::at_time(&new_wind, 50.0),
        moisture: 2.0,
        ..EnvironmentFrame3d::from_cyclic_phase(2.0)
    });
    let snapped = *history.current();
    assert_eq!(history.previous(), &snapped);
    assert_eq!(snapped.wind_phase, phase);
    assert_eq!(snapped.wind.direction, Vec2::Y);
    assert_eq!(snapped.moisture, 1.0);
    assert_eq!(snapped.climate_weights, [0.0, 0.0, 1.0, 0.0]);

    history.advance(0.25);
    let advanced = history.current().wind_phase;
    assert_eq!(history.previous(), &snapped);
    assert_eq!(advanced.advection(), DVec2::new(2.0, 2.0));
    assert_eq!(advanced.gust_phase(), 0.5);
    assert_eq!(advanced.wave_phase(), 4.0);
    assert_eq!(advanced.virtual_seconds(), 0.75);
}
