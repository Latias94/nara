use super::*;
use crate::WindowResolution;

fn mode(width: u32, height: u32, refresh: u32, depth: u16) -> VideoModeDescription {
    VideoModeDescription {
        extent: PhysicalSize::new(width, height),
        refresh_rate_millihertz: refresh,
        bit_depth: depth,
    }
}

#[test]
fn exclusive_selection_requires_exact_extent_before_comparing_quality() {
    let modes = [
        mode(1920, 1080, 240_000, 32),
        mode(1280, 800, 144_000, 32),
        mode(1280, 720, 60_000, 24),
    ];

    assert_eq!(
        select_exclusive_mode(PhysicalSize::new(1280, 720), modes).unwrap(),
        2,
    );
}

#[test]
fn exclusive_selection_prefers_refresh_then_bit_depth() {
    let modes = [
        mode(1280, 720, 60_000, 32),
        mode(1280, 720, 144_000, 24),
        mode(1280, 720, 120_000, 48),
        mode(1280, 720, 144_000, 32),
    ];

    assert_eq!(
        select_exclusive_mode(PhysicalSize::new(1280, 720), modes).unwrap(),
        3,
    );
}

#[test]
fn exclusive_selection_rejects_missing_or_nonmatching_modes() {
    let extent = PhysicalSize::new(1280, 720);
    for modes in [Vec::new(), vec![mode(1920, 1080, 60_000, 32)]] {
        let error = select_exclusive_mode(extent, modes).unwrap_err();
        assert!(matches!(error, AppRunError::Runner { .. }));
        assert!(error.to_string().contains("1280x720 physical pixels"));
    }
}

#[test]
fn exclusive_requires_a_primary_monitor_without_downgrading() {
    let mut window = Window::new("exclusive", WindowResolution::new(1280, 720));
    window.mode = WindowMode::Fullscreen;

    let error = initial_fullscreen(&window, None).unwrap_err();
    assert!(matches!(error, AppRunError::Runner { .. }));
    assert!(error.to_string().contains("primary monitor"));
}

#[test]
fn windowed_and_borderless_do_not_require_a_primary_monitor() {
    let mut window = Window::default();
    assert_eq!(initial_fullscreen(&window, None).unwrap(), None);

    window.mode = WindowMode::BorderlessFullscreen;
    assert_eq!(
        initial_fullscreen(&window, None).unwrap(),
        Some(Fullscreen::Borderless(None)),
    );
}
