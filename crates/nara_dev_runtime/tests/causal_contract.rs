#![cfg(any(target_os = "linux", target_os = "macos", windows))]
use SessionRpcRequest as Request;
use SessionRpcResponse as Response;
use nara_app::{App, RuntimeInstance};
use nara_dev_protocol::{
    dev_channel::{
        DevChannelClient, DevChannelFrame, DevChannelHost, DevControlCommand, DevControlEvent,
        DevControlRequest, DevFrameKind,
    },
    session_rpc::*,
};
use nara_dev_runtime::{DevLaunchMode, DevRuntimeHost, DevRuntimeProviders};
use serde_json::{from_value, json, to_value};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

struct Session {
    peer: DevChannelHost,
    host: DevRuntimeHost,
    rt: RuntimeInstance,
}

impl Session {
    fn new() -> Self {
        let mut app = App::new();
        let mut providers = DevRuntimeProviders::default();
        providers.set_input_handler(Arc::new(|_, _, _, _| {
            panic!("unavailable input reached custom handler")
        }));
        providers.register_observe_view(
            ObserveView::Audio,
            Arc::new(|_, _, _| panic!("causal query reached unrelated view")),
        );
        app.insert_resource(providers).unwrap();
        let mut peer = DevChannelHost::bind().unwrap();
        let mut bootstrap = Vec::new();
        peer.write_bootstrap(&mut bootstrap).unwrap();
        let client = DevChannelClient::connect(peer.address(), bootstrap.as_slice()).unwrap();
        Self {
            peer,
            host: DevRuntimeHost::new(DevLaunchMode::Headless, Some(client)),
            rt: RuntimeInstance::start(app).unwrap(),
        }
    }

    fn exchange(&mut self, frame: DevChannelFrame) -> DevChannelFrame {
        let deadline = Instant::now() + Duration::from_secs(5);
        let seq = loop {
            self.host.poll_commands(&mut self.rt).unwrap();
            match self.peer.send_frame(frame.clone()) {
                Ok(seq) => break seq,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => (),
                Err(e) => panic!("{e}"),
            }
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        };
        loop {
            self.host.poll_commands(&mut self.rt).unwrap();
            if let Some(reply) = self.peer.try_recv().unwrap()
                && reply.kind == DevFrameKind::Ack
                && reply.sequence == seq
            {
                return reply;
            }
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
    }

    fn rpc(&mut self, r: Request) -> Response {
        wire::decode_response(&self.exchange(wire::encode_request(&r).unwrap())).unwrap()
    }

    fn observe(&mut self, view: ObserveView, query: serde_json::Value) -> Response {
        self.rpc(Request::Observe(ObserveRequest {
            view,
            filter: from_value(json!({"causal":query})).unwrap(),
            fence: None,
            max_bytes: None,
        }))
    }
}

#[test]
fn causal_queries_are_validated_before_view_dispatch() {
    let mut s = Session::new();
    for (view, domain) in [
        (ObserveView::Audio, "audio"),
        (ObserveView::Ui, "ui"),
        (ObserveView::Status, "input"),
        (ObserveView::Perf, "input"),
        (ObserveView::Status, "lifecycle"),
        (ObserveView::Perf, "lifecycle"),
    ] {
        let r = s.observe(view, json!({"domain":domain,"mode":"summary"}));
        let Response::Observe(r) = r else {
            panic!("{r:?}")
        };
        let data = r.data.get(domain).unwrap_or(&r.data);
        assert_eq!(data["available"], false);
        assert_eq!(data["reason"], "provider_unavailable");
    }
    for q in [
        json!({"domain":"ui","mode":"summary"}),
        json!({"domain":"audio","mode":"why"}),
        json!({"domain":"audio","mode":"summary","target_id":3}),
        json!({"domain":"audio","mode":"why","target_id":3,"since":1}),
    ] {
        assert!(
            matches!(s.observe(ObserveView::Audio,q),Response::Error{code,..} if code=="invalid_causal_query")
        );
    }
    assert!(matches!(
        s.observe(
            ObserveView::Ui,
            json!({"domain":"ui","mode":"why","target_id":7})
        ),
        Response::Observe(_)
    ));
    assert!(matches!(
        s.observe(
            ObserveView::Perf,
            json!({"domain":"lifecycle","mode":"history","since":3})
        ),
        Response::Observe(_)
    ));
    assert!(
        from_value::<CausalObserveQuery>(json!({"domain":"ui","mode":"why","text":"x"})).is_err()
    );
}

#[test]
fn synthetic_kinds_round_trip_and_cannot_bypass_preflight() {
    let mut s = Session::new();
    let frame = s.exchange(
        DevControlRequest {
            command: DevControlCommand::AcquireLease {
                client_id: "test".into(),
            },
            lease_id: None,
        }
        .into_frame(),
    );
    let DevControlEvent::LeaseGranted { lease_id } = DevControlEvent::from_frame(&frame).unwrap()
    else {
        panic!()
    };
    for name in [
        "touch_start",
        "touch_move",
        "touch_end",
        "touch_cancel",
        "ime_begin",
        "ime_preedit",
        "ime_commit",
        "ime_cancel",
        "gamepad_connect",
        "gamepad_disconnect",
        "window_focus",
        "window_blur",
        "viewport_metrics_changed",
    ] {
        let mut data = json!({"kind":name,"window":1});
        if name.starts_with("touch") {
            data["device"] = json!(1);
            data["contact"] = json!(0);
            data["incarnation"] = json!(9);
            if name != "touch_cancel" {
                data["x"] = json!(4.);
                data["y"] = json!(2.);
            }
        }
        if name.starts_with("ime") {
            data["composition"] = json!(2);
            if matches!(name, "ime_preedit" | "ime_commit") {
                data["text"] = json!("a");
            }
        }
        if name.starts_with("gamepad") {
            data = json!({"kind":name,"gamepad":12});
        }
        if name == "viewport_metrics_changed" {
            data["metrics"] = json!({"physical_width":400,"physical_height":800,"scale_factor":1.,"safe_area_px":[0,0,0,0],"visible_rect":[0,0,400,800],"keyboard_mode":"hidden"});
        }
        let kind: SyntheticInputKind = from_value(data).unwrap();
        assert_eq!(
            from_value::<SyntheticInputKind>(to_value(&kind).unwrap()).unwrap(),
            kind
        );
        let event = |kind| TickInputEvent {
            seat: 0,
            tick_offset: 0,
            kind,
        };
        let op = RunOp::Input {
            inputs: vec![
                event(SyntheticInputKind::Text { text: "a".into() }),
                event(kind),
            ],
        };
        assert!(
            matches!(s.rpc(Request::Run(RunRequest{lease_id,op})),Response::Error{code,..} if code=="synthetic_input_unavailable")
        );
    }
    let op = RunOp::Action {
        action_id: "test.device_lost".into(),
        args: Default::default(),
    };
    assert!(
        matches!(s.rpc(Request::Run(RunRequest{lease_id,op})),Response::Error{code,..} if code=="fault_injection_unavailable")
    );
    assert!(matches!(
        from_value::<SyntheticInputKind>(
            json!({"kind":"gamepad_button","button":"South","pressed":true})
        ),
        Ok(SyntheticInputKind::GamepadButton { gamepad: None, .. })
    ));
}

#[test]
fn only_seven_exact_actions_are_reserved() {
    for id in [
        "test.surface_lost",
        "test.device_lost",
        "test.application_suspend",
        "test.application_resume",
        "test.audio_interrupted",
        "test.audio_resume",
        "test.memory_pressure",
    ] {
        assert_eq!(
            classify_dev_action(id),
            DevelopmentActionClass::LifecycleFault
        );
        assert_eq!(
            classify_dev_action(&format!("{id}.extra")),
            DevelopmentActionClass::Gameplay
        );
    }
    assert_eq!(
        classify_dev_action("test.jump"),
        DevelopmentActionClass::Gameplay
    );
}

#[test]
fn downstream_snapshots_are_available_without_gpu_bindings() {
    let state = nara_input::InputCausalState::default();
    assert_eq!(
        state.snapshot(),
        nara_input::InputCausalSnapshot::unavailable()
    );
    assert!(state.why(1).is_none());
    #[cfg(feature = "ui-inspect")]
    {
        let ui = nara_ui::Ui::default();
        assert_eq!(
            ui.causal_snapshot(),
            nara_ui::UiCausalSnapshot::unavailable()
        );
        assert!(ui.causal_why(1).is_none());
    }
    #[cfg(feature = "audio")]
    {
        let snapshot = nara_audio::AudioCausalSnapshot::unavailable();
        assert!(!snapshot.available);
        assert_eq!(snapshot.realtime.command_capacity, 512);
        let mixer = nara_audio::AudioMixer::mock().unwrap();
        let live = mixer.causal_snapshot();
        assert!(live.available);
        assert_eq!(live.audio_epoch, Some(mixer.audio_epoch()));
        assert!(live.transport.sample_rate > 0);
        assert_eq!(
            live.realtime.command_capacity,
            snapshot.realtime.command_capacity
        );
        assert_eq!(live.voices.physical, 0);
        assert!(mixer.causal_why(1).is_none());
    }
}
