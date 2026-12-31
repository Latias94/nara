use super::*;
use crate::WindowViewportMetrics;

#[test]
fn android_content_is_physical_and_tracks_rotation_dpi_and_transient_zero_size() {
    let padding = WindowSafeAreaInsets::new(0., 0., 24., 0.).unwrap();
    let portrait = WindowResolution::new(400, 800).with_scale_factor(2.);
    let rect = Some([-2, 60, 392, 780]);
    let sample = mobile_resolution(portrait, rect, Default::default(), padding);
    let safe = |r| {
        WindowViewportMetrics::from_resolution(r, 1)
            .unwrap()
            .safe_content_rect()
    };
    assert_eq!(safe(sample).min, [0., 30.]);
    assert_eq!(safe(sample).max, [188., 390.]);
    let old = sample.safe_area_insets;
    let dpi = mobile_resolution(portrait.with_scale_factor(4.), rect, old, padding);
    assert_eq!(safe(dpi).min, [0., 15.]);
    assert_eq!(safe(dpi).max, [94., 195.]);
    let zero = mobile_resolution(WindowResolution::new(0, 0), Some([0; 4]), old, padding);
    assert_eq!(zero.safe_area_insets, old);
    assert_eq!(safe(zero).max, [0.; 2]);
    let landscape = WindowResolution::new(800, 400).with_scale_factor(2.);
    assert_eq!(
        mobile_resolution(landscape, rect, old, padding).safe_area_insets,
        old
    );
    let rotated = mobile_resolution(landscape, Some([60, 0, 800, 400]), old, padding);
    assert_eq!(safe(rotated).min, [30., 0.]);
    assert_eq!(safe(rotated).max, [388., 200.]);
    let full = mobile_resolution(landscape, Some([-5, -2, 805, 402]), old, Default::default());
    assert_eq!(full.safe_area_insets, WindowSafeAreaInsets::default());
}

#[test]
fn ios_inner_size_is_already_safe_and_never_inherits_system_insets() {
    let safe = WindowResolution::new(1170, 2304).with_scale_factor(3.);
    let stale = WindowSafeAreaInsets::new(4., 120., 4., 60.).unwrap();
    assert_eq!(
        mobile_resolution(safe, None, stale, Default::default()),
        safe
    );
    let padding = WindowSafeAreaInsets::new(3., 6., 0., 0.).unwrap();
    let result = mobile_resolution(safe, None, stale, padding);
    assert_eq!(result.safe_area_insets, padding);
    assert_eq!(mobile_resolution(result, None, padding, padding), result);
}
