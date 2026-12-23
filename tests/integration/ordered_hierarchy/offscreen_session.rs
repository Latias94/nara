use std::{thread, time::Instant};

use nara::{
    DefaultPlugins,
    app::{CoreStage, FrameCleanup, FrameCleanupSet},
    core::Vec2,
    dev_runtime::{
        DevLaunchConfig, DevLaunchMode, DevLaunchPlugin, DevRuntimeHost, queue_virtual_input,
    },
    ecs::{IntoScheduleConfigs, MessageReader, ResMut, Resource, bevy_ecs::system::SystemState},
    input::{
        ButtonTransitionPhase::{Pressed, Released},
        GamepadButton, GamepadInputKind, InputEdgeKind, InputPointerId, InputSeatId,
        InputWindowEvent, KeyCode, MouseButton,
    },
    prelude::{Camera, Transform},
    render_core::{PresentedSpritePicks2d, WorldPointer},
    render_wgpu::{OffscreenWindowPresentation, SupervisedOffscreenRunner, write_rgba8_png},
    render2d::{Pickable2d, sprite::Sprite},
    ui::{UiActionEvent, UiId},
};

use super::*;

const HUD: &str = r#"@fret(1)

action pulse() = "hud.pulse"
component PulseButton() wraps headless::Button {
    event activate()
    stack(key: "pulse", w: 20px, h: 14px, bg: #ffff00, a11y_label: "Pulse") as export part trigger {
        on press => emit self::activate()
        text("Go", font_size: 10px, color: #000000, hit: .none)
    }
}
export component Hud() {
    PulseButton() { on activate => emit pulse() }
}"#;

#[derive(Default, Resource)]
struct Counts {
    activations: usize,
    updates: usize,
}

fn presented(runner: &mut SupervisedOffscreenRunner) -> OffscreenWindowPresentation {
    let latest = |runner: &SupervisedOffscreenRunner| {
        runner
            .runtime()
            .world()
            .get_resource::<OffscreenWindowPresentation>()
            .copied()
    };
    let previous = latest(runner);
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        assert!(runner.poll().unwrap().is_none());
        if let Some(stamp) = latest(runner).filter(|stamp| Some(*stamp) != previous) {
            return stamp;
        }
        assert!(
            Instant::now() < deadline,
            "offscreen output never completed"
        );
        thread::sleep(Duration::from_millis(1));
    }
}

fn input(runner: &mut SupervisedOffscreenRunner, kinds: impl IntoIterator<Item = InputEdgeKind>) {
    runner
        .runtime_mut()
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                for kind in kinds {
                    assert!(queue_virtual_input(world, InputSeatId::PRIMARY, kind));
                }
            })
        })
        .unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn offscreen_primary_window_presents_dpi_hud_and_routes_synthetic_input() {
    let context = gpu();
    let adapter = context.adapter().get_info();
    println!("{} ({:?})", adapter.name, adapter.backend);
    for dpi in [1, 2] {
        let mut config = nara::dev_runtime::DevLaunchSettings::new(DevLaunchMode::Offscreen);
        config.physical_width = SIZE;
        config.physical_height = SIZE;
        config.logical_width = SIZE / dpi;
        config.logical_height = SIZE / dpi;
        config.scale_factor = f64::from(dpi);
        config.safe_area_insets.left = 12.0;
        config.safe_area_insets.top = 14.0;
        config.initially_paused = true;
        let launch = DevLaunchConfig::try_from(config).unwrap();
        let mut window = launch.virtual_window("Fret offscreen HUD");
        window.focused = false;
        let mut app = App::new();
        app.add_plugins(DefaultPlugins::offscreen()).unwrap();
        app.add_plugin(nara::window::WindowPlugin {
            primary_window: Some(window),
        })
        .unwrap();
        app.add_plugin(DevLaunchPlugin::new(Ok(launch), None, |_| true))
            .unwrap();
        app.insert_resource(ClearColor(BLUE))
            .unwrap()
            .init_resource::<Counts>()
            .unwrap();
        let world = app.world_mut().unwrap();
        world.spawn((Camera::flat_2d(), Transform::IDENTITY));
        let sprite = world
            .spawn((
                Sprite {
                    size: Vec2::splat(8.0),
                    ..Default::default()
                },
                Pickable2d,
                Transform::IDENTITY,
            ))
            .id();
        let mut doc = document(HUD);
        doc.register_font(Blob::new(Arc::new(FALLBACK_FONT)));
        let hud = world
            .non_send_mut::<Ui>()
            .mount(doc, screen(RenderTarget::PrimaryWindow));
        app.add_systems(CoreStage::Update, |mut counts: ResMut<Counts>| {
            counts.updates += 1
        })
        .unwrap();
        app.add_systems(
            FrameCleanup,
            (move |mut events: MessageReader<UiActionEvent>, mut counts: ResMut<Counts>| {
                counts.activations += events
                    .read()
                    .filter(|event| event.ui == hud && event.name.as_deref() == Some("hud.pulse"))
                    .count();
            })
            .in_set(FrameCleanupSet::Prepare),
        )
        .unwrap();
        let host = DevRuntimeHost::new(DevLaunchMode::Offscreen, None);
        let mut runner = SupervisedOffscreenRunner::start(context.clone(), app, host).unwrap();
        assert!(runner.readback_latest().unwrap().is_none());
        assert!(
            runner
                .runtime()
                .world()
                .non_send::<Ui>()
                .presentation(hud)
                .is_none()
        );
        let scale = dpi as f32;
        let position = Vec2::new(12.0 / scale + 10.0, 14.0 / scale + 7.0);
        let click = || {
            [Pressed, Released].map(|phase| InputEdgeKind::PointerButton {
                pointer: InputPointerId::PRIMARY,
                button: MouseButton::Left,
                phase,
                position: Some(position),
            })
        };
        input(&mut runner, click());
        let first = presented(&mut runner);
        assert_eq!(first.window.surface.window, WindowId::PRIMARY);
        assert!(first.render.submission_id.is_some());
        assert_eq!(first.window.frame_index, first.render.frame_index);
        assert_eq!(runner.runtime().world().resource::<Counts>().activations, 0);
        let frame = runner.latest_frame().unwrap();
        let (image, _) = &frame.images[0];
        let packet = frame
            .report
            .presented_packet(nara::render_core::RenderFrameTarget::Image(*image))
            .unwrap();
        assert_eq!(
            packet.logical_target(),
            RenderTarget::Window(WindowId::PRIMARY)
        );
        assert_eq!(packet.views().len(), 1);
        runner
            .runtime_mut()
            .with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    let mut query = SystemState::<WorldPointer>::new(world);
                    let center = Vec2::splat(SIZE as f32 / (2.0 * scale));
                    let point = query
                        .get(world)
                        .unwrap()
                        .point_2d(WindowId::PRIMARY, center)
                        .unwrap();
                    assert_eq!(point.presentation, first.render);
                    let hit = world
                        .resource::<PresentedSpritePicks2d>()
                        .pick_raster(
                            point.target,
                            point.presentation,
                            point.view,
                            point.screen_position,
                            world.entities(),
                        )
                        .unwrap();
                    assert_eq!(hit.entity, sprite);
                })
            })
            .unwrap();
        let hud_presentation = |runner: &SupervisedOffscreenRunner, hud: UiId| {
            runner
                .runtime()
                .world()
                .non_send::<Ui>()
                .presentation(hud)
                .unwrap()
        };
        assert_eq!(
            hud_presentation(&runner, hud).frame_index,
            first.render.frame_index
        );
        assert!(hud_presentation(&runner, hud).work.atlas_upload_bytes > 0);
        let pixels = runner.readback_latest().unwrap().unwrap();
        assert_near(pixel(&pixels, 11, 14), BLUE_PIXEL);
        assert_near(pixel(&pixels, 12, 14), [255, 255, 0, 255]);
        assert_near(
            pixel(&pixels, 11 + 20 * dpi, 13 + 14 * dpi),
            [255, 255, 0, 255],
        );
        assert_near(pixel(&pixels, 12 + 20 * dpi, 14), BLUE_PIXEL);
        if let Some(directory) = std::env::var_os("NARA_TEST_OFFSCREEN_CAPTURE") {
            let file = std::path::PathBuf::from(directory).join(format!("hud-dpi-{dpi}.png"));
            write_rgba8_png(file, SIZE, SIZE, &pixels).unwrap();
        }
        for _ in 0..3 {
            presented(&mut runner);
        }
        let work = hud_presentation(&runner, hud).work;
        assert_eq!(work.atlas_upload_bytes, 0);
        assert_eq!(work.instance_upload_bytes, 0);
        assert!(work.draw_calls > 0);

        input(
            &mut runner,
            [
                InputEdgeKind::Window(InputWindowEvent::Focused(true)),
                InputEdgeKind::PointerMoved {
                    pointer: InputPointerId::PRIMARY,
                    position,
                },
            ],
        );
        input(&mut runner, click());
        presented(&mut runner);
        assert_eq!(runner.runtime().world().resource::<Counts>().activations, 1);
        input(
            &mut runner,
            [Pressed, Released].map(|phase| InputEdgeKind::Key {
                key: KeyCode::Enter,
                phase,
            }),
        );
        presented(&mut runner);
        assert_eq!(runner.runtime().world().resource::<Counts>().activations, 2);
        input(
            &mut runner,
            [Pressed, Released].map(|phase| InputEdgeKind::Gamepad {
                gamepad: 1,
                kind: GamepadInputKind::Button {
                    button: GamepadButton::South,
                    phase,
                },
            }),
        );
        presented(&mut runner);
        assert_eq!(runner.runtime().world().resource::<Counts>().activations, 3);
        assert_eq!(runner.runtime().world().resource::<Counts>().updates, 0);
        runner.finish().unwrap();
    }
}

fn window_app() -> App {
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::offscreen()).unwrap();
    app.add_plugin(nara::window::WindowPlugin {
        primary_window: Some(Window::new("In flight", WindowResolution::new(SIZE, SIZE))),
    })
    .unwrap();
    app.world_mut()
        .unwrap()
        .spawn((Camera::flat_2d(), Transform::IDENTITY));
    app
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn stale_window_submissions_cannot_publish_or_satisfy_readiness() {
    let context = gpu();
    for change in ["resize", "zero", "scale", "insets", "remove"] {
        let mut runner = SupervisedOffscreenRunner::start(
            context.clone(),
            window_app(),
            DevRuntimeHost::new(DevLaunchMode::Offscreen, None),
        )
        .unwrap();
        runner.poll().unwrap();
        runner
            .runtime_mut()
            .with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    let (entity, mut window) = world
                        .query::<(Entity, &mut Window)>()
                        .single_mut(world)
                        .unwrap();
                    match change {
                        "resize" => window.resolution.physical_width *= 2,
                        "zero" => window.resolution.physical_height = 0,
                        "scale" => window.resolution.scale_factor = 2.0,
                        "insets" => window.resolution.safe_area_insets.top = 5.0,
                        _ => {
                            world.despawn(entity);
                        }
                    }
                })
            })
            .unwrap();
        nara::render_core::gpu::poll_gpu(&context, None, Duration::from_secs(10)).unwrap();
        runner.poll().unwrap();
        assert!(runner.latest_frame().is_none(), "{change}");
        assert!(
            !runner
                .runtime()
                .world()
                .contains_resource::<OffscreenWindowPresentation>(),
            "{change}"
        );
        assert!(!runner.readiness().first_output_ready, "{change}");
        if !matches!(change, "remove" | "zero") {
            assert!(presented(&mut runner).render.frame_index > 1);
        }
        runner.finish().unwrap();
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn stop_retires_without_committing_the_outstanding_submission() {
    use nara::app::{AppExit, RuntimeControl, RuntimeState};
    let mut runner = SupervisedOffscreenRunner::start(
        gpu(),
        window_app(),
        DevRuntimeHost::new(DevLaunchMode::Offscreen, None),
    )
    .unwrap();
    runner.poll().unwrap();
    let _ = runner.runtime_mut().request_control(RuntimeControl::Stop);
    runner.poll().unwrap();
    assert_eq!(runner.runtime().state(), RuntimeState::Stopping);
    assert!(runner.latest_frame().is_none());
    let deadline = Instant::now() + Duration::from_secs(2);
    while runner.poll().unwrap() != Some(AppExit::Requested) {
        assert!(Instant::now() < deadline);
    }
    runner.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn supervised_gpu_request_honors_the_apps_required_limits() {
    use nara::render_core::gpu::GpuDeviceRequirements;
    let mut app = window_app();
    let mut requirements = GpuDeviceRequirements::default();
    requirements.required_limits.max_texture_dimension_2d = u32::MAX;
    app.insert_resource(requirements).unwrap();
    app.add_systems(
        CoreStage::Update,
        |mut exit: ResMut<nara::app::AppExitRequests>| exit.request_success(),
    )
    .unwrap();
    let error = SupervisedOffscreenRunner::run_app(app)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("max_texture_dimension_2d") || error.contains("4294967295"),
        "{error}"
    );
}
