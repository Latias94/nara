#![cfg(all(feature = "ai", feature = "dev-agent"))]
#![cfg(any(target_os = "linux", target_os = "macos", windows))]

use nara::ai::{AiAgent, AiPlugin, krisix::prelude::*};
use nara::dev_runtime::{
    DevLaunchMode, DevRuntimeBindingsPlugin, DevRuntimeHost,
    dev_channel::{DevChannelClient, DevChannelHost, DevFrameKind},
    session_rpc::*,
};
use nara::prelude::{App, RuntimeInstance};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

fn runtime() -> nara::ai::AiRuntime {
    use nara::ai::krisix::brain::{IndexRange, OwnedBrainSpec, ScopeDef};
    let brain = Arc::new(
        CompiledBrain::bind_owned(OwnedBrainSpec {
            num_channels: 1,
            root_scope: ScopeId(0),
            default_cadence_period: 1,
            scopes: Box::new([ScopeDef {
                id: ScopeId(0),
                parent: None,
                depth: 0,
                actions: IndexRange::new(0, 1),
                transitions: IndexRange::new(0, 0),
                unhandled_completion: UnhandledCompletionPolicy::Stay,
                failure_target: None,
            }]),
            scope_actions: Box::new([ActionId(0)]),
            actions: Box::new([ActionDef {
                id: ActionId(0),
                channel: ChannelId(0),
                priority: 1,
                resources: ResourceMask::NONE,
                targeted: false,
                aggregation: Aggregation::Product,
                weight: UtilityValue::ONE,
                hysteresis_multiplier: UtilityValue::ONE,
                hysteresis_additive: UtilityValue::ZERO,
                considerations: IndexRange::new(0, 0),
                min_commit_ticks: TickDelta(0),
                cooldown_ticks: TickDelta(0),
                max_duration_ticks: None,
                quota_bindings: QuotaBindings::NONE,
                cooldown_group: None,
                quota_lease_ticks: TickDelta(0),
                delivery: ActionDeliveryPolicy::Continuous,
            }]),
            considerations: Box::new([]),
            lut_table: Box::new([]),
            transitions: Box::new([]),
            slot_writes: Box::new([]),
            transient_slots: Box::new([]),
            persistent_slots: Box::new([]),
            group_slots: Box::new([]),
            num_cooldown_groups: 0,
            quota_pools: Box::new([]),
        })
        .unwrap(),
    );
    nara::ai::AiRuntime::new(brain.clone(), KernelConfig::for_brain(&brain, 8, 2), 1, 2).unwrap()
}

#[test]
fn root_facade_boots_ai_and_dev_observe_view_with_live_bounded_channels() {
    let mut app = App::new();
    app.add_plugin(DevRuntimeBindingsPlugin).unwrap();
    app.add_plugin(AiPlugin).unwrap();
    app.world_mut().unwrap().insert_resource(runtime());
    app.world_mut()
        .unwrap()
        .spawn(AiAgent::new(AgentId(9), PhaseSlot(0)));
    let mut rt = RuntimeInstance::start(app).unwrap();
    rt.drive(Duration::from_millis(40)).unwrap();
    let mut peer = DevChannelHost::bind().unwrap();
    let mut bootstrap = vec![];
    peer.write_bootstrap(&mut bootstrap).unwrap();
    let client = DevChannelClient::connect(peer.address(), bootstrap.as_slice()).unwrap();
    let mut host = DevRuntimeHost::new(DevLaunchMode::Headless, Some(client));
    let mut observe = |view, ai, budget| {
        let request = SessionRpcRequest::Observe(ObserveRequest {
            view,
            filter: ObserveFilter {
                ai,
                ..Default::default()
            },
            fence: None,
            max_bytes: Some(budget),
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        let frame = wire::encode_request(&request).unwrap();
        let seq = loop {
            host.poll_commands(&mut rt).unwrap();
            match peer.send_frame(frame.clone()) {
                Ok(seq) => break seq,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::yield_now(),
                Err(e) => panic!("{e}"),
            }
            assert!(Instant::now() < deadline);
        };
        loop {
            host.poll_commands(&mut rt).unwrap();
            while let Some(frame) = peer.try_recv().unwrap() {
                if frame.kind == DevFrameKind::Ack && frame.sequence == seq {
                    assert!(frame.payload.len() <= budget as usize);
                    let response = wire::decode_response(&frame).unwrap();
                    let SessionRpcResponse::Observe(response) = response else {
                        panic!("{response:?}")
                    };
                    assert_eq!(response.view, view);
                    return response.data;
                }
            }
            assert!(Instant::now() < deadline, "missing observe response");
            std::thread::yield_now();
        }
    };
    let status = observe(ObserveView::Status, None, 4096);
    assert!(
        status["views"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "ai")
    );
    use AiObserveMode::*;
    for (mode, name) in [
        (Summary, "summary"),
        (Decision, "decision"),
        (Spatial, "spatial"),
        (Htn, "htn"),
        (Crowd, "crowd"),
    ] {
        let data = observe(
            ObserveView::Ai,
            Some(AiObserveQuery {
                mode,
                agent_id: None,
                limit: Some(1),
            }),
            1024,
        );
        assert_eq!(data["status"], "live", "{data}");
        assert_eq!(data["mode"], name);
        assert_eq!(data["total_agents"], 1);
        assert!(data["tick"].as_u64().unwrap() > 0);
        assert_eq!(data["digest"].as_str().unwrap().len(), 64);
        let rows = data["items"].as_array().unwrap();
        assert!(rows.len() <= 1);
        match mode {
            Summary | Decision => {
                assert_eq!(rows[0]["agent_id"], 9);
                if mode == Decision {
                    assert_eq!(rows[0]["action_id"], 0);
                } else {
                    assert_eq!(rows[0]["decision"], true);
                }
            }
            Spatial | Htn | Crowd => assert!(rows.is_empty()),
        }
    }
}
