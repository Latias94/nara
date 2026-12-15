use nara_app::{App, CoreStage};
use nara_ecs::{Changed, Query, ResMut, Resource, World};
use nara_window::{backend, *};
use std::time::Duration;
#[derive(Debug, Default, Resource)]
struct ChangedWindowIds(Vec<WindowId>);

fn clear_changed_window_ids(world: &mut World) {
    world.resource_mut::<ChangedWindowIds>().0.clear();
}

fn record_changed_windows(
    changed: Query<&Window, Changed<Window>>,
    mut ids: ResMut<ChangedWindowIds>,
) {
    ids.0.extend(changed.iter().map(|window| window.id));
}

fn cancel_primary_close(mut close_requests: ResMut<WindowCloseRequests>) {
    close_requests.cancel(WindowId::PRIMARY);
}

#[test]
fn window_plugin_spawns_primary_window_data() {
    let mut app = App::new();
    app.add_plugin(WindowPlugin::default()).unwrap();

    assert_eq!(
        app.world().resource::<PrimaryWindowId>().0,
        WindowId::PRIMARY
    );
    assert!(
        !app.world()
            .resource::<backend::BackendWindowHandles>()
            .is_registered(WindowId::PRIMARY)
    );

    let world = app.world_mut().expect("app should allow world mutation");
    let mut query = world.query::<(&Window, &PrimaryWindow)>();
    let windows = query.iter(world).collect::<Vec<_>>();

    assert_eq!(windows.len(), 1);
    assert_eq!(windows[0].0.id, WindowId::PRIMARY);
}

#[test]
fn window_plugin_definition_binds_canonical_window_configuration() {
    let window = Window::new("configured", WindowResolution::new(960, 540));
    let mut app = App::new();
    app.add_plugins(plugin(Some(window.clone()))).unwrap();
    app.add_plugins(plugin(Some(window.clone()))).unwrap();

    let changed = plugin(Some(Window::new(
        "changed",
        WindowResolution::new(960, 540),
    )));
    assert!(matches!(
        app.add_plugins(changed),
        Err(nara_app::AddPluginsError::Plan(
            nara_app::PluginPlanError::Duplicate {
                plugin: WINDOW_PLUGIN_ID,
            }
        ))
    ));
    let mut query = app
        .world()
        .iter_entities()
        .filter_map(|entity| entity.get::<Window>());

    assert_eq!(query.next(), Some(&window));
    assert_eq!(query.next(), None);
}

#[test]
fn window_plugin_definition_distinguishes_desktop_properties_and_cursor() {
    let window = Window::default();
    let mut app = App::new();
    app.add_plugins(plugin(Some(window.clone()))).unwrap();

    for changed in [
        window.clone().with_resizable(false),
        window.clone().with_decorations(false),
        window.clone().with_transparent(true),
        window
            .clone()
            .with_window_level(WindowLevel::AlwaysOnBottom),
        window.clone().with_min_inner_size((640, 480)),
        window.clone().with_max_inner_size((1600, 900)),
        window.clone().with_cursor(CursorOptions {
            icon: CursorIcon::Text,
            ..CursorOptions::default()
        }),
        window
            .clone()
            .with_cursor(CursorOptions::default().with_visible(false)),
        window
            .clone()
            .with_cursor(CursorOptions::default().with_grab_mode(CursorGrabMode::Locked)),
        Window {
            resolution: window
                .resolution
                .with_safe_area_insets(WindowSafeAreaInsets::new(1.0, 2.0, 3.0, 4.0).unwrap()),
            ..window.clone()
        },
    ] {
        assert!(matches!(
            app.add_plugins(plugin(Some(changed))),
            Err(nara_app::AddPluginsError::Plan(
                nara_app::PluginPlanError::Duplicate {
                    plugin: WINDOW_PLUGIN_ID
                }
            ))
        ));
    }
}

#[test]
fn resize_event_updates_matching_window_and_records_event() {
    let mut world = World::new();
    world.insert_resource(WindowEvents::default());
    world.spawn((Window::default(), PrimaryWindow));

    let resolution = WindowResolution::new(640, 480);
    push_window_event(
        &mut world,
        WindowEvent::Resized {
            window_id: WindowId::PRIMARY,
            resolution,
        },
    );

    let mut query = world.query::<&Window>();
    let window = query.single(&world).unwrap();

    assert_eq!(window.resolution, resolution);
    assert_eq!(world.resource::<WindowEvents>().as_slice().len(), 1);
}

#[test]
fn focus_event_updates_window_and_close_event_records_frame_request() {
    let mut world = World::new();
    world.spawn((Window::default(), PrimaryWindow));

    push_window_event(
        &mut world,
        WindowEvent::Focused {
            window_id: WindowId::PRIMARY,
            focused: false,
        },
    );
    push_window_event(
        &mut world,
        WindowEvent::CloseRequested {
            window_id: WindowId::PRIMARY,
        },
    );

    let mut query = world.query::<&Window>();
    let window = query.single(&world).unwrap();

    assert!(!window.focused);
    assert!(
        world
            .resource::<WindowCloseRequests>()
            .is_requested(WindowId::PRIMARY)
    );
}

#[test]
fn direct_events_mark_only_semantically_changed_windows() {
    let mut world = World::new();
    world.spawn(Window::default());
    let secondary_id = WindowId::new(2);
    world.spawn(Window::default().with_id(secondary_id));
    world.clear_trackers();

    apply_window_event(
        &mut world,
        &WindowEvent::RedrawRequested {
            window_id: WindowId::PRIMARY,
        },
    );
    let mut changed = world.query_filtered::<&Window, Changed<Window>>();
    assert!(changed.iter(&world).next().is_none());

    let resolution = WindowResolution::new(640, 480);
    apply_window_event(
        &mut world,
        &WindowEvent::Resized {
            window_id: WindowId::PRIMARY,
            resolution,
        },
    );
    let changed_ids = changed
        .iter(&world)
        .map(|window| window.id)
        .collect::<Vec<_>>();
    assert_eq!(changed_ids, [WindowId::PRIMARY]);

    world.clear_trackers();
    apply_window_event(
        &mut world,
        &WindowEvent::Resized {
            window_id: WindowId::PRIMARY,
            resolution,
        },
    );
    assert!(changed.iter(&world).next().is_none());
    assert!(world.iter_entities().any(|entity| {
        entity
            .get::<Window>()
            .is_some_and(|window| window.id == secondary_id)
    }));
}

#[test]
fn driver_events_change_only_the_matching_window_when_state_changes() {
    let mut app = App::new();
    app.add_plugin(WindowPlugin::default()).unwrap();
    let secondary_id = WindowId::new(2);
    app.world_mut()
        .unwrap()
        .spawn(Window::default().with_id(secondary_id));
    app.insert_resource(ChangedWindowIds::default()).unwrap();
    app.add_systems(CoreStage::Update, record_changed_windows)
        .unwrap();
    let mut runtime = nara_app::RuntimeInstance::start(app).unwrap();
    runtime.drive(Duration::ZERO).unwrap();
    runtime
        .with_driver_scope(|scope| {
            scope.apply_command(clear_changed_window_ids);
        })
        .map(|outcome| {
            assert!(outcome.post_operation_fault.is_none());
            outcome.output
        })
        .unwrap();

    runtime
        .with_driver_scope(|scope| {
            push_window_driver_event(
                scope,
                WindowEvent::RedrawRequested {
                    window_id: WindowId::PRIMARY,
                },
            )
        })
        .map(|outcome| {
            assert!(outcome.post_operation_fault.is_none());
            outcome.output
        })
        .unwrap()
        .unwrap();
    runtime.drive(Duration::ZERO).unwrap();

    assert!(runtime.world().resource::<ChangedWindowIds>().0.is_empty());

    runtime
        .with_driver_scope(|scope| {
            push_window_driver_event(
                scope,
                WindowEvent::Resized {
                    window_id: WindowId::PRIMARY,
                    resolution: WindowResolution::new(640, 480),
                },
            )
        })
        .map(|outcome| {
            assert!(outcome.post_operation_fault.is_none());
            outcome.output
        })
        .unwrap()
        .unwrap();
    runtime.drive(Duration::ZERO).unwrap();

    assert_eq!(
        runtime.world().resource::<ChangedWindowIds>().0,
        [WindowId::PRIMARY]
    );
    runtime
        .with_driver_scope(|scope| {
            scope.apply_command(clear_changed_window_ids);
            push_window_driver_event(
                scope,
                WindowEvent::Resized {
                    window_id: WindowId::PRIMARY,
                    resolution: WindowResolution::new(640, 480),
                },
            )
        })
        .map(|outcome| {
            assert!(outcome.post_operation_fault.is_none());
            outcome.output
        })
        .unwrap()
        .unwrap();
    runtime.drive(Duration::ZERO).unwrap();
    assert!(runtime.world().resource::<ChangedWindowIds>().0.is_empty());

    let secondary = runtime
        .world()
        .iter_entities()
        .filter_map(|entity| entity.get::<Window>())
        .find(|window| window.id == secondary_id);
    assert!(secondary.is_some());
}

#[test]
fn close_request_can_be_cancelled_before_last_stage_exit_request() {
    let mut app = App::new();
    app.add_plugin(WindowPlugin::default()).unwrap();
    app.add_systems(CoreStage::Update, cancel_primary_close)
        .expect("app should accept systems");
    push_window_event(
        app.world_mut().expect("app should allow world mutation"),
        WindowEvent::CloseRequested {
            window_id: WindowId::PRIMARY,
        },
    );

    let mut runtime = nara_app::RuntimeInstance::start(app).unwrap();
    let outcome = runtime.drive(std::time::Duration::ZERO).unwrap();

    assert_eq!(outcome.frame().unwrap().exit, None);
    assert!(
        !runtime
            .world()
            .resource::<WindowCloseRequests>()
            .is_requested(WindowId::PRIMARY)
    );
    assert!(
        runtime
            .world()
            .resource::<WindowEvents>()
            .as_slice()
            .is_empty()
    );
    runtime.finish().unwrap();
}

#[test]
fn uncancelled_close_request_becomes_app_exit_request() {
    let mut app = App::new();
    app.add_plugin(WindowPlugin::default()).unwrap();
    push_window_event(
        app.world_mut().expect("app should allow world mutation"),
        WindowEvent::CloseRequested {
            window_id: WindowId::PRIMARY,
        },
    );

    let mut runtime = nara_app::RuntimeInstance::start(app).unwrap();
    let outcome = runtime.drive(std::time::Duration::ZERO).unwrap();

    assert_eq!(
        outcome.frame().unwrap().exit,
        Some(nara_app::AppExit::Requested)
    );
    assert!(
        runtime
            .world()
            .resource::<WindowEvents>()
            .as_slice()
            .is_empty()
    );
    runtime.finish().unwrap();
}

#[test]
fn backend_handle_registry_starts_empty() {
    let handles = backend::BackendWindowHandles::default();

    assert!(!handles.is_registered(WindowId::PRIMARY));
}

#[test]
fn keyboard_bottom_changes_reach_layout_without_overwriting_the_safe_area() {
    use nara_app::RuntimeInstance;
    use nara_ecs::MessageReader;
    #[derive(Resource, Default)]
    struct Layout(Vec<f32>);
    let mut app = App::new();
    let safe = WindowSafeAreaInsets::new(0., 0., 0., 8.).unwrap();
    app.add_plugin(WindowPlugin {
        primary_window: Some(Window::new(
            "layout",
            WindowResolution::new(600, 900).with_safe_area_insets(safe),
        )),
    })
    .unwrap();
    app.init_resource::<Layout>().unwrap();
    app.add_systems(
        CoreStage::Update,
        move |mut messages: MessageReader<SoftKeyboardInsetEvent>,
              windows: Query<(&Window, &SoftKeyboardInset)>,
              mut layout: ResMut<Layout>| {
            for message in messages.read() {
                let (window, inset) = windows
                    .iter()
                    .find(|(w, _)| w.id == message.window_id)
                    .unwrap();
                assert_eq!(window.resolution.safe_area_insets, safe);
                assert_eq!(*inset, message.inset);
                layout.0.push(inset.occluded_bottom_logical);
            }
        },
    )
    .unwrap();
    let mut runtime = RuntimeInstance::start(app).unwrap();
    for bottom in [240., 240., 0.] {
        runtime
            .with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    let inset = SoftKeyboardInset::new(bottom > 0., bottom, None).unwrap();
                    set_soft_keyboard_inset(world, WindowId::PRIMARY, inset).unwrap();
                })
            })
            .unwrap();
        runtime.drive(Duration::ZERO).unwrap();
    }
    assert_eq!(runtime.world().resource::<Layout>().0, [240., 0.]);
}
