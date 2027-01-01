#![cfg(any(target_os = "linux", target_os = "macos", windows))]
use SessionRpcRequest as Request;
use SessionRpcResponse as Response;
use nara_app::{App, FixedTime, RuntimeInstance, RuntimeTimeSettings};
use nara_dev_protocol::{
    dev_channel::{
        DevChannelClient, DevChannelFrame, DevChannelHost, DevControlCommand as Command,
        DevControlEvent as Event, DevControlRequest, DevFrameKind,
    },
    session_rpc::*,
};
use nara_dev_runtime::{
    DevLaunchMode, DevRuntimeBindingsPlugin, DevRuntimeHost, DevRuntimeProviders,
};
use nara_ecs::{Entity, World};
use std::time::{Duration, Instant};

#[test]
fn mcp_perf_health_survives_session_projection() {
    use nara_dev_runtime::ObservedEngineHealth;
    use nara_telemetry::{EngineHealthSnapshot, HealthGpuBreakerState, Measurement, ReasonCode};
    let mut session = Session::start(App::new());
    let observe = |s: &mut Session| {
        let response = s.observe(ObserveView::Perf, Default::default());
        serde_json::from_value::<EngineHealthSnapshot>(response.data["health"].clone()).unwrap()
    };
    assert_eq!(
        observe(&mut session).io_queued,
        Measurement::Unavailable(ReasonCode::MissingProvider)
    );
    let mut sample = EngineHealthSnapshot::default();
    sample.gpu_breaker.set_degraded();
    sample.set_device_counts(4, 3, 2);
    sample.set_io(7, 1, 0);
    sample.set_drs_scale(0.8);
    sample.drs_timing_source.set_estimate();
    session.mutate(|w| w.insert_resource(ObservedEngineHealth(sample)));
    let result = observe(&mut session);
    assert_eq!(
        result.gpu_breaker,
        Measurement::Measured(HealthGpuBreakerState::Degraded)
    );
    assert_eq!(result, sample.with_live_providers(Default::default()));
}

struct Session {
    peer: DevChannelHost,
    host: DevRuntimeHost,
    rt: RuntimeInstance,
    lease: u64,
    events: Vec<DevEventEnvelope>,
    replies: std::collections::HashSet<u64>,
}
impl Session {
    fn start(app: App) -> Self {
        Self::with_mode(app, DevLaunchMode::Headless)
    }
    fn with_mode(mut app: App, mode: DevLaunchMode) -> Self {
        app.add_plugin(DevRuntimeBindingsPlugin).unwrap();
        app.world_mut()
            .unwrap()
            .resource_mut::<RuntimeTimeSettings>()
            .set_paused(true);
        let mut peer = DevChannelHost::bind().unwrap();
        let mut bootstrap = vec![];
        peer.write_bootstrap(&mut bootstrap).unwrap();
        let client = DevChannelClient::connect(peer.address(), bootstrap.as_slice()).unwrap();
        let host = DevRuntimeHost::new(mode, Some(client));
        let rt = RuntimeInstance::start(app).unwrap();
        let mut session = Self {
            peer,
            host,
            rt,
            lease: 0,
            events: vec![],
            replies: Default::default(),
        };
        let Event::LeaseGranted { lease_id } = session.control(Command::AcquireLease {
            client_id: "test".into(),
        }) else {
            panic!()
        };
        session.lease = lease_id;
        session
    }
    fn poll(&mut self) {
        self.host.poll_commands(&mut self.rt).unwrap();
        if self.rt.pending_control().is_some()
            || self.rt.state() == nara_app::RuntimeState::Stopping
        {
            self.rt.drive(Duration::ZERO).unwrap();
        }
    }
    fn send(&mut self, f: DevChannelFrame) -> u64 {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            self.poll();
            match self.peer.send_frame(f.clone()) {
                Ok(seq) => return seq,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => panic!("{e}"),
            };
            assert!(Instant::now() < deadline);
            std::thread::yield_now()
        }
    }
    fn receive(&mut self, seq: u64) -> DevChannelFrame {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            self.poll();
            while let Some(frame) = self.peer.try_recv().unwrap() {
                if frame.kind == DevFrameKind::Ack {
                    assert!(
                        self.replies.insert(frame.sequence),
                        "duplicate reply for {}",
                        frame.sequence
                    );
                    if frame.sequence == seq {
                        return frame;
                    }
                }
                if let Ok(e) = wire::decode_event(&frame) {
                    self.events.push(e)
                }
            }
            assert!(Instant::now() < deadline, "missing reply {seq}");
            std::thread::yield_now()
        }
    }
    fn control(&mut self, command: Command) -> Event {
        let seq = self.send(
            DevControlRequest {
                command,
                lease_id: (self.lease != 0).then_some(self.lease),
            }
            .into_frame(),
        );
        Event::from_frame(&self.receive(seq)).unwrap()
    }
    fn rpc(&mut self, r: Request) -> Response {
        let seq = self.send(wire::encode_request(&r).unwrap());
        wire::decode_response(&self.receive(seq)).unwrap()
    }
    fn observe(&mut self, view: ObserveView, filter: ObserveFilter) -> ObserveResponse {
        let r = self.rpc(Request::Observe(ObserveRequest {
            view,
            filter,
            fence: None,
            max_bytes: None,
        }));
        let Response::Observe(r) = r else {
            panic!("{r:?}")
        };
        r
    }
    fn run(&mut self, op: RunOp) -> RunResponse {
        let r = self.rpc(Request::Run(RunRequest {
            lease_id: self.lease,
            op,
        }));
        let Response::Run(r) = r else { panic!("{r:?}") };
        r
    }
    fn checkpoint(&mut self, op: CheckpointOp) -> CheckpointResponse {
        let lease_id = (!matches!(op, CheckpointOp::Capabilities)).then_some(self.lease);
        let r = self.rpc(Request::Checkpoint(CheckpointRequest { lease_id, op }));
        let Response::Checkpoint(r) = r else {
            panic!("{r:?}")
        };
        r
    }
    fn mutate(&mut self, f: impl FnOnce(&mut World)) {
        self.rt
            .with_driver_scope(|scope| scope.with_world_mut(f))
            .unwrap();
    }
}
fn observation_error(s: &mut Session, view: ObserveView) -> String {
    let reply = s.rpc(Request::Observe(ObserveRequest {
        view,
        filter: Default::default(),
        fence: None,
        max_bytes: None,
    }));
    let Response::Error { code, message } = reply else {
        panic!("{reply:?}")
    };
    assert_eq!(code, "observe_failed");
    message
}

#[test]
fn poisoned_observer_state_rejects_the_next_sample_without_losing_the_channel() {
    use std::sync::{Arc, Mutex};
    let mut s = Session::start(App::new());
    s.rt.drive(Duration::ZERO).unwrap();
    let revision = Arc::new(Mutex::new(17));
    s.mutate(|w| {
        let mut providers = w.resource_mut::<DevRuntimeProviders>();
        let camera = Arc::clone(&revision);
        providers.register_observe_view(
            ObserveView::Camera,
            Arc::new(move |_, _, _| {
                let _guard = camera.lock().unwrap();
                panic!("private camera state");
            }),
        );
        let sample = Arc::clone(&revision);
        providers.set_scene_revision_handler(Arc::new(move |_| *sample.lock().unwrap()));
    });
    assert!(!observation_error(&mut s, ObserveView::Camera).contains("private"));
    assert!(revision.is_poisoned());
    assert_eq!(
        observation_error(&mut s, ObserveView::Status),
        "scene revision sampling failed"
    );
    revision.clear_poison();
    assert_eq!(
        s.observe(ObserveView::Status, Default::default())
            .stamp
            .scene_revision,
        17
    );
}

#[test]
fn readiness_and_presentation_panics_fail_closed() {
    let mut s = Session::start(App::new());
    s.rt.drive(Duration::ZERO).unwrap();
    assert!(
        s.observe(ObserveView::Status, Default::default()).data["readiness"]["content_ready"]
            .as_bool()
            .unwrap()
    );
    s.mutate(|w| {
        w.resource_mut::<DevRuntimeProviders>()
            .observe(|_: &World| panic!("readiness"))
    });
    s.poll();
    assert!(!s.host.readiness().content_ready);
    s.mutate(|w| {
        w.resource_mut::<DevRuntimeProviders>()
            .set_output(|_: &World| panic!("output"))
    });
    assert_eq!(
        observation_error(&mut s, ObserveView::Status),
        "presentation sampling failed"
    );
    assert!(!s.host.readiness().first_output_ready);
    s.mutate(|w| {
        w.resource_mut::<DevRuntimeProviders>()
            .set_output(|_: &World| Some(1))
    });
    s.observe(ObserveView::Status, Default::default());
}

fn step(ticks: u32) -> RunOp {
    RunOp::StepFixed {
        ticks,
        inputs: vec![],
        actions: vec![],
    }
}
fn until(condition: StepUntilCondition) -> RunOp {
    RunOp::StepUntil {
        max_ticks: 10,
        condition,
        inputs: vec![],
        actions: vec![],
    }
}
#[test]
fn stamp_fences_lease_limits_and_exact_step_until() {
    let mut s = Session::start(App::new());
    let stamp = s.observe(ObserveView::Status, Default::default()).stamp;
    assert!(stamp.paused);
    assert!(
        matches!(s.rpc(Request::Observe(ObserveRequest{view:ObserveView::Snapshot,filter:Default::default(),fence:Some(SessionFence{fixed_tick:Some(123),..Default::default()}),max_bytes:None})),Response::Error{code,..} if code=="fence_mismatch")
    );
    for (lease_id, ticks, expected) in [
        (0, 1, "lease_required"),
        (s.lease, 0, "invalid_run"),
        (s.lease, 1025, "invalid_run"),
    ] {
        assert!(
            matches!(s.rpc(Request::Run(RunRequest{lease_id,op:step(ticks)})),Response::Error{code,..} if code==expected)
        )
    }
    assert_eq!(
        s.observe(ObserveView::Snapshot, Default::default()).stamp,
        stamp
    );
    let r = s.run(until(StepUntilCondition::FixedTick { target: 3 }));
    assert_eq!((r.ticks_executed, r.condition_met), (3, Some(true)));
    assert_eq!(
        s.run(until(StepUntilCondition::ActionQueueIdle))
            .ticks_executed,
        0
    );
    assert_eq!(
        s.run(until(StepUntilCondition::FixedTick { target: 100 }))
            .condition_met,
        Some(false)
    );
    assert_eq!(
        s.run(RunOp::HostFrame { inputs: vec![] }).stamp.fixed_tick,
        13
    );
}
#[derive(Clone, nara_ecs::Component)]
struct Score(u64);
impl nara_app::FixedCheckpoint for Score {
    const KEY: &'static str = "test.score";
    fn encode(&self, _: &World, _: Entity, out: &mut nara_app::FixedBytes<'_>) {
        out.u64(self.0)
    }
    fn same_fixed_state(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}
#[test]
fn checkpoint_admission_restore_despawn_and_drop() {
    use CheckpointOp::*;
    use CheckpointOutcomeStatus as Status;
    let mut rejected = Session::start(App::new());
    assert!(!rejected.checkpoint(Capabilities).admission.admitted);
    assert_eq!(
        rejected.checkpoint(Capture { label: None }).status,
        Status::Rejected
    );
    let mut app = App::new();
    app.add_plugin(nara_dev_runtime::DevLaunchPlugin::new(
        Ok(
            nara_dev_runtime::DevLaunchSettings::new(DevLaunchMode::Headless)
                .try_into()
                .unwrap(),
        ),
        None,
        |_| true,
    ))
    .unwrap();
    app.register_fixed_checkpoint::<Score>().unwrap();
    let e = app.world_mut().unwrap().spawn(Score(9)).id();
    let mut s = Session::start(app);
    assert!(s.checkpoint(Capabilities).admission.admitted);
    let captured = s.checkpoint(Capture { label: None });
    assert_eq!(captured.status, Status::Captured);
    let checkpoint_id = captured.checkpoint_id.unwrap();
    s.mutate(|w| w.get_mut::<Score>(e).unwrap().0 = 15);
    s.run(step(2));
    assert_eq!(
        s.checkpoint(Rollback { checkpoint_id }).status,
        Status::Restored
    );
    assert_eq!(s.rt.world().get::<Score>(e).unwrap().0, 9);
    s.mutate(|w| {
        w.despawn(e);
    });
    let failure = s.checkpoint(Rollback { checkpoint_id });
    assert_eq!(failure.status, Status::Rejected);
    assert!(failure.recommend_disposable_session);
    assert!(failure.reason.unwrap().contains("despawned"));
    assert_eq!(s.checkpoint(Drop { checkpoint_id }).status, Status::Dropped);
}
#[test]
fn event_pressure_does_not_starve_pause_and_stop() {
    use nara_dev_protocol::events::{EventChannel, EventLevel};
    let mut s = Session::start(App::new());
    s.mutate(|w| {
        w.resource_mut::<DevRuntimeProviders>()
            .add_event_drain(std::sync::Arc::new(|_, _| {
                vec![
                    DevEventEnvelope {
                        channel: EventChannel::Runtime,
                        level: EventLevel::Info,
                        session_epoch: None,
                        fixed_tick: None,
                        frame_index: None,
                        scene_revision: None,
                        code: None,
                        message: "example".into(),
                        data_json: None
                    };
                    32
                ]
                .into()
            }))
    });
    for control in [Command::Pause, Command::Stop] {
        let frame = wire::encode_request(&Request::Run(RunRequest {
            lease_id: s.lease,
            op: step(1024),
        }))
        .unwrap();
        s.send(frame);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !s.host.stepping_fixed() {
            s.poll();
            assert!(Instant::now() < deadline)
        }
        assert!(matches!(s.control(control), Event::Paused | Event::Stopped));
        assert!(s.rt.world().resource::<FixedTime>().tick() < 1024);
    }
    assert!(s.events.iter().any(|e| e.session_epoch.is_some()));
}
#[cfg(all(
    feature = "scene",
    feature = "animation",
    feature = "sprite-anim",
    feature = "render-data",
    feature = "ui-inspect",
    feature = "audio",
    feature = "physics-3d",
    feature = "picking-3d"
))]
mod providers;

#[cfg(feature = "asset")]
#[test]
fn sync_requires_a_new_presentation_and_rejects_headless() {
    use nara_dev_runtime::{DevOutputStatus, DevRuntimeOutputDriver};
    use std::sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    };
    struct MockOutput(Arc<AtomicU64>);
    impl DevRuntimeOutputDriver for MockOutput {
        fn presented_frame(&self, _: &World) -> Option<u64> {
            Some(self.0.load(Ordering::Acquire))
        }
        fn output_status(&self, _: &World) -> DevOutputStatus {
            let frame = self.0.load(Ordering::Acquire);
            DevOutputStatus {
                presented_frame: Some(frame),
                submitted_frame: Some(frame),
                renderer_generation: Some(1),
                renderer_fallback: false,
                device_lost: false,
            }
        }
    }
    let request = |lease_id| {
        Request::Sync(SyncRequest {
            lease_id,
            target_stage: ReloadSyncStage::Presented,
            paths: vec![],
            timeout_ms: Some(5000),
        })
    };
    let mut headless = Session::start(App::new());
    let Response::Sync(receipt) = headless.rpc(request(headless.lease)) else {
        panic!()
    };
    assert_eq!(receipt.status, ReloadSyncStatus::Rejected);
    assert_eq!(receipt.reason, Some(ReloadSyncReason::UnsupportedMode));

    // Without a mounted project watcher, offscreen sync honestly reports MissingWatcher.
    let mut unwatched = Session::with_mode(App::new(), DevLaunchMode::Offscreen);
    let Response::Sync(receipt) = unwatched.rpc(request(unwatched.lease)) else {
        panic!()
    };
    assert_eq!(receipt.status, ReloadSyncStatus::Rejected);
    assert_eq!(receipt.reason, Some(ReloadSyncReason::MissingWatcher));

    // With an observed reload coordinator batch, Presented waits for a fresh presentation frame
    // without advancing simulation ticks.
    let mut s = Session::with_mode(App::new(), DevLaunchMode::Offscreen);
    let frame = Arc::new(AtomicU64::new(1));
    let output = frame.clone();
    s.mutate(|w| {
        let mut p = w.resource_mut::<DevRuntimeProviders>();
        p.set_output(MockOutput(output));
        p.set_sync_handlers(
            Arc::new(|w, q, out| {
                let id = w
                    .get_resource_or_insert_with(nara_asset::sync::ReloadSyncCoordinator::default)
                    .begin_request(
                        nara_asset::sync::ReloadSyncStage::Presented,
                        q.paths.clone(),
                        Duration::from_millis(q.timeout_ms.unwrap_or(5000)),
                        out.presented_frame,
                    );
                Ok(id)
            }),
            Arc::new(|w, id, output_applicable, out| {
                match nara_asset::sync::poll_sync(
                    w,
                    id,
                    nara_asset::sync::ReloadPresentationState {
                        output_applicable,
                        renderer_generation: out.renderer_generation,
                        renderer_fallback: out.renderer_fallback,
                        device_lost: out.device_lost,
                        output_frame_index: out.presented_frame,
                        submitted_frame_index: out.submitted_frame,
                    },
                ) {
                    nara_asset::sync::ReloadSyncPoll::Pending { needs_present } => {
                        nara_dev_runtime::DevSyncPoll::Pending { needs_present }
                    }
                    nara_asset::sync::ReloadSyncPoll::Complete(r) => {
                        nara_dev_runtime::DevSyncPoll::Complete(ReloadSyncReceipt {
                            request_id: r.request_id,
                            target_stage: ReloadSyncStage::Presented,
                            reached_stage: r.reached_stage.map(|s| match s {
                                nara_asset::sync::ReloadSyncStage::Observed => {
                                    ReloadSyncStage::Observed
                                }
                                nara_asset::sync::ReloadSyncStage::Applied => {
                                    ReloadSyncStage::Applied
                                }
                                nara_asset::sync::ReloadSyncStage::Presented => {
                                    ReloadSyncStage::Presented
                                }
                            }),
                            status: match r.status {
                                nara_asset::sync::ReloadSyncStatus::Ok => ReloadSyncStatus::Ok,
                                nara_asset::sync::ReloadSyncStatus::Partial => {
                                    ReloadSyncStatus::Partial
                                }
                                nara_asset::sync::ReloadSyncStatus::Rejected => {
                                    ReloadSyncStatus::Rejected
                                }
                                nara_asset::sync::ReloadSyncStatus::TimedOut => {
                                    ReloadSyncStatus::TimedOut
                                }
                            },
                            reason: None,
                            input_generation: r.input_generation,
                            products: vec![],
                            consumers: vec![],
                            renderer_generation: r.renderer_generation,
                            output_frame_index: r.output_frame_index,
                        })
                    }
                }
            }),
            Arc::new(nara_asset::sync::is_sync_idle),
        );
    });
    let seq = s.send(wire::encode_request(&request(s.lease)).unwrap());
    let deadline = Instant::now() + Duration::from_secs(5);
    while !s
        .rt
        .world()
        .resource::<DevRuntimeProviders>()
        .take_paused_present_request()
    {
        s.poll();
        assert!(Instant::now() < deadline);
        std::thread::yield_now()
    }
    frame.store(2, Ordering::Release);
    let Response::Sync(r) = wire::decode_response(&s.receive(seq)).unwrap() else {
        panic!()
    };
    assert_eq!(r.output_frame_index, Some(2));
    assert_eq!(r.renderer_generation, Some(1));
    assert_eq!(r.reached_stage, Some(ReloadSyncStage::Presented));
    assert_eq!(s.rt.world().resource::<FixedTime>().tick(), 0);
}
#[test]
fn incompatible_plugin_denies_capture_even_with_checkpoints() {
    use nara_app::{
        Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId, RollbackCompatibility,
    };
    struct Watch;
    impl Plugin for Watch {
        fn declaration() -> &'static PluginDeclaration {
            const DECL: PluginDeclaration =
                PluginDeclaration::new(PluginId::new("test.watch"), PluginCategory::Platform)
                    .with_rollback_compatibility(RollbackCompatibility::Incompatible {
                        reason: "external state",
                    });
            &DECL
        }
        fn build(&self, _: &mut App) -> Result<(), PluginError> {
            Ok(())
        }
    }
    let mut app = App::new();
    app.add_plugin(Watch).unwrap();
    app.register_fixed_checkpoint::<Score>().unwrap();
    let mut s = Session::start(app);
    let result = s.checkpoint(CheckpointOp::Capture { label: None });
    assert!(result.recommend_disposable_session);
    assert_eq!(result.status, CheckpointOutcomeStatus::Rejected);
    assert_eq!(
        result.admission.incompatible_plugins[0].plugin_id,
        "test.watch"
    );
    assert_eq!(
        s.checkpoint(CheckpointOp::Rollback { checkpoint_id: 1 })
            .status,
        CheckpointOutcomeStatus::Rejected
    );
}

mod host;
#[cfg(feature = "net")]
#[path = "network_observe.rs"]
mod network_observe;

mod wave113;

#[test]
fn perf_detail_reports_rotation_truncation_and_incomplete_gpu_trees() {
    use nara_telemetry::*;
    let mut s = Session::start(App::new());
    s.rt.drive(Duration::ZERO).unwrap();
    let old =
        s.rt.world()
            .resource::<nara_app::RuntimeTelemetry>()
            .frame
            .unwrap();
    s.rt.drive(Duration::ZERO).unwrap();
    s.mutate(|w| {
        let mut t = w.resource_mut::<nara_app::RuntimeTelemetry>();
        let key = t.frame.unwrap();
        assert_ne!(old, key);
        t.spans = vec![
            SpanRecord {
                frame_sequence: key.sequence,
                ..Default::default()
            };
            2
        ];
        for serial in 1..=2 {
            t.gpu_details.push_back(GpuPassTree {
                frame_key: key,
                ticket: SubmissionTicket { epoch: 7, serial },
                gpu_duration_ns: Measurement::Measured(99),
                complete: serial == 2,
                dropped_scopes: u32::from(serial == 1),
                alignment: ClockAlignment::RelativeOnly,
                scopes: vec![GpuScope {
                    index: 1,
                    parent: Some(0),
                    name: "private".into(),
                    start_ns: 1,
                    duration_ns: if serial == 2 { 0 } else { 20 },
                    has_missing_children: serial == 1,
                }],
            });
        }
    });
    let mut query = |mode, frame_sequence, limit| {
        s.rpc(Request::Observe(ObserveRequest {
            view: ObserveView::Perf,
            fence: None,
            max_bytes: Some(16384),
            filter: ObserveFilter {
                perf: Some(Box::new(PerfQuery {
                    mode: Some(mode),
                    frame_sequence,
                    limit: Some(limit),
                    ..Default::default()
                })),
                ..Default::default()
            },
        }))
    };
    assert!(
        matches!(query(PerfMode::Cpu,Some(old.sequence),1), Response::Error {code,..} if code=="history_unavailable")
    );
    for (mode, field) in [(PerfMode::Cpu, "spans"), (PerfMode::Gpu, "gpu_scopes")] {
        for limit in 1..=2 {
            let Response::Observe(mut r) = query(mode.clone(), None, limit) else {
                panic!()
            };
            assert_eq!(r.truncated, limit == 1);
            project_perf(&mut r.data);
            let p = &r.data["profiler"];
            assert_eq!(p[field].as_array().unwrap().len(), limit);
            if mode == PerfMode::Gpu {
                for (i, row) in p[field].as_array().unwrap().iter().enumerate() {
                    assert_eq!(row["ticket"]["serial"], i + 1);
                    assert_eq!(row["parent"], 0);
                    let exclusive = if i == 0 {
                        serde_json::Value::Null
                    } else {
                        serde_json::json!(0)
                    };
                    assert_eq!(row.get("exclusive_ns"), Some(&exclusive));
                    assert!(row.get("name").is_none());
                    let tree = &p["gpu_trees"][i];
                    assert_eq!(tree["ticket"], row["ticket"]);
                    assert_eq!(tree["complete"], i == 1);
                    assert_eq!(tree["dropped_scopes"], usize::from(i == 0));
                }
            }
        }
    }
}
