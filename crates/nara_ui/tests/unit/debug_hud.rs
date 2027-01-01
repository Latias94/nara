use fret_core::{ActionId, ChangeSource, PointerId, SeatId, layout::ViewportMetrics};
use nara_asset::{AssetPlugin, AssetStates, Assets, Handle, add_asset};
use nara_ecs::bevy_ecs::message::Messages;
use nara_input::{InputEdge, InputPlugin, InputSeatId};
use nara_render_core::RenderTarget;
use nara_window::{CursorIcon, Window, WindowCursorHint};

use crate::{UiFrameWork, UiPlugin, UiPresentation};

use super::*;

fn populate_health(diagnostics: &mut RenderDiagnostics) {
    let health = diagnostics.health_mut();
    health.cpu_pressure.set_nominal();
    health.gpu_pressure.set_elevated();
    health.set_drs_scale(0.875);
    health.drs_timing_source.set_estimate();
    health.set_pacing(1, 2);
    health.gpu_breaker.set_degraded();
    health.set_device_counts(5, 4, 2);
    health.set_io(3, 1, 0);
    health.set_audio(Some(2), Some(1), None);
    health.set_storage(None, Some(1));
    diagnostics.add_health_provider(|_, health| {
        health.cpu_pressure.set_nominal();
        health.set_io(3, 1, 0);
        health.set_audio(Some(2), Some(1), None);
        health.set_storage(None, Some(1));
    });
}

#[test]
fn health_distinguishes_missing_providers_and_measured_zero() {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, InputPlugin, UiPlugin, UiDebugHudPlugin))
        .unwrap();
    send(&mut app, [metrics_key(ButtonTransitionPhase::Pressed)]);
    let id = app.world().non_send::<DebugHud>().metrics.mounted.unwrap();
    let read = |app: &App| read_value(app.world().non_send::<Ui>(), id, "health");
    assert!(read(&app).as_str().unwrap().contains("0 queued"));
    // Other AssetPlugin systems require the server, so refresh just the HUD while detached.
    let world = app.world_mut().unwrap();
    let server = world.remove_resource::<nara_asset::AssetServer>().unwrap();
    RenderDiagnostics::refresh_health(world);
    assert_eq!(
        health_text(world.resource::<RenderDiagnostics>()),
        "Unavailable"
    );
    world.insert_resource(server);
    let mut diagnostics = app.world_mut().unwrap().resource_mut::<RenderDiagnostics>();
    diagnostics.health_mut().set_audio(None, None, None);
    assert_eq!(health_text(&diagnostics), "Unavailable");
    populate_health(&mut diagnostics);
    app.update_with_delta(UPDATE_INTERVAL).unwrap();
    let value = read(&app);
    let label = value.as_str().unwrap();
    for field in [
        "CPU Nominal",
        "GPU Elevated",
        "Frames 1/2",
        "DRS 87.5% (estimate)",
        "Breaker Degraded",
        "Recent losses 2",
        "3 queued",
        "0 rejected",
        "Audio underruns 2",
        "Storage quota failures 1",
    ] {
        assert!(label.contains(field), "{label}");
    }
    assert!(!label.contains("reopen"));
}

#[test]
fn shortcuts_toggle_separate_overlays_and_inspect_presented_game_geometry() {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, InputPlugin, UiPlugin, UiDebugHudPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    let mut game =
        UiDocument::from_fretb(include_bytes!("../fixtures/simple.fretb"), "Marker").unwrap();
    game.prepare(ViewportMetrics::new([640.0, 400.0]), 1.0, 0.0)
        .unwrap();
    let node = game.tree().children(game.root())[0];
    let bounds = game.tree().visual_bounds(node).unwrap();
    let point = Vec2::new(bounds.x + 10.0, bounds.y + 10.0);
    let mut ui = world.non_send_mut::<Ui>();
    let game = ui.mount(
        game,
        UiSurfaceMode::ScreenOverlay {
            target: RenderTarget::PrimaryWindow,
        },
    );
    let mut surfaces = ui.surfaces.borrow_mut();
    let surface = surfaces.get_mut(&game).unwrap();
    surface.screen_receipt = Some(crate::surface::ScreenReceipt::fixture(
        1,
        surface.binding_generation,
        surface.document.settled_layout_revision(),
    ));
    surface.presented = Some(UiPresentation {
        window: WindowId::PRIMARY,
        frame_index: 1,
        work: UiFrameWork::default(),
    });

    drop(surfaces);
    // Even a decorative marker painted over the game must not become the inspector target.
    let mut marker =
        UiDocument::from_fretb(include_bytes!("../fixtures/simple.fretb"), "Marker").unwrap();
    marker
        .prepare(ViewportMetrics::new([640.0, 400.0]), 1.0, 0.0)
        .unwrap();
    let stock = ui.mount_world_hud(
        marker,
        UiSurfaceMode::ScreenOverlay {
            target: RenderTarget::PrimaryWindow,
        },
    );
    ui.set_overlay_z_order(stock, 10);
    ui.surfaces.borrow_mut().get_mut(&stock).unwrap().presented = Some(UiPresentation {
        window: WindowId::PRIMARY,
        frame_index: 1,
        work: UiFrameWork::default(),
    });
    let press = |key| InputEdgeKind::Key {
        key,
        phase: ButtonTransitionPhase::Pressed,
    };
    let release = |key| InputEdgeKind::Key {
        key,
        phase: ButtonTransitionPhase::Released,
    };
    send(
        &mut app,
        [
            press(KeyCode::F3),
            press(KeyCode::F3),
            press(KeyCode::F12),
            InputEdgeKind::PointerMoved {
                pointer: nara_input::InputPointerId::PRIMARY,
                position: point,
            },
        ],
    );

    let world = app.world();
    assert!(world.resource::<RenderDiagnostics>().is_enabled());
    let hud = world.non_send::<DebugHud>();
    assert_eq!(hud.observed, Some(game));
    let metrics = hud.metrics.mounted.unwrap();
    let inspector = hud.inspector.mounted.unwrap();
    let inspect_hit = read_value(world.non_send::<Ui>(), inspector, "node");
    assert!(inspect_hit.as_str().unwrap().starts_with("marker"));
    assert_eq!(
        read_value(world.non_send::<Ui>(), inspector, "has_hit"),
        UiValue::Bool(true)
    );
    assert_eq!(
        read_value(world.non_send::<Ui>(), metrics, "colliders"),
        UiValue::Bool(false)
    );

    assert!(
        world
            .non_send::<Ui>()
            .document(game)
            .is_some_and(|doc| { doc.tree().is_routing_trace_enabled(doc.root()) })
    );
    let action = {
        let mut ui = app.world_mut().unwrap().non_send_mut::<Ui>();
        let mut document = ui.document_mut(game).unwrap();
        document.dispatch(InputEvent::PointerMove {
            id: PointerId::Mouse,
            point: point.to_array(),
            delta: [1.0, 0.0],
        });
        document
            .prepare(ViewportMetrics::new([640.0, 400.0]), 1.0, 0.0)
            .unwrap();
        let mut tree = UiTree::new();
        let source = tree.spawn(NodeKind::Box, Default::default());
        tree.emit_trigger(
            source,
            ActionId(0),
            None,
            ChangeSource::Mouse,
            SeatId::PRIMARY,
        );
        tree.drain_actions().next().unwrap()
    };
    app.world_mut()
        .unwrap()
        .resource_mut::<Messages<UiActionEvent>>()
        .write(UiActionEvent {
            ui: metrics,
            name: Some("debug.colliders".into()),
            action,
        });
    app.update_with_delta(Duration::from_millis(130)).unwrap();
    assert!(app.world().resource::<DebugDrawLayers>().colliders);
    let ui = app.world().non_send::<Ui>();
    assert!(
        read_value(ui, inspector, "routing")
            .as_str()
            .unwrap()
            .starts_with("Input ")
    );
    assert!(
        read_value(ui, inspector, "fret_work")
            .as_str()
            .unwrap()
            .starts_with("Fret /")
    );
    assert!(
        read_value(ui, inspector, "host_work")
            .as_str()
            .unwrap()
            .contains("ECS")
    );
    assert_eq!(
        read_value(app.world().non_send::<Ui>(), metrics, "colliders"),
        UiValue::Bool(true)
    );

    send(&mut app, [release(KeyCode::F3), press(KeyCode::F3)]);
    assert!(!app.world().resource::<RenderDiagnostics>().is_enabled());
    assert!(app.world().non_send::<Ui>().document(metrics).is_none());
    assert!(app.world().non_send::<Ui>().document(inspector).is_some());
    send(&mut app, [release(KeyCode::F12), press(KeyCode::F12)]);
    let ui = app.world().non_send::<Ui>();
    assert!(ui.document(inspector).is_none());
    let document = ui.document(game).unwrap();
    assert!(!document.tree().is_routing_trace_enabled(document.root()));
    assert!(document.tree().observer().is_none());
}

#[test]
fn hud_shortcuts_use_exact_modifiers_and_support_disable_and_rebind() {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, InputPlugin, UiPlugin, UiDebugHudPlugin))
        .unwrap();
    let press = |key| InputEdgeKind::Key {
        key,
        phase: ButtonTransitionPhase::Pressed,
    };
    let release = |key| InputEdgeKind::Key {
        key,
        phase: ButtonTransitionPhase::Released,
    };
    let panels = |app: &App| {
        let hud = app.world().non_send::<DebugHud>();
        (
            hud.metrics.mounted.is_some(),
            hud.inspector.mounted.is_some(),
        )
    };
    for modifier in [
        KeyCode::ShiftLeft,
        KeyCode::ControlRight,
        KeyCode::AltLeft,
        KeyCode::MetaRight,
    ] {
        send(
            &mut app,
            [
                press(modifier),
                press(KeyCode::F3),
                press(KeyCode::F12),
                release(modifier),
                release(KeyCode::F3),
                release(KeyCode::F12),
            ],
        );
        assert_eq!(panels(&app), (false, false), "modifier {modifier:?}");
    }
    send(&mut app, [press(KeyCode::F3), release(KeyCode::F3)]);
    assert_eq!(panels(&app), (true, false));
    send(&mut app, [press(KeyCode::F3), release(KeyCode::F3)]);

    *app.world_mut().unwrap().resource_mut::<DebugHudConfig>() = DebugHudConfig {
        metrics: Some(DebugHudShortcut {
            key: KeyCode::F8,
            modifiers: DebugHudModifiers {
                ctrl: true,
                ..Default::default()
            },
        }),
        inspector: None,
    };
    send(
        &mut app,
        [
            press(KeyCode::F3),
            press(KeyCode::F12),
            press(KeyCode::F8),
            release(KeyCode::F8),
        ],
    );
    assert_eq!(panels(&app), (false, false));
    send(
        &mut app,
        [
            press(KeyCode::ControlRight),
            press(KeyCode::F8),
            release(KeyCode::ControlRight),
        ],
    );
    assert_eq!(panels(&app), (true, false));
}

#[test]
fn detaching_inspection_releases_the_trace_and_preserves_host_observers() {
    struct HostObserver;

    impl UiObserver for HostObserver {
        fn on_frame(&self, _: CoreFrameStats) {}
    }

    let mut tree = UiTree::new();
    let root = tree.spawn(NodeKind::Box, Default::default());
    let previous: Arc<dyn UiObserver> = Arc::new(HostObserver);
    tree.set_observer(Some(previous.clone()));

    let inspection = InspectionObservation::attach(&mut tree, root);
    assert!(tree.is_routing_trace_enabled(root));
    inspection.detach(&mut tree);
    assert!(!tree.is_routing_trace_enabled(root));
    assert!(Arc::ptr_eq(tree.observer().unwrap(), &previous));

    let inspection = InspectionObservation::attach(&mut tree, root);
    let replacement: Arc<dyn UiObserver> = Arc::new(HostObserver);
    tree.set_observer(Some(replacement.clone()));
    inspection.detach(&mut tree);
    assert!(!tree.is_routing_trace_enabled(root));
    assert!(Arc::ptr_eq(tree.observer().unwrap(), &replacement));
}

#[test]
fn reload_toast_skips_history_and_survives_draining_identical_reloads() {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, InputPlugin, UiPlugin, UiDebugHudPlugin))
        .unwrap();
    let asset = add_asset(app.world_mut().unwrap(), 0u32).unwrap();
    let fail = |app: &mut App, asset: Handle<u32>| {
        app.world_mut()
            .unwrap()
            .resource_scope(|world, mut assets: nara_ecs::Mut<Assets<u32>>| {
                world.resource_scope(|world, mut states: nara_ecs::Mut<AssetStates>| {
                    assets
                        .record_reload_failure(
                            asset,
                            &mut states,
                            &mut world.resource_mut::<AssetEvents>(),
                            "same failure",
                        )
                        .unwrap();
                });
            });
    };
    fail(&mut app, asset);
    send(&mut app, [metrics_key(ButtonTransitionPhase::Pressed)]);
    let id = app.world().non_send::<DebugHud>().metrics.mounted.unwrap();
    let toast = |app: &App| read_value(app.world().non_send::<Ui>(), id, "reload");
    assert_eq!(toast(&app).as_str(), Some(""));

    fail(&mut app, asset);
    app.world_mut()
        .unwrap()
        .resource_mut::<AssetEvents>()
        .drain();
    app.update_with_delta(Duration::from_millis(130)).unwrap();
    assert_eq!(toast(&app).as_str(), Some("Reload failed"));
    let first = app.world().non_send::<DebugHud>().reload_until;
    app.update_with_delta(Duration::from_millis(130)).unwrap();
    assert_eq!(toast(&app).as_str(), Some("Reload failed"));
    assert_eq!(app.world().non_send::<DebugHud>().reload_until, first);

    fail(&mut app, asset);
    app.update_with_delta(Duration::from_millis(130)).unwrap();
    assert!(app.world().non_send::<DebugHud>().reload_until > first);
}

#[test]
fn closing_and_rebinding_metrics_clear_the_previous_window_cursor() {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, InputPlugin, UiPlugin, UiDebugHudPlugin))
        .unwrap();
    let window = app.world_mut().unwrap().spawn(Window::default()).id();
    send(&mut app, [metrics_key(ButtonTransitionPhase::Pressed)]);
    let (id, point) = present_metrics(&mut app);
    let pointer = nara_input::InputPointerId::PRIMARY;
    let moved = |position| InputEdgeKind::PointerMoved { pointer, position };
    send(&mut app, [moved(point)]);
    let cursor = |app: &App| *app.world().get::<WindowCursorHint>(window).unwrap();
    assert_eq!(
        cursor(&app),
        WindowCursorHint::Fallback(CursorIcon::Pointer)
    );

    app.world_mut().unwrap().non_send_mut::<Ui>().set_surface(
        id,
        UiSurfaceMode::ScreenOverlay {
            target: RenderTarget::Window(WindowId::new(7)),
        },
    );
    send(&mut app, []);
    assert_eq!(cursor(&app), WindowCursorHint::Inherit);

    app.world_mut().unwrap().non_send_mut::<Ui>().set_surface(
        id,
        UiSurfaceMode::ScreenOverlay {
            target: RenderTarget::PrimaryWindow,
        },
    );
    let (_, point) = present_metrics(&mut app);
    send(
        &mut app,
        [
            moved(point),
            InputEdgeKind::PointerButton {
                pointer,
                button: nara_input::MouseButton::Left,
                phase: ButtonTransitionPhase::Pressed,
                position: Some(point),
            },
        ],
    );
    assert_eq!(
        cursor(&app),
        WindowCursorHint::Fallback(CursorIcon::Pointer)
    );
    assert!(
        app.world()
            .non_send::<Ui>()
            .document(id)
            .unwrap()
            .mouse_capture_button()
            .is_some()
    );
    send(
        &mut app,
        [
            metrics_key(ButtonTransitionPhase::Released),
            metrics_key(ButtonTransitionPhase::Pressed),
        ],
    );
    assert_eq!(cursor(&app), WindowCursorHint::Inherit);
    let hud = app.world().non_send::<DebugHud>();
    assert!(
        hud.metrics
            .closed
            .as_ref()
            .unwrap()
            .mouse_capture_button()
            .is_none()
    );
}

fn metrics_key(phase: ButtonTransitionPhase) -> InputEdgeKind {
    InputEdgeKind::Key {
        key: KeyCode::F3,
        phase,
    }
}

#[test]
fn metrics_actions_stay_inside_every_viewport() {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, InputPlugin, UiPlugin, UiDebugHudPlugin))
        .unwrap();
    send(&mut app, [metrics_key(ButtonTransitionPhase::Pressed)]);
    let id = app.world().non_send::<DebugHud>().metrics.mounted.unwrap();
    let mut ui = app.world_mut().unwrap().non_send_mut::<Ui>();
    let mut document = ui.document_mut(id).unwrap();
    let mixed = "GPU Elevated   Frames 1/2\nDRS 87.5%\nBreaker Open\nI/O 3 queued\nAudio underruns 2\nStorage quota failures 1";
    let extreme = "Audio underruns 18446744073709551615\n".repeat(8);
    for label in ["Unavailable", mixed, &extreme] {
        set(document.data_mut(), "health", text(label));
        for [width, height] in [[640., 400.], [640., 420.], [640., 540.], [360., 720.]] {
            document
                .prepare(ViewportMetrics::new([width, height]), 1., 0.)
                .unwrap();
            let tree = document.tree();
            let mut stack = vec![document.root()];
            let mut buttons = Vec::new();
            let mut body_bottom = None;
            while let Some(node) = stack.pop() {
                stack.extend_from_slice(tree.children(node));
                let Some(key) = tree.key(node) else { continue };
                if key.starts_with("debug-") || matches!(key, "metrics-body" | "frame-metrics") {
                    let b = tree.visual_bounds(node).unwrap();
                    assert!(
                        b.width > 0.
                            && b.height > 0.
                            && b.x >= 0.
                            && b.y >= 0.
                            && b.x + b.width <= width
                            && b.y + b.height <= height,
                        "{key} {b:?} in {width}x{height}"
                    );
                    if key.starts_with("debug-") {
                        buttons.push(b);
                    }
                    if key == "metrics-body" {
                        body_bottom = Some(b.y + b.height);
                    }
                }
            }
            assert_eq!(buttons.len(), 4);
            assert!(buttons.iter().all(|b| b.y >= body_bottom.unwrap()));
        }
    }
}

fn present_metrics(app: &mut App) -> (UiId, Vec2) {
    let world = app.world_mut().unwrap();
    let id = world.non_send::<DebugHud>().metrics.mounted.unwrap();
    let ui = world.non_send::<Ui>();
    let mut surfaces = ui.surfaces.borrow_mut();
    let surface = surfaces.get_mut(&id).unwrap();
    let document = &mut surface.document;
    document
        .prepare(ViewportMetrics::new([640.0, 480.0]), 1.0, 0.0)
        .unwrap();
    let tree = document.tree();
    let mut nodes = vec![document.root()];
    let bounds = loop {
        let node = nodes.pop().unwrap();
        if tree.key(node) == Some("debug-colliders") {
            break tree.visual_bounds(node).unwrap();
        }
        nodes.extend_from_slice(tree.children(node));
    };
    surface.screen_receipt = Some(crate::surface::ScreenReceipt::fixture(
        1,
        surface.binding_generation,
        surface.document.settled_layout_revision(),
    ));
    surface.presented = Some(UiPresentation {
        window: WindowId::PRIMARY,
        frame_index: 1,
        work: UiFrameWork::default(),
    });
    (
        id,
        Vec2::new(
            bounds.x + bounds.width * 0.5,
            bounds.y + bounds.height * 0.5,
        ),
    )
}

fn send<const N: usize>(app: &mut App, kinds: [InputEdgeKind; N]) {
    let mut edges = app
        .world_mut()
        .unwrap()
        .resource_mut::<Messages<InputEdge>>();
    edges.write(InputEdge::new(
        InputWindowId::PRIMARY,
        InputSeatId::PRIMARY,
        InputEdgeKind::Window(InputWindowEvent::Focused(true)),
    ));
    edges.write_batch(
        kinds.map(|kind| InputEdge::new(InputWindowId::PRIMARY, InputSeatId::PRIMARY, kind)),
    );
    app.update_with_delta(Duration::from_millis(16)).unwrap();
}

fn read_value(ui: &Ui, id: UiId, key: &str) -> UiValue {
    let document = ui.document(id).unwrap();
    let data = document.data();
    data.get(data.find_path(key).unwrap()).unwrap().clone()
}

#[cfg(any(unix, windows))]
#[test]
#[ignore = "requires a native WGPU adapter"]
fn render_health_panel() {
    use nara_render_core::RenderPlugin;
    use nara_window::{WindowPlugin, WindowResolution};
    let window = Window::new("Health", WindowResolution::new(640, 400));
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        InputPlugin,
        RenderPlugin::default(),
        WindowPlugin {
            primary_window: Some(window.clone()),
        },
        UiPlugin,
        UiDebugHudPlugin,
    ))
    .unwrap();
    populate_health(&mut app.world_mut().unwrap().resource_mut::<RenderDiagnostics>());
    use nara_render_core::gpu::{GpuContext, GpuDeviceRequirements};
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = if cfg!(target_os = "macos") {
        wgpu::Backends::METAL
    } else {
        wgpu::Backends::VULKAN
    };
    let gpu = GpuContext::request_with_requirements(
        wgpu::Instance::new(descriptor),
        None,
        app.world().resource::<GpuDeviceRequirements>().clone(),
    )
    .unwrap();
    use nara_render_core::{
        Extent2d, ExtractedViews, RenderFrameBuilder, RenderFrameSourceGeneration, RenderImage2d,
        RenderImagePacket,
        gpu::{FrameReadback, Renderer},
    };

    let extent = Extent2d::new(
        window.resolution.physical_width,
        window.resolution.physical_height,
    )
    .unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    send(&mut app, [metrics_key(ButtonTransitionPhase::Pressed)]);
    let mut renderer = Renderer::new(gpu);
    renderer.adopt_passes(app.world_mut().unwrap()).unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut builder =
        RenderFrameBuilder::new(generation, 1, app.world().resource::<ExtractedViews>());
    builder.primary_window(Some(window.id));
    builder.add_window(&window, true);
    let frame = builder
        .build()
        .unwrap()
        .with_window_backing(window.id, image)
        .unwrap();
    let output = renderer.render_frame(app.world(), &frame, &[]).unwrap();
    let pixels = FrameReadback::default()
        .read_image_rgba8(
            renderer.context(),
            &output.images[0].1,
            Duration::from_secs(10),
        )
        .unwrap();
    renderer.poll_gpu().unwrap();

    assert!(pixels.as_chunks::<4>().0.iter().any(|pixel| pixel[1] > 180));
    if let Some(path) = std::env::var_os("NARA_UI_HEALTH_PNG") {
        nara_render_host::write_rgba8_png(path, extent.width, extent.height, &pixels).unwrap();
    }
}

#[test]
fn poisoned_store_allows_both_debug_panels_to_reopen() {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, InputPlugin, UiPlugin, UiDebugHudPlugin))
        .unwrap();
    let toggle = |app: &mut App| {
        for key in [KeyCode::F3, KeyCode::F12] {
            send(
                app,
                [
                    ButtonTransitionPhase::Pressed,
                    ButtonTransitionPhase::Released,
                ]
                .map(|phase| InputEdgeKind::Key { key, phase }),
            );
        }
    };
    let ids = |app: &App| {
        let hud = app.world().non_send::<DebugHud>();
        [hud.metrics.mounted.unwrap(), hud.inspector.mounted.unwrap()]
    };
    toggle(&mut app);
    let old = ids(&app);
    app.world().non_send::<Ui>().surfaces.poison();
    toggle(&mut app);
    let fresh = ids(&app);
    let ui = app.world().non_send::<Ui>();
    for (old, fresh) in old.into_iter().zip(fresh) {
        assert!(ui.document(old).is_none());
        assert!(ui.document(fresh).is_some());
    }
    toggle(&mut app);
    assert!(app.world().non_send::<Ui>().surface_ids().is_empty());
}

#[test]
fn poisoned_store_resets_screen_cursor_without_pointer_input() {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, InputPlugin, UiPlugin, UiDebugHudPlugin))
        .unwrap();
    let window = app.world_mut().unwrap().spawn(Window::default()).id();
    send(&mut app, [metrics_key(ButtonTransitionPhase::Pressed)]);
    let (id, position) = present_metrics(&mut app);
    send(
        &mut app,
        [InputEdgeKind::PointerMoved {
            pointer: nara_input::InputPointerId::PRIMARY,
            position,
        }],
    );
    let cursor = |app: &App| *app.world().get::<WindowCursorHint>(window).unwrap();
    assert_eq!(
        cursor(&app),
        WindowCursorHint::Fallback(CursorIcon::Pointer)
    );
    let ui = app.world().non_send::<Ui>();
    ui.surfaces.poison();
    assert!(ui.document(id).is_none());
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    assert_eq!(cursor(&app), WindowCursorHint::Inherit);
    assert!(
        app.world()
            .non_send::<Ui>()
            .detached_routes
            .borrow()
            .is_empty()
    );
}

#[test]
fn alt_graph_never_fires_a_shortcut_and_suspend_clears_every_window() {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, InputPlugin, UiPlugin, UiDebugHudPlugin))
        .unwrap();
    let seat = InputSeatId::PRIMARY;
    let primary = InputWindowId::PRIMARY;
    let second = InputWindowId::new(42);
    let mut edges = app
        .world_mut()
        .unwrap()
        .resource_mut::<Messages<InputEdge>>();
    edges.write(
        InputEdge::new(primary, seat, metrics_key(ButtonTransitionPhase::Pressed))
            .with_keyboard_context(KeyboardContext::AltGraph),
    );
    for window in [primary, second] {
        edges.write(InputEdge::new(
            window,
            seat,
            InputEdgeKind::Key {
                key: KeyCode::ControlLeft,
                phase: ButtonTransitionPhase::Pressed,
            },
        ));
    }
    app.update_with_delta(Duration::ZERO).unwrap();
    let hud = app.world().non_send::<DebugHud>();
    assert!(hud.metrics.mounted.is_none());
    assert_eq!(hud.modifiers.len(), 2);
    send(
        &mut app,
        [InputEdgeKind::Window(
            InputWindowEvent::ApplicationSuspended,
        )],
    );
    assert!(app.world().non_send::<DebugHud>().modifiers.is_empty());
}
