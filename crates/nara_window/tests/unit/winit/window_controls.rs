use super::*;

#[test]
fn initial_attributes_apply_desktop_properties_and_physical_limits() {
    let defaults = window_attributes(&Window::default(), true);
    #[cfg(any(target_os = "ios", target_os = "android", target_arch = "wasm32"))]
    assert_eq!(defaults.inner_size, None);
    #[cfg(not(any(target_os = "ios", target_os = "android", target_arch = "wasm32")))]
    assert_eq!(
        defaults.inner_size,
        Some(PhysicalSize::new(1280, 720).into())
    );
    assert!(defaults.decorations);
    assert!(defaults.resizable);
    assert!(!defaults.transparent);
    assert_eq!(defaults.window_level, WinitWindowLevel::Normal);
    assert_eq!(defaults.min_inner_size, None);
    assert_eq!(defaults.max_inner_size, None);

    let window = Window::default()
        .with_resizable(false)
        .with_decorations(false)
        .with_transparent(true)
        .with_window_level(WindowLevel::AlwaysOnBottom)
        .with_min_inner_size((320, 180))
        .with_max_inner_size((1600, 900));
    let attributes = window_attributes(&window, false);
    assert_eq!(attributes.title, window.title);
    assert!(!attributes.resizable);
    assert!(!attributes.decorations);
    assert!(attributes.transparent);
    assert!(!attributes.visible);
    assert!(!attributes.active);
    assert_eq!(attributes.window_level, WinitWindowLevel::AlwaysOnBottom);
    assert_eq!(
        attributes.min_inner_size,
        Some(PhysicalSize::new(320, 180).into())
    );
    assert_eq!(
        attributes.max_inner_size,
        Some(PhysicalSize::new(1600, 900).into())
    );
}

#[test]
fn property_sync_emits_only_changed_values_and_can_clear_size_limits() {
    use WindowPropertyChange::*;

    let initial = Window::default();
    let mut applied = AppliedWindowProperties::new(&initial, 1.0);
    applied.sync(&initial, |_| {
        panic!("startup properties were already applied")
    });
    applied.sync_size_limits(&initial, ClientResizeTarget::Windowed, 1.0, |_| {
        panic!("startup limits were already applied")
    });

    let changed = Window {
        title: "updated".into(),
        ..initial
            .with_resizable(false)
            .with_decorations(false)
            .with_window_level(WindowLevel::AlwaysOnTop)
            .with_min_inner_size((480, 270))
            .with_max_inner_size((1920, 1080))
    };
    let mut changes = Vec::new();
    applied.sync(&changed, |change| changes.push(change));
    applied.sync_size_limits(&changed, ClientResizeTarget::Windowed, 1.0, |change| {
        changes.push(change)
    });
    assert_eq!(
        changes,
        [
            Title("updated"),
            Resizable(false),
            Decorations(false),
            Level(WinitWindowLevel::AlwaysOnTop),
            MinInnerSize(Some(PhysicalSize::new(480, 270))),
            MaxInnerSize(Some(PhysicalSize::new(1920, 1080))),
        ],
    );
    applied.sync(&changed, |_| {
        panic!("unchanged properties should stay applied")
    });
    applied.sync_size_limits(&changed, ClientResizeTarget::Windowed, 1.0, |_| {
        panic!("unchanged limits should stay applied")
    });

    let cleared = changed
        .with_window_level(WindowLevel::Normal)
        .with_min_inner_size(None)
        .with_max_inner_size(None);
    let mut changes = Vec::new();
    applied.sync(&cleared, |change| changes.push(change));
    applied.sync_size_limits(&cleared, ClientResizeTarget::Windowed, 1.0, |change| {
        changes.push(change)
    });
    assert_eq!(
        changes,
        [
            Level(WinitWindowLevel::Normal),
            MinInnerSize(None),
            MaxInnerSize(None)
        ]
    );
}

#[test]
fn live_limits_cannot_resize_a_fullscreen_client_and_are_applied_after_exit() {
    use ClientResizeTarget::*;
    use WindowPropertyChange::*;

    let initial = Window::default().with_resizable(false);
    let mut applied = AppliedWindowProperties::new(&initial, 1.0);
    let window = initial
        .with_resizable(true)
        .with_min_inner_size((640, 480))
        .with_max_inner_size((600, 900));
    let mut changes = Vec::new();
    applied.sync(&window, |change| changes.push(change));
    for target in [Fullscreen, AwaitingWindowed] {
        applied.sync_size_limits(&window, target, 1.0, |_| {
            panic!("a size limit can resize the fullscreen client")
        });
    }
    applied.sync_size_limits(&window, Windowed, 1.0, |change| changes.push(change));
    assert_eq!(
        changes,
        [
            Resizable(true),
            MinInnerSize(Some(PhysicalSize::new(640, 480))),
            MaxInnerSize(Some(PhysicalSize::new(640, 900)))
        ],
    );
}

#[test]
fn changing_disjoint_size_limits_keeps_each_intermediate_range_valid() {
    use WindowPropertyChange::{MaxInnerSize, MinInnerSize};

    let low = Window::default()
        .with_min_inner_size((300, 250))
        .with_max_inner_size((400, 350));
    let high = low
        .clone()
        .with_min_inner_size((600, 450))
        .with_max_inner_size((800, 650));
    let crossed = high
        .clone()
        .with_min_inner_size((900, 250))
        .with_max_inner_size((1000, 350));
    let mut applied = AppliedWindowProperties::new(&low, 1.0);
    for (window, expected) in [
        (
            &high,
            vec![
                MaxInnerSize(Some(PhysicalSize::new(800, 650))),
                MinInnerSize(Some(PhysicalSize::new(600, 450))),
            ],
        ),
        (
            &crossed,
            vec![
                MaxInnerSize(None),
                MinInnerSize(Some(PhysicalSize::new(900, 250))),
                MaxInnerSize(Some(PhysicalSize::new(1000, 350))),
            ],
        ),
        (
            &low,
            vec![
                MinInnerSize(Some(PhysicalSize::new(300, 250))),
                MaxInnerSize(Some(PhysicalSize::new(400, 350))),
            ],
        ),
    ] {
        let mut changes = Vec::new();
        applied.sync_size_limits(window, ClientResizeTarget::Windowed, 1.0, |change| {
            changes.push(change)
        });
        assert_eq!(changes, expected);
    }
}

#[test]
fn scale_change_reapplies_physical_limits_once_when_windowed() {
    use ClientResizeTarget::*;
    use WindowPropertyChange::{MaxInnerSize, MinInnerSize};

    let window = Window::default()
        .with_min_inner_size((480, 270))
        .with_max_inner_size((640, 480));
    let mut applied = AppliedWindowProperties::new(&window, 1.0);
    for target in [Fullscreen, AwaitingWindowed] {
        applied.sync_size_limits(&window, target, 2.0, |_| {
            panic!("DPI must not trigger setters during the fullscreen transition")
        });
    }
    let min = MinInnerSize(Some(PhysicalSize::new(480, 270)));
    let max = MaxInnerSize(Some(PhysicalSize::new(640, 480)));
    let mut changes = Vec::new();
    applied.sync_size_limits(&window, Windowed, 2.0, |change| changes.push(change));
    assert_eq!(changes, [min, max]);
    applied.sync_size_limits(&window, Windowed, 2.0, |_| {
        panic!("the window already has limits for this scale")
    });

    let mut changes = Vec::new();
    applied.sync_size_limits(&window, Windowed, 1.0, |change| changes.push(change));
    assert_eq!(
        changes,
        [
            MaxInnerSize(Some(PhysicalSize::new(640, 480))),
            MinInnerSize(Some(PhysicalSize::new(480, 270))),
        ],
    );
}

#[test]
fn native_cursor_maps_standard_shapes_to_winit_equivalents() {
    for (icon, expected) in [
        (CursorIcon::Move, WinitCursorIcon::Move),
        (CursorIcon::NotAllowed, WinitCursorIcon::NotAllowed),
        (CursorIcon::Crosshair, WinitCursorIcon::Crosshair),
        (CursorIcon::NeswResize, WinitCursorIcon::NeswResize),
        (CursorIcon::NwseResize, WinitCursorIcon::NwseResize),
        (CursorIcon::ColResize, WinitCursorIcon::ColResize),
        (CursorIcon::RowResize, WinitCursorIcon::RowResize),
        (CursorIcon::Wait, WinitCursorIcon::Wait),
    ] {
        assert_eq!(
            native_cursor(icon),
            expected,
            "unexpected Winit cursor for {icon:?}"
        );
    }
}

#[test]
fn cursor_hints_layer_over_game_shape_and_keep_game_visibility() {
    let mut world = World::new();
    let cursor = CursorOptions {
        icon: CursorIcon::Grab,
        visible: false,
        grab_mode: CursorGrabMode::Locked,
    };
    let entity = world.spawn((Window::default(), cursor)).id();
    assert_eq!(cursor_options(&world, entity), cursor);

    let fallback = WindowCursorHint::Fallback(CursorIcon::NeswResize);
    world.entity_mut(entity).insert(fallback);
    assert_eq!(cursor_options(&world, entity), cursor);

    let override_icon = CursorIcon::ZoomOut;
    world
        .entity_mut(entity)
        .insert(WindowCursorHint::Override(override_icon));
    assert_eq!(
        cursor_options(&world, entity),
        CursorOptions {
            icon: override_icon,
            ..cursor
        }
    );
    let next = CursorOptions {
        icon: CursorIcon::Grabbing,
        visible: true,
        grab_mode: CursorGrabMode::None,
    };
    world.entity_mut(entity).insert(next);
    assert_eq!(
        cursor_options(&world, entity),
        CursorOptions {
            icon: override_icon,
            ..next
        }
    );
    assert_eq!(world.get::<CursorOptions>(entity), Some(&next));

    world.entity_mut(entity).insert(WindowCursorHint::Hide);
    assert_eq!(
        cursor_options(&world, entity),
        CursorOptions {
            visible: false,
            ..next
        }
    );
    assert_eq!(world.get::<CursorOptions>(entity), Some(&next));
    world.entity_mut(entity).insert(WindowCursorHint::Inherit);
    assert_eq!(cursor_options(&world, entity), next);

    let default = world.spawn((Window::default(), fallback)).id();
    assert_eq!(cursor_options(&world, default).icon, CursorIcon::NeswResize);
    assert_eq!(
        world.get::<CursorOptions>(default),
        Some(&CursorOptions::default())
    );

    let locked = CursorOptions::locked_hidden();
    let configured = world
        .spawn((Window::default().with_cursor(locked), fallback))
        .id();
    assert_eq!(
        cursor_options(&world, configured),
        CursorOptions {
            icon: CursorIcon::NeswResize,
            ..locked
        },
    );
    world
        .entity_mut(configured)
        .insert(CursorOptions::default());
    assert_eq!(
        cursor_options(&world, configured),
        CursorOptions {
            icon: CursorIcon::NeswResize,
            ..CursorOptions::default()
        },
    );
}

#[test]
fn candidate_area_requires_finite_geometry_and_representable_physical_bounds() {
    assert!(valid_ime_area(
        WindowImeRect::new([-0.5, 40.0], [0.0, 18.0]),
        1.25,
    ));
    for area in [
        WindowImeRect::new([f32::NAN, 0.0], [1.0, 2.0]),
        WindowImeRect::new([0.0, 0.0], [1.0, f32::INFINITY]),
        WindowImeRect::new([0.0, 0.0], [-0.01, 2.0]),
        WindowImeRect::new([1.0e9, 0.0], [1.0e9, 2.0]),
    ] {
        assert!(!valid_ime_area(area, 1.25), "unexpected area: {area:?}");
    }
}
