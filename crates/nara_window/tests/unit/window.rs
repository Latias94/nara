use super::*;

#[test]
fn monitor_snapshot_distinguishes_current_and_primary_monitors() {
    let window = WindowId::new(2);
    let primary = MonitorInfo {
        name: Some("Display".into()),
        physical_width: 2560,
        physical_height: 1440,
        refresh_rate_millihertz: Some(144_000),
        scale_factor: 1.25,
        is_primary: true,
    };
    let secondary = MonitorInfo {
        name: None,
        refresh_rate_millihertz: None,
        scale_factor: 2.0,
        is_primary: false,
        ..primary.clone()
    };
    let monitors = Monitors {
        available: vec![secondary.clone(), primary.clone()],
        current: BTreeMap::from([(window, 0)]),
    };

    assert_eq!(monitors.primary(), Some(&primary));
    assert_eq!(monitors.current(window), Some(&secondary));
    assert_eq!(monitors.current(WindowId::PRIMARY), None);
    assert_eq!(monitors.as_slice(), &[secondary, primary]);
    assert_eq!(Monitors::default().primary(), None);
    assert!(Monitors::default().as_slice().is_empty());
}

#[test]
fn resolution_requires_positive_finite_scale() {
    let resolution = WindowResolution::default();
    for scale in [0.0, -0.0, -1.5, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        assert_eq!(resolution.with_scale_factor(scale).scale_factor, 1.0);
    }
    assert_eq!(resolution.with_scale_factor(0.75).scale_factor, 0.75);
}
