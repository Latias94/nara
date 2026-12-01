#![cfg(all(feature = "runtime-input", feature = "render-wgpu"))]

use std::time::Duration;

use nara::{
    app::{App, CoreStage, ExecutionProfile, RuntimeInstance},
    core::{Color, Mat4, Vec2},
    ecs::{IntoScheduleConfigs, Query, ResMut, Resource},
    input::{InputPlugin, InputSet},
    render_core::{
        ExtractedView, ExtractedViews, RenderPlugin, RenderTarget, RenderViewId, ViewLoadOp,
        ViewMapping3d, ViewportRect, WorldInputMapping2d, WorldPointer,
        build_render_frame_packet_with_world_canvas,
        runtime_integration::publish_presented_world_frame,
    },
    window::{Window, WindowEvent, WindowPlugin, WindowResolution, push_window_driver_event},
};

#[derive(Default, Resource)]
struct Samples(Vec<(WindowResolution, bool, bool)>);

fn observe(windows: Query<&Window>, pointer: WorldPointer, mut samples: ResMut<Samples>) {
    let window = windows.single().unwrap();
    samples.0.push((
        window.resolution,
        window.focused,
        pointer.ray_3d(window.id, Vec2::ONE).is_some(),
    ));
}

fn check_ingress(profile: ExecutionProfile) {
    let window = Window {
        resolution: WindowResolution::new(64, 64),
        focused: true,
        ..Window::default()
    };
    let mut app = App::new();
    app.set_execution_profile(profile).unwrap();
    app.add_plugins((
        InputPlugin,
        RenderPlugin::default(),
        WindowPlugin {
            primary_window: Some(window.clone()),
        },
    ))
    .unwrap();
    app.init_resource::<Samples>().unwrap();
    app.add_systems(
        CoreStage::First,
        (
            observe.in_set(InputSet::RouteUi),
            observe.in_set(InputSet::QueryWorldPointer),
        ),
    )
    .unwrap();
    let camera = app.world_mut().unwrap().spawn_empty().id();
    let mut runtime = RuntimeInstance::start(app).unwrap();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: camera,
        target: RenderTarget::PrimaryWindow,
        viewport: ViewportRect::new(0, 0, 64, 64).unwrap(),
        mapping: ViewMapping3d::new(Mat4::IDENTITY).unwrap().into(),
        order: 0,
        load: ViewLoadOp::Clear(Color::BLACK),
    });
    let packet = build_render_frame_packet_with_world_canvas(
        runtime.generation(),
        1,
        Some(window.id),
        [&window],
        &views,
        None,
    )
    .unwrap()
    .unwrap();
    runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                publish_presented_world_frame(world, &packet, Some(WorldInputMapping2d::identity()))
            })
        })
        .unwrap();
    runtime.drive(Duration::ZERO).unwrap();
    let resized = WindowResolution::new(96, 96);
    runtime
        .with_driver_scope(|scope| {
            push_window_driver_event(
                scope,
                WindowEvent::Resized {
                    window_id: window.id,
                    resolution: resized,
                },
            )
            .unwrap();
            push_window_driver_event(
                scope,
                WindowEvent::Focused {
                    window_id: window.id,
                    focused: false,
                },
            )
            .unwrap();
        })
        .unwrap();
    runtime.drive(Duration::ZERO).unwrap();
    assert_eq!(
        runtime.world().resource::<Samples>().0,
        [
            (window.resolution, true, true),
            (window.resolution, true, true),
            (resized, false, false),
            (resized, false, false)
        ]
    );
}

#[test]
fn window_events_precede_screen_ui_and_3d_picking() {
    check_ingress(ExecutionProfile::Serial);
}

#[cfg(all(feature = "parallel-executor", not(target_arch = "wasm32")))]
#[test]
fn parallel_window_events_precede_screen_ui_and_3d_picking() {
    check_ingress(ExecutionProfile::Parallel);
}
