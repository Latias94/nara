use super::*;
use nara_core::Vec3;
use nara_physics3d::{Collider3d, Physics3dPlugin, RigidBody3d};
use nara_reflect::{
    ActionDescriptor, ComponentRegistryPlugin, ComponentValue, RegisterRuntimeAccess,
    RegisterRuntimeAction, RuntimeActionId, RuntimeComponentPermissions, Schema,
};
use nara_render_data::Camera;
use nara_scene::{Name, spatial::Transform};
use serde_json::json;
#[test]
fn subsystem_views_waiting_sprite_and_budget() {
    let mut app = App::new();
    let w = app.world_mut().unwrap();
    w.insert_resource(nara_audio::AudioMixer::mock().unwrap());
    w.spawn(nara_audio::AudioPlayer::new(
        nara_asset::allocate_anonymous_handle().unwrap(),
    ));
    let handle = nara_asset::allocate_anonymous_handle().unwrap();
    w.spawn((
        Name::new("sprite"),
        nara_sprite_anim::SpriteAnimator::new(handle, "missing"),
    ));
    w.spawn((
        Name::new("cam"),
        Camera::pbr_3d(),
        Transform::from_translation(Vec3::Z * 10.),
    ));
    w.spawn((Name::new("hero"), Transform::default()));
    for i in 0..100 {
        w.spawn(Name::new(format!("row-{i}")));
    }
    let mut s = Session::start(app);
    for view in [
        ObserveView::Snapshot,
        ObserveView::Components,
        ObserveView::Camera,
        ObserveView::Ui,
        ObserveView::Audio,
        ObserveView::Physics,
        ObserveView::Materials,
        ObserveView::Pick,
        ObserveView::Perf,
    ] {
        let r = s.observe(view, Default::default());
        assert_eq!(r.view, view);
        assert!(!r.data.is_null())
    }
    let audio = s.observe(ObserveView::Audio, Default::default());
    assert_eq!(audio.data["players"][0]["state"], "Idle");
    let r = s.observe(ObserveView::Animation, Default::default());
    assert_eq!(r.data["items"][0]["state"], "WaitingForClip");
    let already_selected = s.run(until(StepUntilCondition::AnimationState {
        entity: "sprite".into(),
        clip: Some("missing".into()),
        playing: None,
    }));
    assert_eq!(
        (
            already_selected.ticks_executed,
            already_selected.condition_met
        ),
        (0, Some(true))
    );
    let r = s.observe(
        ObserveView::Why,
        ObserveFilter {
            why_targets: vec!["hero".into()],
            ..Default::default()
        },
    );
    assert_eq!(r.data["items"][0]["visible"], true);
    let r = s.rpc(Request::Observe(ObserveRequest {
        view: ObserveView::Entities,
        filter: Default::default(),
        max_bytes: Some(512),
        fence: None,
    }));
    assert!(wire::encode_response(1, &r).unwrap().payload.len() <= 512);
    assert!(matches!(r,Response::Observe(r) if r.truncated && r.total_items>=100));
}
#[test]
fn scheduled_inputs_actions_and_reflected_conditions() {
    let mut app = App::new();
    app.add_plugin(ComponentRegistryPlugin).unwrap();
    app.add_message::<nara_input::InputEdge>().unwrap();
    app.register_runtime_access::<Transform>(RuntimeComponentPermissions::read_write())
        .unwrap();
    let hero = app
        .world_mut()
        .unwrap()
        .spawn((Name::new("hero"), Transform::default()))
        .id();
    app.register_runtime_action(
        ActionDescriptor {
            id: RuntimeActionId::new("game.advance").unwrap(),
            doc: String::new(),
            params: vec![],
            side_effects: true,
        },
        move |w, _| {
            w.get_mut::<Transform>(hero).unwrap().translation.x += 1.;
            Ok(ComponentValue::U64(w.resource::<FixedTime>().tick()))
        },
    )
    .unwrap();
    let mut s = Session::start(app);
    let action = |tick_offset| TickActionCall {
        tick_offset,
        action_id: "game.advance".into(),
        args: Default::default(),
    };
    let r = s.run(RunOp::StepFixed {
        ticks: 30,
        inputs: vec![
            TickInputEvent {
                tick_offset: 2,
                seat: 0,
                kind: SyntheticInputKind::KeyDown {
                    code: "KeyA".into(),
                    text: None,
                },
            },
            TickInputEvent {
                tick_offset: 29,
                seat: 0,
                kind: SyntheticInputKind::KeyUp {
                    code: "KeyA".into(),
                },
            },
        ],
        actions: vec![action(20), action(4), action(4)],
    });
    assert_eq!(r.ticks_executed, 30);
    assert_eq!(r.stamp.fixed_tick, 30);
    assert!(r.input_receipts.iter().all(|i| i.accepted));
    assert_eq!(
        r.input_receipts.iter().map(|r| r.tick).collect::<Vec<_>>(),
        [2, 29]
    );
    assert_eq!(r.action_receipts[0].value, Some(json!(4)));
    assert_eq!(
        r.replay_records
            .iter()
            .map(|r| (r.tick, r.order))
            .collect::<Vec<_>>(),
        [(4, 0), (4, 1), (20, 0)]
    );
    let condition = StepUntilCondition::EntityFieldEquals {
        entity: "hero".into(),
        component: Transform::COMPONENT_ID.into(),
        path: "translation.x".into(),
        value: json!(4.0),
    };
    let r = s.run(RunOp::StepUntil {
        max_ticks: 8,
        condition,
        inputs: vec![],
        actions: vec![action(1), action(5)],
    });
    assert_eq!((r.condition_met, r.ticks_executed), (Some(true), 2));
    let r = s.run(RunOp::StepUntil {
        max_ticks: 8,
        condition: StepUntilCondition::ActionQueueIdle,
        inputs: vec![],
        actions: vec![action(2)],
    });
    assert_eq!(r.ticks_executed, 3);
    let invoke = |s: &mut Session, id: &str| {
        s.run(RunOp::Action {
            action_id: id.into(),
            args: Default::default(),
        })
    };
    for expected_order in [0, 1] {
        let immediate = invoke(&mut s, "game.advance");
        assert_eq!(immediate.ticks_executed, 0);
        assert_eq!(immediate.action_receipts[0].value, Some(json!(35)));
        assert_eq!(immediate.replay_records[0].order, expected_order);
    }
    let unknown = invoke(&mut s, "game.unknown");
    assert!(!unknown.action_receipts[0].ok);
    assert!(unknown.replay_records.is_empty());
    let descriptors = s.observe(ObserveView::Components, Default::default());
    assert_eq!(
        descriptors.data["callable_actions"],
        json!(["game.advance"])
    );
    assert!(matches!(
        s.control(Command::ReleaseLease { lease_id: s.lease }),
        Event::LeaseRevoked { .. }
    ));
    let released = s.observe(ObserveView::Components, Default::default());
    assert_eq!(
        released.data["registered_actions"],
        descriptors.data["registered_actions"]
    );
    assert_eq!(released.data["callable_actions"], json!([]));
}
fn collider(w: &mut World, name: &str, center: [f32; 3], half: [f32; 3]) {
    w.spawn((
        Name::new(name),
        Transform::from_translation(center.into()),
        RigidBody3d::Static,
        Collider3d::Cuboid {
            half_extents: half.into(),
        },
    ));
}
fn physics_app() -> App {
    let mut app = App::new();
    app.add_plugins((nara_scene::SpatialPlugin, Physics3dPlugin))
        .unwrap();
    app
}
#[test]
fn route_probes_include_final_waypoint_detect_gap_drop_beam_and_wall() {
    let mut app = physics_app();
    let w = app.world_mut().unwrap();
    collider(w, "floor", [0., -0.1, 0.], [3., 0.1, 6.]);
    collider(w, "step", [4., -1.1, 0.], [1., 0.1, 6.]);
    collider(w, "beam", [0., 1.4, 2.], [0.1, 0.1, 0.4]);
    collider(w, "wall", [0.3, 1., 4.], [0.1, 1., 0.4]);
    let mut s = Session::start(app);
    s.run(step(1));
    let mut route = |z: f32, x: f32| {
        let query =
            serde_json::from_value(json!({"waypoints":[[-1.,0.,z],[x,0.,z]],"sample_step":0.5}))
                .unwrap();
        let r = s.observe(
            ObserveView::RouteClearance,
            ObserveFilter {
                route_clearance: Some(query),
                ..Default::default()
            },
        );
        serde_json::from_value::<RouteClearanceReport>(r.data).unwrap()
    };
    let clear = route(0., 1.1);
    assert!(clear.pass, "{clear:?}");
    assert_eq!(clear.sample_count, 6);
    let gap = route(0., 5.2);
    assert!(!gap.pass);
    assert!(!gap.gaps.is_empty());
    assert!(!gap.step_violations.is_empty());
    let beam = route(2., 1.);
    assert_eq!(
        beam.headroom_intrusions[0].blocker_entity.as_deref(),
        Some("beam")
    );
    let wall = route(4., 1.);
    assert_eq!(
        wall.body_collisions[0].blocker_entity.as_deref(),
        Some("wall")
    );
}
#[test]
fn sightline_measures_hero_and_identifies_blockers() {
    for blocked in [false, true] {
        let mut app = physics_app();
        let w = app.world_mut().unwrap();
        w.spawn((Name::new("hero"), Transform::default()));
        w.spawn((
            Name::new("camera"),
            Camera::pbr_3d().with_viewport(nara_core::ViewportRect::new(0, 0, 1920, 1080).unwrap()),
            Transform::from_translation(Vec3::new(0., 1., 10.)),
        ));
        if blocked {
            collider(w, "wall", [0., 1., 5.], [1., 2., 0.1]);
        }
        let mut s = Session::start(app);
        s.run(step(1));
        let r = s.observe(
            ObserveView::Sightline,
            ObserveFilter {
                sightline: Some(SightlineQuery {
                    camera_name: None,
                    target_entity: "hero".into(),
                    target_height: 2.,
                    reference_height_px: 360.,
                    landmark_entities: vec!["hero".into()],
                }),
                ..Default::default()
            },
        );
        let report: SightlineReport = serde_json::from_value(r.data).unwrap();
        assert_eq!(report.body_points.len(), 3);
        assert_eq!(report.all_clear, !blocked);
        assert_eq!(report.any_clear, !blocked);
        assert_eq!(report.landmarks[0].clear, !blocked);
        assert!(
            (report.hero_px_720p - 72. * 3f32.sqrt()).abs() < 0.001,
            "{report:?}"
        );
        if blocked {
            assert_eq!(
                report.body_points[1].blocker_entity.as_deref(),
                Some("wall")
            )
        }
    }
}
#[test]
fn patch_round_trip_deduplicates_checks_fences_and_reverts() {
    use nara_scene::{
        LiveEntityAddress, SceneAsset, SceneManager, ScenePlugin, switch_scene_asset_sync,
    };
    let mut app = App::new();
    app.add_plugins((
        ComponentRegistryPlugin,
        nara_asset::AssetPlugin,
        ScenePlugin,
    ))
    .unwrap();
    let (entity, bytes) = scene_bytes();
    let w = app.world_mut().unwrap();
    let instance = switch_scene_asset_sync(
        w,
        "9f3ee4cf-9ec6-4b17-b32d-daa4b8d42a5b".parse().unwrap(),
        &SceneAsset::from_cooked(bytes).unwrap(),
    )
    .unwrap();
    let e = w
        .resource::<SceneManager>()
        .resolve_live_entity(w, LiveEntityAddress { instance, entity })
        .unwrap();
    w.entity_mut(e).insert(Transform::default());
    app.register_runtime_access::<Transform>(RuntimeComponentPermissions::read_write())
        .unwrap();
    let mut s = Session::start(app);
    let stamp = s.observe(ObserveView::Status, Default::default()).stamp;
    let key = PatchOperationKey {
        session_epoch: stamp.session_epoch,
        caller_id: 1,
        op_id: 1,
        request_digest: None,
    };
    let mut fence = SessionFence {
        session_epoch: Some(stamp.session_epoch),
        fixed_tick: Some(stamp.fixed_tick),
        control_gen: Some(stamp.control_gen),
        sample_phase: stamp.sample_phase,
    };
    let write = PatchOp::FieldWrite {
        key,
        fence,
        expected_revision: Some(stamp.scene_revision),
        atomicity: PatchAtomicity::AllOrNothing,
        edits: vec![PatchFieldEdit {
            scene_instance: Some(instance.raw()),
            entity: entity.to_string(),
            component: Transform::COMPONENT_ID.into(),
            path: "translation.x".into(),
            value: json!(3.0),
            expected_value: Some(json!(0.0)),
            expected_field_version: Some(0),
        }],
    };
    let patch = |s: &mut Session, op| {
        let Response::Patch(r) = s.rpc(Request::Patch(PatchRequest {
            lease_id: s.lease,
            op,
        })) else {
            panic!()
        };
        r
    };
    let write_digest = write.digest().unwrap();
    let mut signed = write.clone();
    if let PatchOp::FieldWrite { key, .. } = &mut signed {
        key.request_digest = Some(write_digest);
    }
    let r = patch(&mut s, signed);
    assert_eq!(
        patch(
            &mut s,
            PatchOp::LookupOp {
                key: PatchOperationKey {
                    request_digest: Some(write_digest),
                    ..key
                }
            }
        )
        .status,
        PatchOutcomeStatus::Recorded
    );
    assert_eq!(
        patch(
            &mut s,
            PatchOp::LookupOp {
                key: PatchOperationKey {
                    request_digest: Some([0; 32]),
                    ..key
                }
            }
        )
        .status,
        PatchOutcomeStatus::DigestMismatch
    );
    assert_eq!(r.status, PatchOutcomeStatus::Applied, "{r:?}");
    assert_eq!(r.field_versions.len(), 1);
    assert_eq!(
        s.rt.world()
            .get::<nara_scene::spatial::GlobalTransform>(e)
            .unwrap()
            .matrix()
            .w_axis
            .x,
        3.
    );
    let components = s.observe(
        ObserveView::Components,
        ObserveFilter {
            entity_uuid: Some(entity.to_string()),
            ..Default::default()
        },
    );
    let fields = components.data["items"][0]["components"][0]["fields"]
        .as_array()
        .unwrap();
    let field = fields
        .iter()
        .find(|f| f["path"] == "translation.x")
        .unwrap();
    assert_eq!(field["field_version"], r.field_versions[0].field_version);
    assert!(
        s.rt.world()
            .resource::<DevRuntimeProviders>()
            .take_paused_present_request()
    );
    let mut stale = write.clone();
    if let PatchOp::FieldWrite { key, .. } = &mut stale {
        key.op_id = 2;
    }
    assert_eq!(patch(&mut s, stale).status, PatchOutcomeStatus::Rejected);
    let mut forged = write.clone();
    if let PatchOp::FieldWrite { key, .. } = &mut forged {
        key.op_id = 3;
        key.request_digest = Some([0; 32])
    }
    assert_eq!(
        patch(&mut s, forged).status,
        PatchOutcomeStatus::DigestMismatch
    );
    assert_eq!(s.rt.world().get::<Transform>(e).unwrap().translation.x, 3.);
    assert_eq!(
        patch(&mut s, write.clone()).status,
        PatchOutcomeStatus::Recorded
    );
    assert_eq!(
        patch(&mut s, PatchOp::LookupOp { key }).status,
        PatchOutcomeStatus::Recorded
    );
    fence.control_gen = Some(r.stamp.control_gen);
    let mut revert = PatchOp::FieldRevert {
        key: PatchOperationKey { op_id: 4, ..key },
        target_operation: PatchOperationKey {
            request_digest: Some(write_digest),
            ..key
        },
        fence,
    };
    let digest = revert.digest().unwrap();
    let unsigned = revert.clone();
    let signed_key = PatchOperationKey {
        op_id: 4,
        request_digest: Some(digest),
        ..key
    };
    if let PatchOp::FieldRevert { key, .. } = &mut revert {
        *key = signed_key;
    }
    let r = patch(&mut s, revert);
    assert_eq!(patch(&mut s, unsigned).status, PatchOutcomeStatus::Recorded);
    assert_eq!(
        patch(&mut s, PatchOp::LookupOp { key: signed_key }).status,
        PatchOutcomeStatus::Recorded
    );
    assert_eq!(r.status, PatchOutcomeStatus::Reverted, "{r:?}");
    assert_eq!(s.rt.world().get::<Transform>(e).unwrap().translation.x, 0.);
    assert_eq!(r.stamp.fixed_tick, stamp.fixed_tick);
    let PatchOp::FieldWrite { mut edits, .. } = write else {
        unreachable!()
    };
    edits[0].expected_field_version = None;
    edits[0].value = json!(0.0);
    let op = |op_id, atomicity, edits| PatchOp::FieldWrite {
        key: PatchOperationKey { op_id, ..key },
        fence: Default::default(),
        expected_revision: None,
        atomicity,
        edits,
    };
    let equal = op(5, PatchAtomicity::AllOrNothing, edits.clone());
    let fresh = patch(&mut s, equal.clone());
    assert_eq!(fresh.status, PatchOutcomeStatus::Applied, "{fresh:?}");
    assert_eq!(fresh.committed_prefix, 1);
    assert_eq!(fresh.field_versions.len(), 1);
    assert_eq!(patch(&mut s, equal).status, PatchOutcomeStatus::Recorded);
    edits[0].value = json!(5.0);
    edits.push(PatchFieldEdit {
        entity: "missing".into(),
        ..edits[0].clone()
    });
    let atomic = patch(&mut s, op(6, PatchAtomicity::AllOrNothing, edits.clone()));
    assert_eq!((atomic.committed_prefix, atomic.failed_index), (0, Some(1)));
    assert_eq!(s.rt.world().get::<Transform>(e).unwrap().translation.x, 0.);
    let batch = op(7, PatchAtomicity::Batch, edits);
    let partial = patch(&mut s, batch.clone());
    assert_eq!(
        (partial.committed_prefix, partial.failed_index),
        (1, Some(1)),
        "{partial:?}"
    );
    assert_eq!(s.rt.world().get::<Transform>(e).unwrap().translation.x, 5.);
    let retry = patch(&mut s, batch);
    assert_eq!(retry.status, PatchOutcomeStatus::Recorded);
    assert_eq!(retry.failed_index, partial.failed_index);
    assert_eq!(retry.error, partial.error);
    // A separate bridge writer replaces the entire translation. No RPC journal
    // entry exists for the write, but all child versions must reflect it.
    s.mutate(|w| {
        use nara_scene::bridge::{
            RUNTIME_BRIDGE_PROTOCOL_VERSION, RuntimeBatchRequest, RuntimeBridgeSession, RuntimeOp,
            RuntimeOpResult, execute_runtime_batch,
        };
        let session = RuntimeBridgeSession::open(w, Default::default()).unwrap();
        let value = ComponentValue::Map(
            [
                ("x".into(), ComponentValue::f64(6.).unwrap()),
                ("y".into(), ComponentValue::f64(0.).unwrap()),
                ("z".into(), ComponentValue::f64(0.).unwrap()),
            ]
            .into(),
        );
        let result = execute_runtime_batch(
            w,
            RuntimeBatchRequest {
                protocol_version: RUNTIME_BRIDGE_PROTOCOL_VERSION,
                session,
                expected_revision: None,
                operations: vec![RuntimeOp::WriteField {
                    target: LiveEntityAddress { instance, entity },
                    component: nara_reflect::ComponentTypeId::try_new(Transform::COMPONENT_ID)
                        .unwrap(),
                    path: "translation".parse().unwrap(),
                    value,
                }],
            },
        );
        assert_eq!(result.results, [RuntimeOpResult::Written]);
    });
    let observation = s.observe(
        ObserveView::Components,
        ObserveFilter {
            entity_uuid: Some(entity.to_string()),
            ..Default::default()
        },
    );
    let fields = observation.data["items"][0]["components"][0]["fields"]
        .as_array()
        .unwrap();
    let x = fields
        .iter()
        .find(|v| v["path"] == "translation.x")
        .unwrap();
    assert_eq!(x["value"], 6.0);
    assert_eq!(
        x["field_version"],
        partial.field_versions[0].field_version + 1
    );
}

#[test]
fn why_and_pick_use_mesh_geometry_away_from_the_origin() {
    let mut app = App::new();
    let w = app.world_mut().unwrap();
    let mesh = nara_asset::model::MeshAsset::new(
        vec![
            Vec3::new(-21., -1., 0.),
            Vec3::new(-19., -1., 0.),
            Vec3::new(-20., 1., 0.),
        ],
        vec![0, 1, 2],
        Default::default(),
    )
    .unwrap();
    w.spawn((
        Name::new("offset"),
        nara_render_data_3d::Mesh3d::from_mesh(mesh),
        Transform::from_translation(Vec3::X * 20.),
    ));
    w.spawn((
        Name::new("cam"),
        Camera::pbr_3d(),
        Transform::from_translation(Vec3::Z * 10.),
    ));
    let mut s = Session::start(app);
    let r = s.observe(
        ObserveView::Why,
        ObserveFilter {
            why_targets: vec!["offset".into()],
            ..Default::default()
        },
    );
    assert_eq!(r.data["items"][0]["bounds_source"], "mesh");
    assert_eq!(r.data["items"][0]["visible"], true);
    let hit = s.observe(
        ObserveView::Pick,
        ObserveFilter {
            pick_screen_pos: Some([640., 360.]),
            ..Default::default()
        },
    );
    assert_eq!(hit.data["hits"][0]["entity"], "offset");
}

#[test]
fn immediate_input_dispatches_gamepad_pointer_and_semantic_click_while_paused() {
    use SyntheticInputKind::*;
    use nara_ui::{Ui, UiDocument};
    let mut app = App::new();
    app.add_message::<nara_input::InputEdge>().unwrap();
    let mut doc =
        UiDocument::from_fretb(include_bytes!("../../fixtures/simple.fretb"), "PanelButton")
            .unwrap();
    doc.prepare_for_inspection(320., 200., 1.).unwrap();
    let mut ui = Ui::default();
    let surface = ui.mount_overlay(doc);
    let hit = nara_ui::ui_hit_test(&ui, surface, [50., 50.], 1., None).unwrap();
    let node = hit.top_interactive.unwrap();
    app.world_mut().unwrap().insert_non_send(ui);
    let mut s = Session::start(app);
    let ui = s.observe(ObserveView::Ui, Default::default());
    assert_eq!(ui.total_items, 1);
    assert!(!ui.data["nodes"].as_array().unwrap().is_empty());
    let inputs = [
        PointerMove { x: 1., y: 2. },
        PointerDown {
            x: 1.,
            y: 2.,
            button: "left".into(),
        },
        PointerUp {
            x: 1.,
            y: 2.,
            button: "left".into(),
        },
        PointerScroll { dx: 1., dy: 2. },
        Text {
            text: "test".into(),
        },
        GamepadButton {
            gamepad: None,
            button: "South".into(),
            pressed: true,
        },
        GamepadAxis {
            gamepad: None,
            axis: "LeftStickX".into(),
            value: 0.75,
        },
        SemanticUiClick {
            node_id: node.to_string(),
            surface_id: Some(surface.raw().to_string()),
        },
        SemanticUiClick {
            node_id: "missing".into(),
            surface_id: None,
        },
    ]
    .into_iter()
    .map(|kind| TickInputEvent {
        tick_offset: 0,
        seat: 0,
        kind,
    })
    .collect();
    let response = s.run(RunOp::Input { inputs });
    assert_eq!(response.stamp.fixed_tick, 0);
    assert!(
        response.input_receipts[..8].iter().all(|r| r.accepted),
        "{response:?}"
    );
    assert!(response.input_receipts[7].consumed_by_ui);
    assert!(!response.input_receipts[8].accepted);
    assert_eq!(
        s.rt.world()
            .resource::<nara_ecs::Messages<nara_input::InputEdge>>()
            .len(),
        7
    );
}

#[path = "spatial.rs"]
mod spatial;

#[test]
fn explicit_and_scheduled_actions_leave_game_queue_intact_at_every_boundary() {
    use nara_reflect::RuntimeActionQueue;
    let mut app = App::new();
    app.add_plugin(ComponentRegistryPlugin).unwrap();
    let hero = app.world_mut().unwrap().spawn(Score(0)).id();
    let id = RuntimeActionId::new("game.count").unwrap();
    app.register_runtime_action(
        ActionDescriptor {
            id: id.clone(),
            doc: String::new(),
            params: vec![],
            side_effects: true,
        },
        move |w, _| {
            let mut score = w.get_mut::<Score>(hero).unwrap();
            score.0 += 1;
            Ok(ComponentValue::U64(score.0))
        },
    )
    .unwrap();
    let mut s = Session::start(app);
    let scheduled = || RunOp::StepUntil {
        condition: StepUntilCondition::ActionQueueIdle,
        max_ticks: 2,
        inputs: vec![],
        actions: vec![TickActionCall {
            tick_offset: 1,
            action_id: "game.count".into(),
            args: Default::default(),
        }],
    };
    let r = s.run(scheduled());
    assert_eq!((r.ticks_executed, r.condition_met), (2, Some(true)));
    s.mutate(|w| {
        w.get_resource_or_insert_with(RuntimeActionQueue::default)
            .enqueue(id, Default::default())
            .unwrap()
    });
    let r = s.run(RunOp::Action {
        action_id: "game.count".into(),
        args: Default::default(),
    });
    assert_eq!(r.action_receipts[0].value, Some(json!(2)));
    let r = s.run(scheduled());
    assert_eq!((r.ticks_executed, r.condition_met), (2, Some(false)));
    assert_eq!(r.action_receipts[0].value, Some(json!(3)));
    assert_eq!(s.rt.world().resource::<RuntimeActionQueue>().len(), 1);
    assert_eq!(s.rt.world().get::<Score>(hero).unwrap().0, 3);
}

#[test]
fn graph_playback_is_observable_and_usable_as_a_step_condition() {
    use nara_animation::graph::AnimationGraphPlayer;
    let mut app = App::new();
    let graph = AnimationGraphPlayer::new(nara_asset::allocate_anonymous_handle().unwrap());
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((Name::new("graph"), graph))
        .id();
    let mut session = Session::start(app);
    for playing in [true, false] {
        if !playing {
            session.mutate(|w| w.get_mut::<AnimationGraphPlayer>(entity).unwrap().pause());
        }
        let r = session.observe(ObserveView::Animation, Default::default());
        assert_eq!(r.data["items"][0]["playing"], playing);
        let r = session.run(until(StepUntilCondition::AnimationState {
            entity: "graph".into(),
            clip: None,
            playing: Some(playing),
        }));
        assert_eq!((r.ticks_executed, r.condition_met), (0, Some(true)));
    }
}

#[test]
fn audio_reports_default_limit_even_without_an_explicit_limit() {
    let mut app = App::new();
    let clip = nara_asset::allocate_anonymous_handle().unwrap();
    for _ in 0..129 {
        app.world_mut()
            .unwrap()
            .spawn(nara_audio::AudioPlayer::new(clip));
    }
    let mut session = Session::start(app);
    let Response::Observe(r) = session.rpc(Request::Observe(ObserveRequest {
        view: ObserveView::Audio,
        filter: Default::default(),
        fence: None,
        max_bytes: Some(MAX_OBSERVE_FOCUSED_BYTES),
    })) else {
        panic!()
    };
    assert_eq!(r.total_items, 129);
    assert_eq!(r.data["players"].as_array().unwrap().len(), 128);
    assert!(r.truncated);
}

fn scene_bytes() -> (nara_core::EntityUuid, Vec<u8>) {
    let entity: nara_core::EntityUuid = "b77b1875-a263-4fd1-b493-c73b4c69104a".parse().unwrap();
    // Empty schema-set fingerprint in the NSCN v1 header.
    let mut bytes = b"NSCN\x01\x00\x00\x00".to_vec();
    bytes.extend(1u32.to_le_bytes());
    bytes.extend([0; 4]);
    bytes.extend([
        0xb6, 0x82, 0x47, 0x2c, 0xe1, 0xe7, 0x0b, 0x28, 0x89, 0x6e, 0xe6, 0xf7, 0x62, 0x15, 0xf6,
        0xbe,
    ]);
    bytes.extend([0; 8]);
    bytes.extend(entity.as_uuid().into_bytes());
    bytes.extend((-1i32).to_le_bytes());
    bytes.extend([0; 8]);
    (entity, bytes)
}

#[cfg(feature = "picking-3d")]
mod multimesh;
