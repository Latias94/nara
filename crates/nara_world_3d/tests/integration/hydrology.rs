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
    assert!(summer.submerged);
    assert_eq!(summer.surface_y, 0.0);
    assert_eq!(summer.flow_velocity, Vec2::Y);
    field.rebuild([&river], [], winter());
    let bank = field.sample_water([1.85, 0.1, 4.0]).unwrap();
    let center = field.sample_water([0.0, -0.1, 4.0]).unwrap();
    assert!(!bank.submerged);
    assert!(bank.bank_distance < 0.2 && bank.depth < 0.15);
    assert!(
        bank.ice_coverage > 0.6 && bank.ice_thickness >= 0.08,
        "{bank:?}"
    );
    assert!(bank.flow_velocity.length() < 0.03, "{bank:?}");
    assert_eq!(center.ice_thickness, 0.0);
    assert!(center.flow_velocity.y > 0.3);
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
