use super::*;
use nara_core::Vec2;

#[test]
fn wind_repeats_and_is_continuous_at_tile_boundaries() {
    let wind = WorldWind3d::default();
    let point = Vec2::new(0.0, 8.0);
    let sample = wind.sample_wind(point, 0.0);
    for axis in [Vec2::X, Vec2::Y] {
        assert!(sample.abs_diff_eq(wind.sample_wind(point + wind.noise_scale * axis, 0.0), 1e-5));
        assert!(
            wind.sample_wind(point + 1e-4 * axis, 0.0)
                .abs_diff_eq(wind.sample_wind(point - 1e-4 * axis, 0.0), 1e-3)
        );
    }
    assert_ne!(wind.sample_wind(point, 1.0), sample);
    assert_eq!(
        WorldWind3d { speed: 0.0, ..wind }.sample_wind(point, 1.0),
        Vec2::ZERO
    );
}
