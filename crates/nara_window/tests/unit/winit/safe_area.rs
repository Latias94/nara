use super::*;
use crate::WindowViewportMetrics;

#[test]
fn android_content_is_physical_and_tracks_rotation_dpi_and_transient_zero_size() {
    let padding = WindowSafeAreaInsets::new(0., 0., 24., 0.).unwrap();
    let portrait = WindowResolution::new(400, 800).with_scale_factor(2.);
    let rect = [-2, 60, 392, 780];
    let mut system = SystemSafeArea::default();
    let mut sample_rect = |resolution, rect, padding| {
        system.android(resolution, rect);
        system.apply(resolution, padding)
    };
    let sample = sample_rect(portrait, rect, padding);
    let safe = |r| {
        WindowViewportMetrics::from_resolution(r, 1)
            .unwrap()
            .safe_content_rect()
    };
    assert_eq!(safe(sample).min, [0., 30.]);
    assert_eq!(safe(sample).max, [188., 390.]);
    let old = sample.safe_area_insets;
    let dpi = sample_rect(portrait.with_scale_factor(4.), rect, padding);
    assert_eq!(safe(dpi).min, [0., 15.]);
    assert_eq!(safe(dpi).max, [94., 195.]);
    let zero = sample_rect(WindowResolution::new(0, 0), [0; 4], padding);
    assert_eq!(zero.safe_area_insets, old);
    assert_eq!(safe(zero).max, [0.; 2]);
    let landscape = WindowResolution::new(800, 400).with_scale_factor(2.);
    assert_eq!(sample_rect(landscape, rect, padding).safe_area_insets, old);
    let rotated = sample_rect(landscape, [60, 0, 800, 400], padding);
    assert_eq!(safe(rotated).min, [30., 0.]);
    assert_eq!(safe(rotated).max, [388., 200.]);
    let full = sample_rect(landscape, [-5, -2, 805, 402], Default::default());
    assert_eq!(full.safe_area_insets, WindowSafeAreaInsets::default());
}

#[test]
fn stale_android_rect_never_retains_game_padding_or_consumes_expanded_width() {
    let mut system = SystemSafeArea::default();
    let portrait = WindowResolution::new(400, 800);
    let rect = [0, 60, 400, 780];
    system.android(portrait, rect);
    let padding = WindowSafeAreaInsets::new(40., 90., 32., 25.).unwrap();
    assert_eq!(system.apply(portrait, padding).safe_area_insets, padding);
    let expanded = WindowResolution::new(800, 800);
    for invalid in [[0; 4], rect, rect] {
        system.android(expanded, invalid);
        assert_eq!(
            system.apply(expanded, Default::default()).safe_area_insets,
            WindowSafeAreaInsets::new(0., 60., 0., 20.).unwrap()
        );
    }
    system.android(expanded, [5, 40, 799, 790]);
    assert_eq!(
        system.insets,
        WindowSafeAreaInsets::new(5., 40., 1., 10.).unwrap()
    );
}

#[test]
fn android_intersects_small_single_axis_overshoots_but_rejects_rotation() {
    let mut system = SystemSafeArea::default();
    let portrait = WindowResolution::new(400, 800);
    system.android(portrait, [0, 60, 403, 780]);
    assert_eq!(
        system.insets,
        WindowSafeAreaInsets::new(0., 60., 0., 20.).unwrap()
    );
    system.android(portrait, [4, 60, 390, 802]);
    system.android(portrait, [0, 0, 800, 400]);
    assert_eq!(
        system.insets,
        WindowSafeAreaInsets::new(4., 60., 10., 0.).unwrap()
    );
}

#[test]
fn ios_safe_rect_is_relative_to_full_touch_and_render_extent() {
    let mut system = SystemSafeArea::default();
    for (outer, inner, offset, min, max) in [
        (
            (1170, 2532),
            (1170, 2289),
            (0, 141),
            [0., 47.],
            [390., 810.],
        ),
        (
            (2532, 1170),
            (2250, 1107),
            (141, 0),
            [47., 0.],
            [797., 369.],
        ),
    ] {
        system.ios(outer, (-60, 30), inner, (offset.0 - 60, offset.1 + 30));
        let full = WindowResolution::new(outer.0, outer.1).with_scale_factor(3.);
        let result = system.apply(full, Default::default());
        assert_eq!(result.physical_extent(), outer);
        let safe = WindowViewportMetrics::from_resolution(result, 1)
            .unwrap()
            .safe_content_rect();
        let touch = super::super::input_events::logical_position(
            winit::dpi::PhysicalPosition::new(f64::from(offset.0), f64::from(offset.1)),
            result.scale_factor,
        );
        assert_eq!(touch.to_array().map(f64::from), min);
        assert_eq!(safe.min, min);
        assert_eq!(safe.max, max);
        assert_eq!(system.apply(result, Default::default()), result);
    }
}
