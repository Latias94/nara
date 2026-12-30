use super::*;
use nara_app::{
    Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId, RollbackCompatibility,
};

#[test]
fn checkpointable_plugin_needs_explicit_coverage() {
    struct Uncovered;
    impl Plugin for Uncovered {
        fn declaration() -> &'static PluginDeclaration {
            const D: PluginDeclaration =
                PluginDeclaration::new(PluginId::new("test.uncovered"), PluginCategory::Platform)
                    .with_rollback_compatibility(RollbackCompatibility::Checkpointable);
            &D
        }
        fn build(&self, _: &mut App) -> Result<(), PluginError> {
            Ok(())
        }
    }
    let mut app = App::new();
    app.add_plugin(Uncovered).unwrap();
    app.register_fixed_checkpoint::<Score>().unwrap();
    let mut session = Session::start(app);
    let r = session.checkpoint(CheckpointOp::Capture { label: None });
    assert_eq!(r.status, CheckpointOutcomeStatus::Rejected);
    assert!(!r.admission.admitted);
    assert_eq!(
        r.admission.uncovered_checkpointable_plugins,
        ["test.uncovered"]
    );
    assert!(r.reason.unwrap().contains("test.uncovered"));
}

#[test]
fn checkpoint_capacity_recovers_after_drop() {
    use CheckpointOp::*;
    use CheckpointOutcomeStatus::*;
    let mut app = App::new();
    app.register_fixed_checkpoint::<Score>().unwrap();
    let mut session = Session::start(app);
    let mut ids = vec![];
    for _ in 0..16 {
        let r = session.checkpoint(Capture { label: None });
        assert_eq!(r.status, Captured);
        ids.push(r.checkpoint_id.unwrap());
    }
    let r = session.checkpoint(Capture { label: None });
    assert_eq!(r.status, Rejected);
    assert!(r.reason.unwrap().contains("capacity (16)"));
    assert_eq!(
        session
            .checkpoint(Drop {
                checkpoint_id: ids[0]
            })
            .status,
        Dropped
    );
    assert_eq!(session.checkpoint(Capture { label: None }).status, Captured);
}

#[test]
fn runtime_event_overflow_is_counted_once_across_stamps() {
    use nara_dev_protocol::events::{EventChannel, EventLevel};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    let mut session = Session::start(App::new());
    let sent = AtomicBool::new(false);
    session.mutate(|w| {
        w.resource_mut::<DevRuntimeProviders>()
            .add_event_drain(Arc::new(move |_, _| {
                if sent.swap(true, Ordering::Relaxed) {
                    return Default::default();
                }
                let mut burst = vec![
                    DevEventEnvelope {
                        channel: EventChannel::Runtime,
                        level: EventLevel::Info,
                        session_epoch: None,
                        fixed_tick: None,
                        frame_index: None,
                        scene_revision: None,
                        code: None,
                        message: "burst".into(),
                        data_json: None
                    };
                    263
                ];
                let mut oversize = burst[0].clone();
                oversize.message =
                    "x".repeat(nara_dev_protocol::dev_channel::MAX_DEV_PAYLOAD_BYTES);
                burst.insert(0, oversize);
                burst.into()
            }))
    });
    session.poll();
    let r = session.observe(ObserveView::Status, Default::default());
    assert_eq!(r.stamp.runtime_dropped_events, 8);
    assert_eq!(session.run(step(1)).stamp.runtime_dropped_events, 8);
    assert_eq!(
        session
            .checkpoint(CheckpointOp::Capabilities)
            .stamp
            .runtime_dropped_events,
        8
    );
}

#[test]
fn consecutive_perf_details_arrive_before_content_readiness() {
    use nara_dev_protocol::dev_channel::{DETAIL_TOPIC, DevFrameEncoding};
    let mut session = Session::start(App::new());
    let request = || DevChannelFrame::request(DETAIL_TOPIC, DevFrameEncoding::Binary, vec![]);
    let first = session.peer.send_frame(request()).unwrap();
    let second = session.peer.send_frame(request()).unwrap();
    for seq in [first, second] {
        let reply = session.receive(seq);
        assert_eq!(reply.topic, DETAIL_TOPIC);
        assert!(!reply.payload.is_empty());
        assert!(!session.host.readiness().is_ready());
    }
}
#[test]
fn oversized_event_data_is_metered_before_projection() {
    use nara_dev_protocol::events::{EventChannel, EventLevel};
    let mut session = Session::start(App::new());
    session.mutate(|w| {
        w.resource_mut::<DevRuntimeProviders>()
            .add_event_drain(std::sync::Arc::new(|_, _| {
                vec![DevEventEnvelope {
                    channel: EventChannel::Runtime,
                    level: EventLevel::Info,
                    session_epoch: None,
                    fixed_tick: None,
                    frame_index: None,
                    scene_revision: None,
                    code: None,
                    message: String::new(),
                    data_json: Some(" ".repeat(MAX_EVENT_DATA_BYTES + 1)),
                }]
                .into()
            }))
    });
    session.poll();
    assert_eq!(
        session.host.dropped_event_bytes(),
        (MAX_EVENT_DATA_BYTES + 1) as u64
    );
}

#[test]
fn burst_production_is_bounded_and_tail_metered() {
    use nara_dev_protocol::events::{EventChannel, EventLevel};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let mut s = Session::start(App::new());
    let produced = Arc::new(AtomicUsize::new(0));
    let counter = produced.clone();
    s.mutate(|w| {
        w.resource_mut::<DevRuntimeProviders>()
            .add_event_drain(Arc::new(move |_, budget| {
                if counter.load(Ordering::Relaxed) != 0 {
                    return Default::default();
                }
                let count = budget.count.min(budget.bytes / 5).min(100_000);
                let events = (0..count)
                    .map(|_| {
                        counter.fetch_add(1, Ordering::Relaxed);
                        DevEventEnvelope {
                            channel: EventChannel::Runtime,
                            level: EventLevel::Info,
                            session_epoch: None,
                            fixed_tick: None,
                            frame_index: None,
                            scene_revision: None,
                            code: None,
                            message: "burst".into(),
                            data_json: None,
                        }
                    })
                    .collect();
                let dropped = 100_000 - count as u64;
                nara_dev_runtime::EventBatch {
                    events,
                    dropped,
                    dropped_bytes: 5 * dropped,
                }
            }))
    });
    s.poll();
    assert_eq!(produced.load(Ordering::Relaxed), 512);
    assert_eq!(s.host.dropped_event_bytes(), 5 * (100_000 - 256));
    assert_eq!(
        s.observe(ObserveView::Status, Default::default())
            .stamp
            .runtime_dropped_events,
        100_000 - 256
    );
}
