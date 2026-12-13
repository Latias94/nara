use nara_window::{
    CursorGrabMode, CursorIcon, CursorOptions, Window, WindowCursorHint, WindowId, WindowImeRect,
    WindowImeState,
};

#[cfg(feature = "runtime")]
#[test]
fn windows_install_independent_cursor_and_ime_components() {
    let mut world = nara_ecs::World::new();
    let primary = world.spawn(Window::default()).id();
    let cursor = CursorOptions {
        icon: CursorIcon::Text,
        visible: false,
        grab_mode: CursorGrabMode::Locked,
    };
    let hint = WindowCursorHint::Fallback(CursorIcon::ColResize);
    let ime = WindowImeState {
        enabled: true,
        candidate_rect: Some(WindowImeRect::new([12.0, 24.0], [1.0, 18.0])),
    };
    let secondary = world
        .spawn((
            Window::default().with_id(WindowId::new(2)),
            cursor,
            hint,
            ime,
        ))
        .id();

    assert_eq!(
        world.get::<CursorOptions>(primary),
        Some(&CursorOptions::default())
    );
    assert_eq!(
        world.get::<WindowCursorHint>(primary),
        Some(&WindowCursorHint::Inherit)
    );
    assert_eq!(
        world.get::<WindowImeState>(primary),
        Some(&WindowImeState::default())
    );
    assert_eq!(world.get::<CursorOptions>(secondary), Some(&cursor));
    assert_eq!(world.get::<WindowCursorHint>(secondary), Some(&hint));
    assert_eq!(world.get::<WindowImeState>(secondary), Some(&ime));
}

#[cfg(feature = "runtime")]
#[test]
fn cursor_builder_seeds_the_component_and_allows_live_overrides() {
    let mut world = nara_ecs::World::new();
    let initial = CursorOptions::locked_hidden();
    let configured = Window::default().with_cursor(initial);
    let window = world.spawn(configured.clone()).id();
    assert_eq!(world.get::<CursorOptions>(window), Some(&initial));

    world.entity_mut(window).insert(CursorOptions::default());
    assert_eq!(
        world.get::<CursorOptions>(window),
        Some(&CursorOptions::default())
    );

    let explicit = CursorOptions {
        icon: CursorIcon::Text,
        ..CursorOptions::default()
    };
    let override_window = world.spawn((configured, explicit)).id();
    assert_eq!(world.get::<CursorOptions>(override_window), Some(&explicit));
}
