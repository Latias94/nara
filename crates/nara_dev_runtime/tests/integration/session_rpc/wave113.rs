use super::*;
use nara_dev_runtime::LifecycleTestHost;
use nara_ecs::Messages;
use nara_input::{
    InputConsumptionOwner, InputCorrelationLedger, InputDisposition, InputDispositionReason,
    InputEdge,
};
use serde_json::{Value, from_value, json};
use std::sync::Arc;

fn host() -> Session {
    let mut app = App::new();
    app.add_message::<InputEdge>().unwrap();
    app.insert_resource(LifecycleTestHost::default()).unwrap();
    Session::start(app)
}
fn input(kind: Value) -> TickInputEvent {
    from_value(json!({"kind":kind})).unwrap()
}
fn call(id: &str, args: Value) -> RunOp {
    RunOp::Action {
        action_id: id.into(),
        args: from_value(args).unwrap(),
    }
}
fn rejected(s: &mut Session, op: RunOp) -> String {
    let response = s.rpc(Request::Run(RunRequest {
        lease_id: s.lease,
        op,
    }));
    let Response::Error { code, .. } = response else {
        panic!("{response:?}")
    };
    code
}
fn immediate(s: &mut Session, events: Vec<Value>) -> RunResponse {
    let run = s.run(RunOp::Input {
        inputs: events.into_iter().map(input).collect(),
    });
    assert!(
        run.input_receipts
            .iter()
            .all(|r| r.accepted && !r.consumed_by_ui)
    );
    run
}
fn touch(kind: &str, incarnation: u64) -> Value {
    let mut v = json!({"kind":kind,"window":1,"device":22,"contact":0,"incarnation":incarnation});
    if kind != "touch_cancel" {
        v["x"] = json!(1);
        v["y"] = json!(2);
    }
    v
}
#[test]
fn synthetic_lifecycle_incarnations_and_logical_geometry() {
    let mut s = host();
    immediate(
        &mut s,
        vec![touch("touch_start", 1), touch("touch_move", 1)],
    );
    for (id, args) in [
        ("test.application_suspend", json!({})),
        ("test.application_resume", json!({"elapsed_ms":604800000})),
    ] {
        let r = s.run(call(id, args));
        assert!(r.action_receipts[0].ok);
        assert!(r.replay_records.is_empty());
    }
    assert_eq!(
        s.rt.resume_simulation_report().suspended_duration,
        Duration::from_millis(604_800_000)
    );
    immediate(&mut s, vec![touch("touch_start", 2)]);
    for kind in ["touch_end", "touch_cancel", "touch_move"] {
        assert_eq!(
            rejected(
                &mut s,
                RunOp::Input {
                    inputs: vec![input(touch(kind, 1))]
                }
            ),
            "invalid_synthetic_input"
        );
    }
    immediate(
        &mut s,
        vec![
            touch("touch_end", 2),
            touch("touch_start", 3),
            touch("touch_cancel", 3),
        ],
    );
    let metrics = json!({"kind":"viewport_metrics_changed","window":1,"metrics":{"physical_width":800,"physical_height":600,"scale_factor":2.0,"safe_area_px":[1,2,3,4],"visible_rect":[0,0,400,300],"keyboard_mode":"hidden"}});
    immediate(
        &mut s,
        vec![
            json!({"kind":"window_blur","window":1}),
            json!({"kind":"window_focus","window":1}),
            json!({"kind":"ime_begin","window":1,"composition":1}),
            metrics.clone(),
            metrics.clone(),
            json!({"kind":"ime_preedit","window":1,"composition":1,"text":"界","cursor":[0,3]}),
            json!({"kind":"ime_commit","window":1,"composition":1,"text":"界"}),
            json!({"kind":"ime_begin","window":1,"composition":2}),
            json!({"kind":"ime_cancel","window":1,"composition":2}),
            json!({"kind":"gamepad_connect","gamepad":12}),
            json!({"kind":"gamepad_button","gamepad":12,"button":"South","pressed":true}),
            json!({"kind":"gamepad_axis","gamepad":12,"axis":"LeftStickX","value":0.75}),
            json!({"kind":"gamepad_disconnect","gamepad":12}),
        ],
    );
    let v =
        s.rt.world()
            .resource::<nara_window::WindowViewportRegistry>()
            .get(nara_window::WindowId::PRIMARY)
            .unwrap();
    assert_eq!(v.geometry_revision, 1);
    assert_eq!(v.screen_rect().width(), 400.);
    let mut invalid = metrics;
    invalid["metrics"]["scale_factor"] = json!(0);
    rejected(
        &mut s,
        RunOp::Input {
            inputs: vec![input(invalid)],
        },
    );
    let hist = s.observe(
        ObserveView::Status,
        from_value(json!({"causal":{"domain":"lifecycle","mode":"history","since":1},"limit":3}))
            .unwrap(),
    );
    assert_eq!(
        hist.data["lifecycle"]["history"].as_array().unwrap().len(),
        3
    );
    assert!(hist.truncated);
}
#[test]
fn batch_preflight_and_fault_dispatch_are_not_shadowable() {
    let mut s = host();
    s.mutate(|w| {
        w.resource_mut::<DevRuntimeProviders>()
            .set_action_handler(Arc::new(|_, index, tick, id, _| {
                assert_eq!(id, "test.jump");
                ActionReceipt {
                    index,
                    tick,
                    action_id: id.into(),
                    ok: true,
                    error: None,
                    value: None,
                }
            }))
    });
    for (name, args) in [
        ("test.application_suspend", json!({})),
        ("test.device_lost", json!({"unexpected":0})),
        ("test.memory_pressure", json!({"level":"bogus"})),
        ("test.surface_lost", json!({"window":22})),
        ("test.application_resume", json!({"elapsed_ms":604800001})),
    ] {
        let op = RunOp::StepFixed {
            ticks: 2,
            inputs: vec![input(touch("touch_start", 1))],
            actions: vec![
                TickActionCall {
                    tick_offset: 0,
                    action_id: name.into(),
                    args: from_value(args).unwrap(),
                },
                TickActionCall {
                    tick_offset: 1,
                    action_id: "test.jump".into(),
                    args: Default::default(),
                },
            ],
        };
        rejected(&mut s, op);
        assert!(s.rt.pending_control().is_none());
        assert_eq!(s.rt.world().resource::<FixedTime>().tick(), 0);
        assert!(s.rt.world().resource::<Messages<InputEdge>>().is_empty());
    }
    immediate(&mut s, vec![touch("touch_start", 1)]);
    for (id, args) in [
        ("test.surface_lost", json!({"window":1})),
        ("test.device_lost", json!({})),
        ("test.audio_interrupted", json!({})),
        ("test.audio_resume", json!({})),
        ("test.memory_pressure", json!({"level":"critical"})),
    ] {
        let run = s.run(call(id, args));
        assert!(run.action_receipts[0].ok, "{run:?}");
        assert!(run.replay_records.is_empty());
        assert!(
            from_value::<ReplayActionRecord>(json!({"tick":1,"order":0,"action_id":id,"args":{}}))
                .is_err()
        );
    }
    let r = s.run(call("test.jump", json!({})));
    assert_eq!(r.replay_records[0].order, 0);
    assert_eq!(r.replay_records[0].action_id, "test.jump");
}
#[test]
fn bounded_synthetic_state_and_utf8_preflight() {
    let mut s = host();
    let mut h = LifecycleTestHost::default();
    for id in 2..=16 {
        assert!(h.add_window(id))
    }
    assert!(!h.add_window(17));
    let inputs = (0..17)
        .map(|id| input(json!({"kind":"gamepad_connect","gamepad":id})))
        .collect();
    rejected(&mut s, RunOp::Input { inputs });
    let inputs = (0..17)
        .map(|i| {
            let mut v = touch("touch_start", i);
            v["contact"] = json!(i);
            input(v)
        })
        .collect();
    rejected(&mut s, RunOp::Input { inputs });
    for text in ["x".repeat(4097), "界".to_owned()] {
        let inputs = vec![
            input(json!({"kind":"ime_begin","window":1,"composition":1})),
            input(
                json!({"kind":"ime_preedit","window":1,"composition":1,"text":text,"cursor":[0,1]}),
            ),
        ];
        rejected(&mut s, RunOp::Input { inputs });
    }
    assert!(s.rt.world().resource::<Messages<InputEdge>>().is_empty());
}
#[test]
fn applied_receipt_resolves_all_correlated_edges() {
    use nara_ecs::IntoScheduleConfigs;
    let mut app = App::new();
    app.add_plugin(nara_input::InputPlugin).unwrap();
    app.add_systems(
        nara_app::FrameIntent,
        (|mut ledger: nara_ecs::ResMut<InputCorrelationLedger>,
          links: nara_ecs::Res<nara_dev_runtime::providers::SyntheticInputCorrelations>| {
            let id = links.for_message(0).unwrap();
            assert_eq!(links.for_message(1), Some(id));
            assert_eq!(
                ledger
                    .records(id)
                    .filter(|r| r.reason == InputDispositionReason::Pending)
                    .count(),
                2
            );
            assert_eq!(
                ledger
                    .records(id)
                    .filter(|r| r.reason != InputDispositionReason::Pending
                        && r.contribution_id.is_none())
                    .count(),
                2
            );
            assert!(ledger.finalize(
                id,
                InputDisposition {
                    owner: InputConsumptionOwner::Ui,
                    reason: InputDispositionReason::Consumed
                }
            ));
        })
        .after(nara_input::InputSet::ResolveActions),
    )
    .unwrap();
    let mut s = Session::start(app);
    let event = input(json!({"kind":"key_down","code":"KeyA","text":"a"}));
    let r = s.run(RunOp::StepFixed {
        ticks: 1,
        inputs: vec![event],
        actions: vec![],
    });
    assert!(r.input_receipts[0].consumed_by_ui);
}

const SECRETS: [&str; 8] = [
    "password_113",
    "preedit_113",
    "commit_113",
    "clipboard_113",
    "key_113",
    "debug_113",
    "device_113",
    "path_113",
];
fn assert_private(v: &impl serde::Serialize) {
    let text = serde_json::to_string(v).unwrap();
    for secret in SECRETS {
        assert!(!text.contains(secret), "leaked {secret}");
    }
}
#[test]
fn causal_projection_precedes_event_receipt_and_response_storage() {
    use nara_dev_protocol::events::{EventChannel, EventLevel};
    let mut s = host();
    s.mutate(|w|{
        let mut p=w.resource_mut::<DevRuntimeProviders>();
        for domain in [CausalDomain::Audio,CausalDomain::Ui,CausalDomain::Input,CausalDomain::Lifecycle]{
            p.register_causal_view(domain,Arc::new(move |_,q,stamp|{
                if q.filter.causal.as_ref().unwrap().target_id==Some(8){return Err(SECRETS.join(" "))}
                let section=json!({"available":true,"password":SECRETS[0],"ime":{"preedit":SECRETS[1],"commit":SECRETS[2]},"clipboard":SECRETS[3],"key":SECRETS[4],"preview":SECRETS[5],"device":SECRETS[6],"path":SECRETS[7],"why":{"rect":[1,2,3,4],"generations":[4,5,6],"reason":12,"candidates":vec![json!({"rank":1,"node_id":200});80]},"history":vec![json!({"sequence":3});16]});
                let data=match domain{CausalDomain::Input=>json!({"input":section}),CausalDomain::Lifecycle=>json!({"lifecycle":section}),_=>section};
                Ok(ObserveResponse{stamp,view:q.view,total_items:80,truncated:false,data})
            }));
        }
        for view in [ObserveView::Ui,ObserveView::Audio,ObserveView::Perf]{
            p.register_observe_view(view,Arc::new(move |_,_,stamp|Ok(ObserveResponse{stamp,view,total_items:1,truncated:false,data:json!({"nodes":[{"key":SECRETS.join(" ")}],"players":[{"entity":SECRETS.join(" ")}],"debug":SECRETS})})));
        }
        p.add_event_drain(Arc::new(|_, _|vec![DevEventEnvelope{channel:EventChannel::Fret,level:EventLevel::Info,session_epoch:None,fixed_tick:None,frame_index:None,scene_revision:Some(SECRETS[7].into()),message:SECRETS.join(" "),code:Some(SECRETS[5].into()),data_json:Some(json!({"key":SECRETS,"count":3}).to_string())}].into()
));
        p.set_action_handler(Arc::new(|_,index,tick,_,_|ActionReceipt{index,tick,action_id:SECRETS[4].into(),ok:false,value:Some(json!({"debug":SECRETS})),error:Some(SECRETS.join(" "))}));
    });
    for (view, domain) in [
        (ObserveView::Ui, "ui"),
        (ObserveView::Audio, "audio"),
        (ObserveView::Status, "input"),
        (ObserveView::Status, "lifecycle"),
        (ObserveView::Perf, "lifecycle"),
        (ObserveView::Perf, "input"),
    ] {
        assert_private(&s.observe(view, Default::default()));
        for (target_id, max_bytes) in [(7, 640), (7, 128), (8, 640)] {
            let filter =
                from_value(json!({"causal":{"domain":domain,"mode":"why","target_id":target_id}}))
                    .unwrap();
            let reply = s.rpc(Request::Observe(ObserveRequest {
                view,
                filter,
                max_bytes: Some(max_bytes),
                fence: None,
            }));
            assert_private(&reply);
            if target_id == 8 {
                assert!(matches!(reply,Response::Error{code,..} if code=="observe_failed"));
                continue;
            }
            if max_bytes == 128 {
                assert!(matches!(reply,Response::Error{code,..} if code=="budget_too_small"));
                continue;
            }
            let Response::Observe(r) = reply else {
                panic!("{reply:?}")
            };
            assert!(r.truncated);
            assert_eq!(r.total_items, 80);
            let section = r.data.get(domain).unwrap_or(&r.data);
            assert_eq!(section["why"]["reason"], 12);
            assert_eq!(section["why"]["rect"], json!([1, 2, 3, 4]));
            assert_eq!(section["why"]["generations"], json!([4, 5, 6]));
        }
    }
    assert_private(&s.observe(ObserveView::Snapshot, Default::default()));
    assert_private(&immediate(
        &mut s,
        vec![
            json!({"kind":"text","text":SECRETS.join(" ")}),
            json!({"kind":"ime_begin","composition":1,"window":1}),
            json!({"kind":"ime_preedit","composition":1,"window":1,"text":SECRETS[1]}),
            json!({"kind":"ime_commit","composition":1,"window":1,"text":SECRETS[2]}),
        ],
    ));
    assert_private(&s.run(call("game.error", json!({}))));
    assert!(!s.events.is_empty());
    assert_private(&s.events);
}

#[test]
fn tagged_and_untagged_touches_cannot_alias_after_resume() {
    let mut s = host();
    let untagged = |kind| {
        let mut v = touch(kind, 0);
        v.as_object_mut().unwrap().remove("incarnation");
        v
    };
    immediate(&mut s, vec![untagged("touch_start")]);
    s.run(call("test.application_suspend", json!({})));
    s.run(call("test.application_resume", json!({"elapsed_ms":1})));
    rejected(
        &mut s,
        RunOp::Input {
            inputs: vec![input(untagged("touch_start"))],
        },
    );
    immediate(&mut s, vec![touch("touch_start", 1)]);
    rejected(
        &mut s,
        RunOp::Input {
            inputs: vec![input(untagged("touch_cancel"))],
        },
    );
    immediate(&mut s, vec![touch("touch_cancel", 1)]);
}

#[test]
fn scheduled_faults_do_not_consume_gameplay_order() {
    let mut s = host();
    s.mutate(|w| {
        w.resource_mut::<DevRuntimeProviders>()
            .set_action_handler(Arc::new(|_, index, tick, id, _| {
                assert_eq!(id, "test.jump");
                ActionReceipt {
                    index,
                    tick,
                    action_id: id.into(),
                    ok: true,
                    error: None,
                    value: None,
                }
            }))
    });
    let actions = [
        "test.jump",
        "test.audio_interrupted",
        "test.audio_resume",
        "test.jump",
    ]
    .map(|id| TickActionCall {
        action_id: id.into(),
        tick_offset: 0,
        args: Default::default(),
    });
    let r = s.run(RunOp::StepUntil {
        max_ticks: 2,
        condition: StepUntilCondition::FixedTick { target: 1 },
        inputs: vec![],
        actions: actions.to_vec(),
    });
    assert_eq!(r.action_receipts.len(), 4);
    assert_eq!(
        r.replay_records
            .iter()
            .map(|a| (a.action_id.as_str(), a.order))
            .collect::<Vec<_>>(),
        [("test.jump", 0), ("test.jump", 1)]
    );
}

#[test]
fn typed_outer_world_snapshots_use_the_live_projection() {
    let mut app = App::new();
    app.insert_resource(nara_dev_runtime::providers::ObservedCausality {
        input: Some((
            nara_input::InputCausalSnapshot {
                available: true,
                binding_revision: nara_input::BindingRevision(17),
                ..Default::default()
            },
            None,
        )),
        #[cfg(feature = "audio")]
        audio: Some((
            nara_audio::AudioCausalSnapshot {
                available: true,
                ..Default::default()
            },
            None,
        )),
        #[cfg(feature = "ui-inspect")]
        ui: Some((
            nara_ui::UiCausalSnapshot {
                available: true,
                ..Default::default()
            },
            None,
        )),
    })
    .unwrap();
    let mut s = Session::start(app);
    let summary =
        |domain| from_value(json!({"causal":{"domain":domain,"mode":"summary"}})).unwrap();
    assert_eq!(
        s.observe(ObserveView::Perf, summary("input")).data["input"]["binding_revision"],
        17
    );
    #[cfg(feature = "audio")]
    assert_eq!(
        s.observe(ObserveView::Audio, summary("audio")).data["realtime"]["command_capacity"],
        512
    );
    #[cfg(feature = "ui-inspect")]
    assert_eq!(
        s.observe(ObserveView::Ui, summary("ui")).data["ime"]["enabled"],
        false
    );
}

#[test]
fn lifecycle_provider_tracks_live_resources_when_a_test_host_attaches() {
    use nara_window::*;
    let mut s = Session::start(App::new());
    let read = |s: &mut Session| {
        s.observe(
            ObserveView::Status,
            from_value(json!({"causal":{"domain":"lifecycle","mode":"summary"}})).unwrap(),
        )
        .data["lifecycle"]
            .clone()
    };
    assert_eq!(read(&mut s)["available"], false);
    s.mutate(|w| {
        let id = WindowId::new(7);
        w.insert_resource(PrimaryWindowId(id));
        w.init_resource::<LifecycleStateMachine>();

        w.get_resource_or_init::<WindowViewportRegistry>()
            .publish(
                id,
                WindowViewportMetrics::from_resolution(WindowResolution::new(800, 600), 0).unwrap(),
            )
            .unwrap();
    });
    s.rt.suspend_simulation().unwrap();
    s.rt.resume_simulation(Duration::from_millis(321)).unwrap();
    let live = read(&mut s);
    assert_eq!(live["available"], true);
    assert_eq!(live["application"], ApplicationPhase::Starting as u8);
    assert_eq!(live["window"], 7);
    assert!(live["surface"].is_null());
    assert_eq!(live["elapsed_ms"], 321);
    assert_eq!(live["geometry_revision"], 1);
    assert_eq!(live["visible_rect"], json!([0., 0., 800., 600.]));
    struct Headless;
    impl LifecycleEffectSink for Headless {
        fn emit(&mut self, _: LifecycleEffect) -> Result<(), LifecycleError> {
            Ok(())
        }
    }
    s.mutate(|w| {
        let mut machine = w.resource_mut::<LifecycleStateMachine>();
        let generation = WindowGeneration::new(std::num::NonZeroU64::MIN);
        for (sequence, event) in [
            (
                1,
                LifecycleEvent::WindowCreated {
                    window: WindowId::new(7),
                    generation,
                },
            ),
            (2, LifecycleEvent::ApplicationSuspended),
        ] {
            machine
                .apply(
                    LifecycleEnvelope {
                        sequence,
                        observed_ms: 0,
                        window_generation: Some(generation),
                        event,
                    },
                    &mut Headless,
                )
                .unwrap();
        }
    });
    let live = read(&mut s);
    assert_eq!(live["application"], ApplicationPhase::Suspended as u8);
    assert_eq!(live["generations"][0], 1);
    let history = s.observe(
        ObserveView::Status,
        from_value(json!({"causal":{"domain":"lifecycle","mode":"history","window":7}})).unwrap(),
    );
    assert_eq!(history.data["lifecycle"]["history"][1]["sequence"], 2);
    s.mutate(|w| w.insert_resource(LifecycleTestHost::default()));
    let logical = read(&mut s);
    assert_eq!(logical["application"], ApplicationPhase::Suspended as u8);
    assert_eq!(logical["generations"], live["generations"]);
    assert_eq!(logical["window"], 7);
    assert_eq!(logical["elapsed_ms"], 0);
}

#[test]
fn plugin_inputs_faults_and_observations_use_one_sequence() {
    use nara_window::*;
    let mut app = App::new();
    app.add_message::<InputEdge>().unwrap();
    app.add_plugin(WindowPlugin::default()).unwrap();
    let mut session = Session::start(app);
    session.mutate(|world| {
        let window_id = WindowId::PRIMARY;
        push_window_event(world, WindowEvent::Created { window_id });
        push_window_event(
            world,
            WindowEvent::Resized {
                window_id,
                resolution: WindowResolution::new(725, 408),
            },
        );
        push_window_event(
            world,
            WindowEvent::Focused {
                window_id,
                focused: true,
            },
        );
        push_memory_warning(world, MemoryPressureLevel::Warning).unwrap();
        let machine = world.resource::<LifecycleStateMachine>();
        machine
            .record(LifecycleEvent::DeviceAvailable {
                epoch: std::num::NonZeroU64::new(97).unwrap(),
            })
            .unwrap();
        world.insert_resource(LifecycleTestHost::default());
    });
    let before = session
        .rt
        .world()
        .resource::<LifecycleStateMachine>()
        .sequence();
    immediate(&mut session, vec![json!({"kind":"window_blur","window":1})]);
    let run = session.run(call("test.device_lost", json!({})));
    let m = session.rt.world().resource::<LifecycleStateMachine>();
    assert_eq!(m.gpu().phase, RecoveryPhase::WaitingForRetirement);
    assert_eq!(m.sequence(), before + 2);
    assert_eq!(
        run.action_receipts[0].value.as_ref().unwrap()["transition_seq"],
        m.sequence()
    );
    assert!(!m.window(WindowId::PRIMARY).unwrap().focused);
    let result = session.observe(
        ObserveView::Status,
        from_value(json!({"causal":{"domain":"lifecycle","mode":"history","since":before}}))
            .unwrap(),
    );
    let data = &result.data["lifecycle"];
    assert_eq!(data["generations"][3], 97);
    assert_eq!(
        data["history"][0]["kind"],
        LifecycleTransitionKind::Focus as u8
    );
    assert_eq!(
        data["history"][1]["kind"],
        LifecycleTransitionKind::Device as u8
    );
    assert_private(&result);
}

fn viewport_event() -> Value {
    json!({"kind":"viewport_metrics_changed","window":1,"metrics":{"physical_width":800,"physical_height":600,"scale_factor":2.0,"safe_area_px":[1,2,3,4],"visible_rect":[0,0,400,300],"keyboard_mode":"hidden"}})
}
fn queued(s: &Session) -> Vec<nara_input::InputEdgeKind> {
    let m = s.rt.world().resource::<Messages<InputEdge>>();
    m.get_cursor().read(m).map(|e| e.kind.clone()).collect()
}
#[test]
fn changed_viewport_revokes_contacts_in_preflight_but_duplicates_do_not() {
    let mut s = host();
    let inputs = [
        touch("touch_start", 1),
        viewport_event(),
        touch("touch_move", 1),
    ]
    .map(input)
    .to_vec();
    assert_eq!(
        rejected(&mut s, RunOp::Input { inputs }),
        "invalid_synthetic_input"
    );
    assert!(queued(&s).is_empty());
    immediate(
        &mut s,
        vec![
            viewport_event(),
            touch("touch_start", 1),
            viewport_event(),
            touch("touch_move", 1),
        ],
    );
}
#[test]
fn native_contacts_and_reconnected_controllers_have_distinct_physical_ids() {
    use nara_input::{GamepadInputKind as Pad, InputEdgeKind as Edge};
    let mut s = host();
    let mut native = nara_window::WindowInputLifecycle::new(nara_window::WindowId::PRIMARY);
    native.set_focused(true);
    let token = native.begin_touch(0).unwrap();
    let connect = json!({"kind":"gamepad_connect","gamepad":42});
    let button = json!({"kind":"gamepad_button","gamepad":42,"button":"South","pressed":true});
    immediate(
        &mut s,
        vec![
            touch("touch_start", 1),
            touch("touch_move", 1),
            touch("touch_end", 1),
            connect.clone(),
            button.clone(),
            json!({"kind":"gamepad_disconnect","gamepad":42}),
            connect,
            button,
        ],
    );
    let edges = queued(&s);
    let Edge::Touch { id, .. } = edges[0] else {
        panic!()
    };
    assert_ne!(token.generation.get(), id);
    assert!(
        edges[..3]
            .iter()
            .all(|e| matches!(e,Edge::Touch{id:other,..} if *other==id))
    );
    let Edge::Gamepad {
        gamepad: first,
        kind: Pad::Connected,
    } = edges[3]
    else {
        panic!()
    };
    let Edge::Gamepad {
        gamepad: second,
        kind: Pad::Connected,
    } = edges[6]
    else {
        panic!()
    };
    assert!(second > first);
    for (edge, expected) in edges[3..].iter().zip([first, first, first, second, second]) {
        assert!(matches!(edge,Edge::Gamepad{gamepad,..} if *gamepad==expected));
    }
}
#[test]
fn release_cancels_projected_inputs_and_discards_only_lease_owned_pending_edges() {
    use nara_input::{
        ButtonTransitionPhase as Phase, GamepadInputKind as Pad, ImeEventKind,
        InputEdgeKind as Edge, TouchPhase,
    };
    let mut app = App::new();
    app.add_plugin(nara_input::InputPlugin).unwrap();
    app.insert_resource(LifecycleTestHost::default()).unwrap();
    let mut s = Session::start(app);
    let connect = json!({"kind":"gamepad_connect","gamepad":3});
    let inputs = [
        touch("touch_start", 1),
        json!({"kind":"ime_begin","composition":1,"window":1}),
        connect.clone(),
        json!({"kind":"gamepad_button","gamepad":3,"button":"South","pressed":true}),
        json!({"kind":"key_down","code":"KeyW"}),
    ]
    .map(input)
    .to_vec();
    let r = s.run(RunOp::StepFixed {
        ticks: 1,
        inputs,
        actions: vec![],
    });
    assert!(r.input_receipts.iter().all(|r| r.accepted));
    s.mutate(|w| {
        w.write_message(InputEdge::primary(Edge::Text("native".into())));
    });
    immediate(
        &mut s,
        vec![
            touch("touch_end", 1),
            json!({"kind":"text","text":"discard"}),
        ],
    );
    assert!(matches!(
        s.control(Command::ReleaseLease { lease_id: s.lease }),
        Event::LeaseRevoked { .. }
    ));
    let edges = queued(&s);
    assert!(edges.contains(&Edge::Text("native".into())));
    assert!(!edges.contains(&Edge::Text("discard".into())));
    assert!(edges.iter().any(|e| matches!(
        e,
        Edge::Touch {
            phase: TouchPhase::Cancelled,
            ..
        }
    )));
    assert!(edges.contains(&Edge::Ime(ImeEventKind::Disabled)));
    assert!(edges.iter().any(|e| matches!(
        e,
        Edge::Gamepad {
            kind: Pad::Button {
                phase: Phase::Released,
                ..
            },
            ..
        }
    )));
    assert!(edges.iter().any(|e| matches!(
        e,
        Edge::Gamepad {
            kind: Pad::Disconnected,
            ..
        }
    )));
    let Event::LeaseGranted { lease_id } = s.control(Command::AcquireLease {
        client_id: "second".into(),
    }) else {
        panic!()
    };
    s.lease = lease_id;
    for stale in [
        touch("touch_start", 1),
        touch("touch_move", 1),
        json!({"kind":"ime_begin","composition":1,"window":1}),
    ] {
        rejected(
            &mut s,
            RunOp::Input {
                inputs: vec![input(stale)],
            },
        );
    }
    immediate(
        &mut s,
        vec![
            touch("touch_start", 2),
            json!({"kind":"ime_begin","composition":2,"window":1}),
            connect,
        ],
    );
    s.run(step(1));
    assert!(
        !s.rt
            .world()
            .resource::<nara_input::ButtonInput<nara_input::KeyCode>>()
            .pressed(nara_input::KeyCode::KeyW)
    );
}
#[test]
fn rejected_handler_does_not_commit_or_dispatch_dependent_samples() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    for (start, dependent) in [
        (
            json!({"kind":"gamepad_connect","gamepad":1}),
            json!({"kind":"gamepad_disconnect","gamepad":1}),
        ),
        (touch("touch_start", 1), touch("touch_move", 1)),
    ] {
        let mut s = host();
        let count = Arc::new(AtomicUsize::default());
        let calls = count.clone();
        s.mutate(|w| {
            w.resource_mut::<DevRuntimeProviders>()
                .set_input_handler(Arc::new(move |_, index, tick, _| InputReceipt {
                    index,
                    tick,
                    accepted: calls.fetch_add(1, Ordering::Relaxed) > 0,
                    consumed_by_ui: false,
                    detail: None,
                }))
        });
        let r = s.run(RunOp::Input {
            inputs: vec![input(start.clone()), input(dependent.clone())],
        });
        assert!(r.input_receipts.iter().all(|r| !r.accepted));
        assert_eq!(count.load(Ordering::Relaxed), 1);
        immediate(&mut s, vec![start, dependent]);
    }
}
#[test]
fn projected_rejections_are_visible_on_the_final_receipt() {
    let mut app = App::new();
    app.add_plugin(nara_input::InputPlugin).unwrap();
    let mut s = Session::start(app);
    let inputs = [
        json!({"kind":"key_up","code":"KeyW"}),
        json!({"kind":"window_blur","window":1}),
        json!({"kind":"key_down","code":"KeyA","text":"a"}),
    ]
    .map(input)
    .to_vec();
    let r = s.run(RunOp::StepFixed {
        ticks: 1,
        inputs,
        actions: vec![],
    });
    assert!(r.input_receipts[1].accepted);
    for i in [0, 2] {
        assert!(!r.input_receipts[i].accepted, "{r:?}");
        assert_eq!(
            r.input_receipts[i].detail.as_deref(),
            Some("physical_input_rejected")
        );
    }
}
#[test]
fn ime_revalidates_the_client_between_ticks_and_between_requests() {
    use nara_window::{Window, WindowImeClient, WindowImeState};
    for same_batch in [false, true] {
        let mut s = host();
        s.mutate(|w| {
            w.spawn((
                Window::default(),
                WindowImeClient::allocate(),
                WindowImeState {
                    enabled: true,
                    ..Default::default()
                },
            ));
            w.resource_mut::<DevRuntimeProviders>()
                .set_action_handler(Arc::new(|w, index, tick, id, _| {
                    *w.query::<&mut WindowImeClient>().single_mut(w).unwrap() =
                        WindowImeClient::allocate();
                    ActionReceipt {
                        index,
                        tick,
                        action_id: id.into(),
                        ok: true,
                        value: None,
                        error: None,
                    }
                }));
        });
        let begin = input(json!({"kind":"ime_begin","composition":1,"window":1}));
        let mut commit =
            input(json!({"kind":"ime_commit","composition":1,"window":1,"text":"old"}));
        let mut inputs = vec![begin];
        if same_batch {
            commit.tick_offset = 1;
            inputs.push(commit.clone());
        }
        let r = s.run(RunOp::StepFixed {
            ticks: 2,
            inputs,
            actions: vec![TickActionCall {
                tick_offset: 0,
                action_id: "switch_client".into(),
                args: Default::default(),
            }],
        });
        assert!(r.input_receipts[0].accepted);
        if same_batch {
            assert!(!r.input_receipts[1].accepted);
        } else {
            rejected(
                &mut s,
                RunOp::Input {
                    inputs: vec![commit],
                },
            );
        }
        immediate(
            &mut s,
            vec![json!({"kind":"ime_begin","composition":2,"window":1})],
        );
    }
}
#[test]
fn replay_rejects_a_bad_second_delta_before_advancing() {
    let mut app = App::new();
    app.add_plugin(nara_input::InputPlugin).unwrap();
    let mut s = Session::start(app);
    s.mutate(|w| {
        w.resource_mut::<DevRuntimeProviders>()
            .set_replay_observer(|_| Ok(([0; 32], vec![])))
    });
    let timestep = s.rt.world().resource::<FixedTime>().timestep();
    let actions=[timestep,timestep+Duration::from_nanos(1)].into_iter().enumerate().map(|(i,delta)|TickActionCall{
        tick_offset:i as u32,action_id:"nara.replay.fixed.v1".into(),args:from_value(json!({"tick":i+1,"delta":delta,"held":[],"continuous":[],"host_frame":false,"clear_buffer":false,"edges":[],"progress":[],"discard":[],"continuation":false,"strict":false})).unwrap()
    }).collect();
    assert_eq!(
        rejected(
            &mut s,
            RunOp::StepFixed {
                ticks: 2,
                inputs: vec![],
                actions
            }
        ),
        "replay_failed"
    );
    assert_eq!(s.rt.world().resource::<FixedTime>().tick(), 0);
    assert!(
        !s.rt
            .world()
            .contains_resource::<nara_input::FixedInputOverride>()
    );
}

fn pending_host_frame() -> (Session, u64) {
    start_host_frame(App::new())
}
fn start_host_frame(mut app: App) -> (Session, u64) {
    app.add_plugin(nara_input::InputPlugin).unwrap();
    let mut s = Session::start(app);
    s.mutate(|w| {
        w.resource_mut::<FixedTime>()
            .set_max_steps_per_frame(1)
            .unwrap();
        w.resource_mut::<DevRuntimeProviders>()
            .set_replay_observer(|_| Ok(([0; 32], vec![])))
    });
    let delta = s.rt.world().resource::<FixedTime>().timestep();
    let actions = (0..2)
        .map(|tick_offset| {
            let args=json!({
                "tick":tick_offset+1,"delta":delta,"held":[],"continuous":[],"host_frame":true,
                "clear_buffer":false,"edges":[],"progress":[],"discard":[],"continuation":false,"strict":false
            });
            TickActionCall {tick_offset,action_id:"nara.replay.fixed.v1".into(),args:from_value(args).unwrap()}
        })
        .collect();
    let op = RunOp::StepFixed {
        ticks: 2,
        inputs: vec![],
        actions,
    };
    let seq = s.send(
        wire::encode_request(&Request::Run(RunRequest {
            lease_id: s.lease,
            op,
        }))
        .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while s.rt.pending_control().is_none() {
        s.host.poll_commands(&mut s.rt).unwrap();
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    assert_eq!(
        s.rt.world().resource::<FixedTime>().max_steps_per_frame(),
        2
    );
    (s, seq)
}
#[test]
fn failed_observer_stops_the_remaining_host_frame_ticks() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    for unwind in [true, false] {
        let mut app = App::new();
        let ticks = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&ticks);
        app.add_systems(nara_app::CoreStage::FixedUpdate, move || {
            count.fetch_add(1, Ordering::Relaxed);
        })
        .unwrap();
        let (mut s, seq) = start_host_frame(app);
        s.mutate(|w| {
            w.resource_mut::<DevRuntimeProviders>()
                .set_replay_observer(if unwind {
                    |_| panic!("replay observer failed")
                } else {
                    |_| Err("replay observer failed".into())
                });
        });
        for _ in 0..2 {
            s.rt.drive_elapsed(Duration::from_millis(16)).unwrap();
            s.host.poll_commands(&mut s.rt).unwrap();
        }
        let response = wire::decode_response(&s.receive(seq)).unwrap();
        assert!(
            matches!(response, Response::Error { ref code, .. } if code == "replay_failed"),
            "{response:?}"
        );
        let world = s.rt.world();
        assert_eq!(world.resource::<FixedTime>().tick(), 1);
        assert_eq!(world.resource::<FixedTime>().max_steps_per_frame(), 1);
        assert_eq!(ticks.load(Ordering::Relaxed), 1);
        assert!(!world.contains_resource::<nara_input::FixedInputOverride>());
        assert!(!s.host.stepping_fixed());
        let status = s.observe(ObserveView::Status, Default::default());
        assert_eq!(status.stamp.fixed_tick, 1);
        assert!(status.stamp.paused);
    }
}
#[test]
fn polling_before_resume_preserves_host_frame() {
    let (mut s, seq) = pending_host_frame();
    s.host.poll_commands(&mut s.rt).unwrap();
    assert!(
        s.rt.world()
            .contains_resource::<nara_input::FixedInputOverride>()
    );
    assert_eq!(s.rt.world().resource::<FixedTime>().tick(), 0);
    assert!(s.host.stepping_fixed());
    s.rt.drive_elapsed(Duration::from_millis(16)).unwrap();
    s.host.poll_commands(&mut s.rt).unwrap();
    assert_eq!(s.rt.world().resource::<FixedTime>().tick(), 0);
    assert!(s.host.stepping_fixed());
    s.rt.drive_elapsed(Duration::from_millis(16)).unwrap();
    s.host.poll_commands(&mut s.rt).unwrap();
    if s.host.stepping_fixed() {
        s.rt.drive(Duration::ZERO).unwrap();
    }
    let response = wire::decode_response(&s.receive(seq)).unwrap();
    let Response::Run(run) = response else {
        panic!("host frame was rejected: {response:?}")
    };
    assert_eq!(run.ticks_executed, 2);
    assert_eq!(run.action_receipts.len(), 2);
    assert_eq!(run.stamp.fixed_tick, 2);
    assert!(run.stamp.paused);
    assert_eq!(
        s.rt.world().resource::<FixedTime>().max_steps_per_frame(),
        1
    );
}
#[test]
fn disconnect_restores_host_frame_clock_and_input() {
    let (mut s, _) = pending_host_frame();
    drop(s.peer);
    let deadline = Instant::now() + Duration::from_secs(5);
    while s.host.mutation_lease().is_some() {
        s.host.poll_commands(&mut s.rt).unwrap();
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    assert!(
        !s.rt
            .world()
            .contains_resource::<nara_input::FixedInputOverride>()
    );
    assert_eq!(
        s.rt.world().resource::<FixedTime>().max_steps_per_frame(),
        1
    );
    assert_eq!(
        s.rt.world().resource::<RuntimeTimeSettings>().time_scale(),
        1.
    );
}

#[test]
fn checkpoint_rewinds_action_order_and_retains_label() {
    let mut app = App::new();
    app.register_fixed_checkpoint::<Score>().unwrap();
    let mut s = Session::start(app);
    s.mutate(|w| {
        w.resource_mut::<DevRuntimeProviders>()
            .set_action_handler(Arc::new(|_, index, tick, id, _| ActionReceipt {
                index,
                tick,
                action_id: id.into(),
                ok: true,
                value: None,
                error: None,
            }))
    });
    let jump = || RunOp::Action {
        action_id: "test.jump".into(),
        args: Default::default(),
    };
    assert_eq!(s.run(jump()).replay_records[0].order, 0);
    assert_eq!(
        s.checkpoint(CheckpointOp::Capture {
            label: Some(" ".into())
        })
        .status,
        CheckpointOutcomeStatus::Rejected
    );
    let checkpoint_id = s
        .checkpoint(CheckpointOp::Capture {
            label: Some("before jump".into()),
        })
        .checkpoint_id
        .unwrap();
    assert_eq!(s.host.checkpoint_label(checkpoint_id), Some("before jump"));
    let expected = s.run(jump()).replay_records;
    assert_eq!(expected[0].order, 1);
    assert_eq!(
        s.checkpoint(CheckpointOp::Rollback { checkpoint_id })
            .status,
        CheckpointOutcomeStatus::Restored
    );
    assert_eq!(s.run(jump()).replay_records, expected);
}
#[test]
fn large_action_values_cannot_displace_committed_receipts() {
    let mut s = host();
    s.mutate(|w| {
        w.resource_mut::<DevRuntimeProviders>()
            .set_action_handler(Arc::new(|_, _, _, _, _| ActionReceipt {
                index: usize::MAX,
                tick: u64::MAX,
                action_id: "untrusted".into(),
                ok: true,
                value: Some(json!({"voice":vec![123456789;16384]})),
                error: None,
            }))
    });
    let r = s.run(RunOp::StepFixed {
        ticks: 1,
        inputs: vec![],
        actions: (0..8)
            .map(|_| TickActionCall {
                action_id: "test.jump".into(),
                tick_offset: 0,
                args: Default::default(),
            })
            .collect(),
    });
    assert!(r.action_receipts[0].value.is_some());
    assert!(r.action_receipts.last().unwrap().value.is_none());
    assert_eq!(r.action_receipts.len(), 8);
    assert_eq!(r.replay_records.len(), 8);
    for (i, receipt) in r.action_receipts.iter().enumerate() {
        assert!(receipt.ok);
        assert_eq!(receipt.index, i);
        assert_eq!(receipt.tick, 0);
        assert_eq!(receipt.action_id, "test.jump");
        assert_eq!(r.replay_records[i].order, i as u32);
    }
}

#[test]
fn pause_cancels_queued_host_frame_before_drive() {
    let (mut s, _) = pending_host_frame();
    let seq = s
        .peer
        .send_frame(
            DevControlRequest {
                command: Command::Pause,
                lease_id: Some(s.lease),
            }
            .into_frame(),
        )
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while s.rt.pending_control().is_some() {
        s.host.poll_commands(&mut s.rt).unwrap();
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    assert_eq!(Event::from_frame(&s.receive(seq)).unwrap(), Event::Paused);
    for _ in 0..3 {
        s.rt.drive(Duration::from_millis(50)).unwrap();
        assert!(
            s.rt.world()
                .resource::<RuntimeTimeSettings>()
                .explicit_paused()
        );
        assert_eq!(s.rt.world().resource::<FixedTime>().tick(), 0);
    }
}
#[test]
fn shutdown_retries_failed_cleanup_before_host_drop() {
    let (mut s, _) = pending_host_frame();
    let clock = *s.rt.world().resource::<FixedTime>();
    s.mutate(|w| {
        w.remove_resource::<FixedTime>();
    });
    assert!(s.host.shutdown(&mut s.rt).is_err());
    assert!(s.rt.pending_control().is_none());
    s.mutate(|w| {
        w.insert_resource(clock);
    });
    s.host.shutdown(&mut s.rt).unwrap();
    drop(s.host);
    s.rt.drive(Duration::from_millis(50)).unwrap();
    assert_eq!(
        s.rt.world().resource::<FixedTime>().max_steps_per_frame(),
        1
    );
    assert_eq!(
        s.rt.world().resource::<RuntimeTimeSettings>().time_scale(),
        1.
    );
    assert!(
        !s.rt
            .world()
            .contains_resource::<nara_input::FixedInputOverride>()
    );
}
#[test]
fn unsupported_bridge_releases_shared_credit() {
    use nara_dev_protocol::dev_channel::{DevFrameEncoding, TOPIC_BRIDGE};
    let mut s = Session::start(App::new());
    for _ in 0..20 {
        let seq = s.send(DevChannelFrame::request(
            TOPIC_BRIDGE,
            DevFrameEncoding::Json,
            vec![],
        ));
        let ack = s.receive(seq);
        assert_eq!(ack.topic, TOPIC_BRIDGE);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&ack.payload).unwrap()["error"],
            "unsupported_topic"
        );
    }
    s.observe(ObserveView::Status, Default::default());
}

#[test]
fn exit_poll_with_pending_host_frame_restores_runtime() {
    let (mut s, _) = pending_host_frame();
    s.mutate(|w| w.resource_mut::<nara_app::AppExitRequests>().request_exit());
    s.host.poll_commands(&mut s.rt).unwrap();
    assert!(s.rt.pending_control().is_none());
    assert!(!s.host.stepping_fixed());
    assert_eq!(
        s.rt.world().resource::<FixedTime>().max_steps_per_frame(),
        1
    );
    assert!(
        !s.rt
            .world()
            .contains_resource::<nara_input::FixedInputOverride>()
    );
}

#[test]
fn retirement_without_a_final_host_poll_cleans_replay() {
    let (mut s, _) = pending_host_frame();
    drop(s.host);
    assert!(matches!(
        s.rt.request_control(nara_app::RuntimeControl::Stop),
        nara_app::RuntimeControlRequestResult::Accepted(_)
    ));
    let deadline = Instant::now() + Duration::from_secs(5);
    while s.rt.state() != nara_app::RuntimeState::Stopped {
        s.rt.drive(Duration::ZERO).unwrap();
        assert!(Instant::now() < deadline);
    }
    assert!(
        !s.rt
            .world()
            .contains_resource::<nara_input::FixedInputOverride>()
    );
    assert_eq!(
        s.rt.world().resource::<FixedTime>().max_steps_per_frame(),
        1
    );
    assert_eq!(
        s.rt.world().resource::<RuntimeTimeSettings>().time_scale(),
        1.
    );
}
