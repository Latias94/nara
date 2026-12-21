#[test]
fn low_light_parameters_sanitize_nonfinite_and_extreme_ev_values() {
    use super::{AutoExposure3d, Extent2d, Params, ViewportRect};

    let viewport = ViewportRect::from_extent(Extent2d::new(16, 8).unwrap()).unwrap();
    let defaults = AutoExposure3d::default();
    for value in [f32::NAN, f32::NEG_INFINITY, f32::INFINITY] {
        let params = Params::new(
            AutoExposure3d {
                low_light_threshold_ev: value,
                low_light_bias_ev: value,
                ..defaults
            },
            viewport,
            value,
        );
        assert_eq!(
            params.low_light_threshold_ev,
            defaults.low_light_threshold_ev
        );
        assert_eq!(params.low_light_bias_ev, defaults.low_light_bias_ev);
        assert_eq!(params.adaptation[2], 0.0);
    }
    let params = Params::new(
        AutoExposure3d {
            low_light_threshold_ev: f32::MAX,
            low_light_bias_ev: f32::MIN,
            ..defaults
        },
        viewport,
        1.0,
    );
    assert_eq!(params.low_light_threshold_ev, 20.0);
    assert_eq!(params.low_light_bias_ev, -20.0);
    assert_eq!(params.adaptation[2], 0.25);

    let params = Params::new(
        AutoExposure3d {
            low_light_threshold_ev: f32::MIN,
            low_light_bias_ev: f32::MAX,
            ..defaults
        },
        viewport,
        0.0,
    );
    assert_eq!(params.low_light_threshold_ev, -20.0);
    assert_eq!(params.low_light_bias_ev, 0.0);
}
