//! Cross-crate GPU proof that WindowPlugin, OffscreenRunner, UiPlugin, and DevRuntimeHost
//! observe and recover through the single authoritative ECS `LifecycleStateMachine`.

use nara_app::App;
use nara_dev_runtime::{
    DevLaunchMode, DevRuntimeBindingsPlugin, DevRuntimeHost,
    dev_channel::{DevChannelClient, DevChannelHost, DevFrameKind},
    session_rpc::*,
};
use nara_render_core::{
    RenderPlugin,
    gpu::{GpuDeviceRequirements, wgpu},
};
use nara_render_host::{OffscreenRunner, OffscreenWindowPresentation};
use nara_ui::{Ui, UiDocument, UiPlugin, parse_blueprint};
use nara_window::{LifecycleStateMachine, WindowEvent, WindowId, WindowPlugin};
use std::time::{Duration, Instant};

#[test]
#[ignore = "requires a Vulkan GPU adapter"]
fn one_window_one_presentation_across_ui_and_rpc() {
    let mut app = App::new();
    app.add_plugins((
        nara_asset::AssetPlugin,
        nara_input::InputPlugin,
        RenderPlugin::default(),
        WindowPlugin::default(),
        UiPlugin,
        DevRuntimeBindingsPlugin,
    ))
    .unwrap();
    let panel = parse_blueprint(
        "@fret(1)\nexport component Panel() { frame(w: 24px, h: 24px, bg: #112233) }",
    )
    .unwrap();
    app.world_mut()
        .unwrap()
        .non_send_mut::<Ui>()
        .mount_overlay(UiDocument::new(panel, "Panel").unwrap());
    let gpu = OffscreenRunner::request_gpu(
        Some(wgpu::Backends::VULKAN),
        Some(app.world().resource::<GpuDeviceRequirements>().clone()),
    )
    .unwrap();
    let mut runner = OffscreenRunner::new_window(gpu, app, Default::default()).unwrap();
    let mut peer = DevChannelHost::bind().unwrap();
    let mut bootstrap = vec![];
    peer.write_bootstrap(&mut bootstrap).unwrap();
    let client = DevChannelClient::connect(peer.address(), bootstrap.as_slice()).unwrap();
    let mut host = DevRuntimeHost::new(DevLaunchMode::Offscreen, Some(client));
    let window_id = WindowId::PRIMARY;
    let mut observe = |runner: &mut OffscreenRunner| {
        let world = runner.runtime().world();
        let stamp = world.resource::<OffscreenWindowPresentation>().window;
        let m = world.resource::<LifecycleStateMachine>();
        assert_eq!(m.window(window_id).unwrap().last_presented, Some(stamp));
        let generation = m.snapshot(Some(window_id)).window_generation.unwrap().get();
        let ui = world.non_send::<Ui>().causal_snapshot().presentation;
        assert_eq!(ui.frame_index, stamp.frame_index);
        assert_eq!(ui.presentation_sequence, stamp.presentation_sequence);
        assert_eq!(ui.gpu_epoch, Some(stamp.gpu_epoch.get()));
        assert_eq!(ui.geometry_revision, stamp.surface.geometry.get());
        assert_eq!(ui.surface_generation, Some(stamp.surface.binding.get()));
        let query = CausalObserveQuery {
            domain: CausalDomain::Lifecycle,
            mode: CausalMode::Summary,
            window: None,
            seat: None,
            target_id: None,
            since: None,
        };
        let request = SessionRpcRequest::Observe(ObserveRequest {
            view: ObserveView::Status,
            filter: ObserveFilter {
                causal: Some(query),
                ..Default::default()
            },
            fence: None,
            max_bytes: None,
        });
        let sequence = peer
            .send_frame(wire::encode_request(&request).unwrap())
            .unwrap();
        let start = Instant::now();
        let reply = loop {
            assert!(start.elapsed() < Duration::from_secs(5));
            host.poll_commands(runner.runtime_mut()).unwrap();
            if let Some(frame) = peer.try_recv().unwrap()
                && frame.kind == DevFrameKind::Ack
                && frame.sequence == sequence
            {
                break wire::decode_response(&frame).unwrap();
            }
            std::thread::yield_now();
        };
        let SessionRpcResponse::Observe(reply) = reply else {
            panic!("{reply:?}")
        };
        let g = &reply.data["lifecycle"]["generations"];
        assert_eq!(g[0], generation);
        assert_eq!(g[1], stamp.surface.binding.get());
        assert_eq!(g[2], stamp.surface.geometry.get());
        assert_eq!(g[3], stamp.gpu_epoch.get());
        stamp
    };
    for width in [640, 800] {
        runner
            .runtime_mut()
            .with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    nara_window::push_window_event(
                        world,
                        WindowEvent::Resized {
                            window_id,
                            resolution: nara_window::WindowResolution::new(width, 360),
                        },
                    );
                })
            })
            .unwrap();
        runner.step(Duration::from_millis(16)).unwrap();
        observe(&mut runner);
    }
    let old = runner
        .runtime()
        .world()
        .resource::<OffscreenWindowPresentation>()
        .window;
    runner.renderer().context().device().destroy();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(Instant::now() < deadline);
        let _ = runner.renderer_mut().poll_gpu();
        if runner.renderer().context().is_lost() {
            break;
        }
        std::thread::yield_now();
    }
    assert!(matches!(
        runner.render_current(),
        Err(nara_render_host::OffscreenRunnerError::WindowSuspended)
    ));
    let m = runner.runtime().world().resource::<LifecycleStateMachine>();
    assert!(m.window(window_id).unwrap().last_presented.is_none());
    assert_eq!(m.gpu().attempts, 0);
    let due = m.next_wake().unwrap();
    m.advance_clock(m.clock_origin().unwrap() + Duration::from_millis(due));
    runner.step(Duration::from_millis(16)).unwrap();
    let fresh = observe(&mut runner);
    assert!(fresh.gpu_epoch > old.gpu_epoch);
    assert!(fresh.surface.binding > old.surface.binding);
    let m = runner.runtime().world().resource::<LifecycleStateMachine>();
    assert_eq!(m.gpu().attempts, 0);
    assert_eq!(m.window(window_id).unwrap().recovery.attempts, 0);
    assert_eq!(m.next_wake(), None);
    runner.finish().unwrap();
}
