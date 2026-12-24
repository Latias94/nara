use nara_window::{CursorOptions, Window, WindowId, WindowLevel, WindowMode, WindowResolution};

#[test]
fn default_window_has_non_zero_resolution() {
    let window = Window::default();

    assert_eq!(window.id, WindowId::PRIMARY);
    assert_eq!(window.title, "nara");
    assert!(!window.resolution.is_zero_sized());
    assert!(window.resizable);
    assert!(window.decorations);
    assert!(!window.transparent);
    assert_eq!(window.window_level, WindowLevel::Normal);
    assert_eq!(window.min_inner_size, None);
    assert_eq!(window.max_inner_size, None);
    assert_eq!(window.initial_cursor, CursorOptions::default());
}

#[test]
fn window_builders_preserve_existing_constructor_data() {
    let resolution = WindowResolution::new(960, 540).with_scale_factor(1.5);
    let cursor = CursorOptions::locked_hidden();
    let window = Window::new("configured", resolution)
        .with_id(WindowId::new(7))
        .with_resizable(false)
        .with_decorations(false)
        .with_transparent(true)
        .with_window_level(WindowLevel::AlwaysOnBottom)
        .with_min_inner_size((320, 180))
        .with_max_inner_size(Some((1920, 1080)))
        .with_mode(WindowMode::BorderlessFullscreen)
        .with_cursor(cursor);

    assert_eq!(window.id, WindowId::new(7));
    assert_eq!(window.title, "configured");
    assert_eq!(window.resolution, resolution);
    assert!(!window.resizable);
    assert!(!window.decorations);
    assert!(window.transparent);
    assert_eq!(window.window_level, WindowLevel::AlwaysOnBottom);
    assert_eq!(window.min_inner_size, Some((320, 180)));
    assert_eq!(window.max_inner_size, Some((1920, 1080)));
    assert_eq!(window.mode, WindowMode::BorderlessFullscreen);
    assert_eq!(window.initial_cursor, cursor);

    let window = window.with_min_inner_size(None).with_max_inner_size(None);
    assert_eq!(window.min_inner_size, None);
    assert_eq!(window.max_inner_size, None);
}

#[test]
fn zero_sized_resolution_is_detected() {
    assert!(WindowResolution::new(0, 720).is_zero_sized());
    assert!(WindowResolution::new(1280, 0).is_zero_sized());
    assert!(!WindowResolution::new(1280, 720).is_zero_sized());
}
