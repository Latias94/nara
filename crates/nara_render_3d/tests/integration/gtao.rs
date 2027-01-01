use nara_render_3d::GtaoSettings;

#[test]
fn settings_require_positive_finite_parameters() {
    let defaults = GtaoSettings::default();
    assert!(defaults.is_active());
    assert!(
        !GtaoSettings {
            enabled: false,
            ..defaults
        }
        .is_active()
    );
    for disabled in [0.0, -1.0, f32::INFINITY, f32::NAN] {
        assert!(
            !GtaoSettings {
                radius: disabled,
                ..defaults
            }
            .is_active()
        );
        assert!(
            !GtaoSettings {
                intensity: disabled,
                ..defaults
            }
            .is_active()
        );
    }
}
