#![cfg(all(feature = "runtime", feature = "cook"))]
#[path = "support/animation_graph.rs"]
mod fixture;
use fixture::*;
use nara_animation::{
    PropertyPlaybackMode,
    graph::{preview::*, *},
};
use nara_core::{EntityUuid, Vec3};
use nara_scene::spatial::{RenderOrder2d, Transform};
use std::{sync::Arc, time::Duration};

fn pilot() -> (EditableAnimationGraph, PreviewRig, EntityUuid) {
    let c = r#"Clip((clip:Asset("919617ea-c89c-4f83-9cce-b084de435a83")))"#;
    let source=r#"AnimationGraph(parameters:[(name:"moving",default:Bool(false)),(name:"speed",default:Float(0.0)),(name:"jump",default:Trigger),(name:"ground",default:Int(0))],root:StateMachine((initial:0,states:[
    (name:"idle",node:CLIP),(name:"run",on_enter:["audio"],node:Blend1D((parameter:"speed",samples:[(0.0,CLIP),(1.0,CLIP)]))),
    (name:"jump",on_exit:["damage"],node:CLIP),(name:"land",node:CLIP)],
    aliases:[(name:"air",states:[2])],transitions:[
    (from:State(0),to:1,crossfade_ns:100000000,conditions:[Bool(parameter:"moving",value:true)]),
    (from:State(1),to:2,conditions:[Trigger(parameter:"jump")]),
    (from:Alias(0),to:3,conditions:[Int(parameter:"ground",comparison:Equal,value:1)])])))"#.replace("CLIP",c);
    let graph = EditableAnimationGraph::from_ron(&source).unwrap();
    let bone = "00000000-0000-4000-8000-000000000001".parse().unwrap();
    let clip = clip(
        200,
        PropertyPlaybackMode::Loop,
        [
            translation(None, [(0, Vec3::ZERO), (200, Vec3::X)]),
            translation(Some(bone), [(0, Vec3::Y), (200, Vec3::Y * 3.)]),
        ],
        &[(50, "footstep"), (150, "footstep")],
    );
    let mut rig = PreviewRig::default();
    rig.clips
        .insert(graph.to_source().unwrap().clip_dependencies()[0], clip);
    rig.sockets.insert(
        "weapon".into(),
        PreviewSocket {
            bone,
            offset: Transform::from_translation(Vec3::Z),
        },
    );
    (graph, rig, bone)
}

#[test]
fn preview_samples_and_rewinds_optional_render_order_for_bound_targets() {
    use nara_animation::KeyframeValue as Value;

    let graph = EditableAnimationGraph::from_ron(r#"AnimationGraph(
        parameters: [(name: "show", default: Bool(false))],
        root: StateMachine((initial: 0, states: [
            (name: "idle", node: Clip((clip: Asset("00000000-0000-0000-0000-000000000001")))),
            (name: "show", node: Clip((clip: Asset("00000000-0000-0000-0000-000000000002")))),
        ], transitions: [(from: State(0), to: 1, conditions: [Bool(parameter: "show", value: true)])])),
    )"#).unwrap();
    let bone = "00000000-0000-4000-8000-000000000003".parse().unwrap();
    let rest = RenderOrder2d {
        sub_order: 7.0,
        ..Default::default()
    };
    let assets = graph.to_source().unwrap().clip_dependencies().to_vec();
    let rig = PreviewRig {
        clips: [
            (assets[0], clip(100, PropertyPlaybackMode::Once, [], &[])),
            (
                assets[1],
                clip(
                    100,
                    PropertyPlaybackMode::Once,
                    [
                        track::<RenderOrder2d>(None, "layer", [(0, Value::I64(3))]),
                        track::<RenderOrder2d>(
                            Some(bone),
                            "sub_order",
                            [(0, Value::F32(2.0)), (100, Value::F32(12.0))],
                        ),
                        track::<RenderOrder2d>(Some(bone), "sort_group", [(0, Value::I64(9))]),
                    ],
                    &[],
                ),
            ),
        ]
        .into(),
        render_order_rest: [(bone, rest)].into(),
        owner_render_order_rest: Some(RenderOrder2d::default()),
        ..Default::default()
    };
    let mut session = AnimationGraphPreviewSession::new(&graph, rig).unwrap();
    session.select_bone(Some(bone)).unwrap();
    assert_eq!(
        session.snapshot().bone_pose.unwrap().local_render_order_2d,
        Some(rest)
    );
    session.scrub(ms(10)).unwrap();
    session
        .set_parameter("show", AnimParam::Bool(true))
        .unwrap();
    session.scrub(ms(15)).unwrap();
    let sampled = session
        .snapshot()
        .bone_pose
        .unwrap()
        .local_render_order_2d
        .unwrap();
    assert_eq!(sampled.sort_group, Some(9));
    assert!((2.0..3.0).contains(&sampled.sub_order));
    session.scrub(ms(28)).unwrap();
    let forward = session.snapshot().clone();
    session.scrub(Duration::ZERO).unwrap();
    assert_eq!(
        session.snapshot().bone_pose.unwrap().local_render_order_2d,
        Some(rest)
    );
    session.scrub(ms(28)).unwrap();
    assert_eq!(session.snapshot(), &forward);
}
#[test]
fn animation_graph_preview_rewinds_fractional_ticks_parameters_and_side_effects() {
    let mut game = app();
    let entity = game.world_mut().unwrap().spawn(Transform::IDENTITY).id();
    let (graph, rig, bone) = pilot();
    let mut session = AnimationGraphPreviewSession::new(&graph, rig).unwrap();
    session.select_bone(Some(bone)).unwrap();
    assert!(session.set_parameter("moving", AnimParam::Int(1)).is_err());
    session
        .set_parameter("speed", AnimParam::Float(0.25))
        .unwrap();
    session
        .set_parameter("moving", AnimParam::Bool(true))
        .unwrap();
    session.play();
    session.advance(ms(25)).unwrap();
    session.advance(ms(35)).unwrap();
    assert_eq!(session.snapshot().transitions[0].progress, 0.6);
    assert_eq!(session.snapshot().states[1].weight, 0.6);
    assert_eq!(
        session
            .snapshot()
            .samples
            .iter()
            .map(|w| w.weight)
            .collect::<Vec<_>>(),
        [0.75, 0.25]
    );
    let time = ms(173) + Duration::from_nanos(123);
    session.advance(time - ms(60)).unwrap();
    session.pause();
    let before = session.snapshot().clone();
    assert_eq!(
        before
            .markers
            .iter()
            .filter(|m| m.name == "footstep")
            .map(|m| m.timestamp)
            .collect::<Vec<_>>(),
        [ms(50), ms(150)]
    );
    assert!(before.bone_pose.unwrap().local.translation.y > 2.);
    assert!(before.motion.cumulative_applied.x > 0.8);
    assert_eq!(before.sockets["weapon"].world.translation.z, 1.);
    session.advance(ms(50)).unwrap();
    assert_eq!(session.snapshot(), &before);
    session.scrub(ms(220)).unwrap();
    session.set_parameter("jump", AnimParam::Trigger).unwrap();
    session.step().unwrap();
    assert_eq!(session.snapshot().states[0].name, "jump");
    assert_eq!(session.snapshot().parameters["jump"], None);
    session.set_parameter("ground", AnimParam::Int(1)).unwrap();
    session.scrub(ms(420)).unwrap();
    let after = session.snapshot().clone();
    assert_eq!(after.states[0].name, "land");
    assert!(after.markers.iter().all(|m| !m.dispatched_to_game));
    for key in ["audio", "damage"] {
        assert!(after.markers.iter().any(|m| m.name == key));
    }
    session.scrub(time).unwrap();
    assert_eq!(session.snapshot(), &before);
    session.scrub(ms(420)).unwrap();
    assert_eq!(session.snapshot(), &after);
    assert_eq!(pose(&game, entity), Transform::IDENTITY);
    assert!(
        game.world()
            .resource::<nara_ecs::Messages<AnimationEvent>>()
            .is_empty()
    );
    assert!(
        game.world()
            .resource::<nara_ecs::Messages<AnimationStateEvent>>()
            .is_empty()
    );
}
#[test]
fn animation_graph_preview_reports_wall_and_platform_motion() {
    let (graph, mut rig, _) = pilot();
    rig.controller = Arc::new(|_, dt, pos, requested| {
        Vec3::new(requested.x.min((0.2 - pos.x).max(0.)), dt.as_secs_f32(), 0.)
    });
    let mut session = AnimationGraphPreviewSession::new(&graph, rig).unwrap();
    session.scrub(ms(100)).unwrap();
    let m = session.snapshot().motion;
    assert!(m.requested_delta.abs_diff_eq(Vec3::X * 0.05, 1e-5));
    assert_eq!(m.applied_delta, Vec3::Y * 0.01);
    assert_eq!(m.blocked_delta, m.requested_delta - m.applied_delta);
    assert!(
        m.cumulative_applied
            .abs_diff_eq(Vec3::new(0.2, 0.1, 0.), 1e-5)
    );
    assert!(m.cumulative_requested.abs_diff_eq(Vec3::X * 0.5, 1e-5));
    session.scrub(ms(13)).unwrap();
    session.scrub(ms(100)).unwrap();
    assert_eq!(session.snapshot().motion, m);
}
#[test]
fn animation_graph_preview_export_runs_remapped_rules_in_a_cooked_game() {
    use nara_animation::PropertyAnimationClip;
    use nara_asset::{
        AssetAppExt, AssetProductRef, NpakEntryKind, RuntimeAssetMode, RuntimeAssetSource,
        load_asset_product_sync,
        source::{MemoryAssetSource, asset_product_path},
    };
    let (mut graph, rig, _) = pilot();
    let EditableNode::StateMachine(m) = &mut graph.root else {
        panic!()
    };
    let order = [2, 0, 1, 3].map(|i| m.states[i].id);
    m.reorder(&order).unwrap();
    m.transitions[0].crossfade = ms(20);
    let EditableNode::Blend1D { samples, .. } = &mut m.states[2].node else {
        panic!()
    };
    samples[1].0 = 2.;
    let text = graph.to_ron().unwrap();
    let source = AnimationGraphSource::from_ron(&text).unwrap();
    let key = source.clip_dependencies()[0];
    let graph_key = AssetProductRef::named(key.source_id(), "pilot").unwrap();
    let mut files = MemoryAssetSource::default();
    files
        .insert(
            &asset_product_path(graph_key),
            source.cook().unwrap().encode_cooked().unwrap(),
        )
        .unwrap();
    files
        .insert(
            &asset_product_path(key),
            clip(200, PropertyPlaybackMode::Loop, [], &[])
                .encode_cooked()
                .unwrap(),
        )
        .unwrap();
    let mut game = app();
    game.set_asset_source(RuntimeAssetSource::from_memory_products(
        RuntimeAssetMode::Cooked,
        files,
        [
            (graph_key, NpakEntryKind::AnimationGraph),
            (key, NpakEntryKind::PropertyAnimation),
        ],
    ))
    .unwrap();
    let world = game.world_mut().unwrap();
    load_asset_product_sync::<PropertyAnimationClip>(world, key).unwrap();
    let handle = load_asset_product_sync::<AnimationGraph>(world, graph_key).unwrap();
    let entity = world.spawn(AnimationGraphPlayer::new(handle)).id();
    let mut session = AnimationGraphPreviewSession::new(&graph, rig).unwrap();
    for (name, input) in [
        ("idle", None),
        ("run", Some(("moving", AnimParam::Bool(true)))),
        ("jump", Some(("jump", AnimParam::Trigger))),
        ("land", Some(("ground", AnimParam::Int(1)))),
    ] {
        if let Some((key, value)) = input {
            set_parameter(&mut game, entity, key, value);
            session.set_parameter(key, value).unwrap();
        }
        game.step_fixed(ms(30)).unwrap();
        session.scrub(session.snapshot().playhead + ms(30)).unwrap();
        assert_eq!(player(&game, entity).current_state(), Some(name));
        assert_eq!(session.snapshot().states[0].name, name);
    }
}

#[test]
fn animation_graph_preview_rejected_controller_step_leaves_fractional_pose_usable() {
    let (graph, mut rig, bone) = pilot();
    rig.controller = Arc::new(|now, _, _, delta| if now >= ms(30) { Vec3::NAN } else { delta });
    let mut session = AnimationGraphPreviewSession::new(&graph, rig).unwrap();
    session.select_bone(Some(bone)).unwrap();
    session.scrub(ms(15)).unwrap();
    let before = session.snapshot().clone();
    assert!(matches!(
        session.scrub(ms(50)),
        Err(AnimationGraphError::NonFiniteSample)
    ));
    assert_eq!(&before, session.snapshot());
    session.step().unwrap();
    assert_eq!(session.snapshot().playhead, ms(25));
}

#[test]
fn animation_graph_preview_replace_replays_inputs_and_preserves_nested_names() {
    let (mut graph, rig, bone) = pilot();
    let mut session = AnimationGraphPreviewSession::new(&graph, rig).unwrap();
    session.select_bone(Some(bone)).unwrap();
    session
        .set_parameter("moving", AnimParam::Bool(true))
        .unwrap();
    session.scrub(ms(45)).unwrap();
    let before = session.snapshot().clone();
    let EditableNode::StateMachine(m) = &mut graph.root else {
        panic!()
    };
    let ids = [2, 0, 1, 3].map(|i| m.states[i].id);
    m.reorder(&ids).unwrap();
    session.replace_graph(&graph).unwrap();
    assert_eq!(session.snapshot().states, before.states);
    assert_eq!(session.snapshot().bone_pose, before.bone_pose);
    let root = r#"StateMachine((initial:0,states:[(name:"idle",node:Clip((clip:Asset("919617ea-c89c-4f83-9cce-b084de435a83"))))]))"#;
    let text = format!(
        r#"(parameters:[(name:"speed",default:Float(0.0)),(name:"moving",default:Bool(false)),(name:"ground",default:Int(0)),(name:"jump",default:Trigger)],root:StateMachine((initial:0,states:[(name:"idle",node:{root}),(name:"other",node:{root})])))"#
    );
    let graph = EditableAnimationGraph::from_ron(&text).unwrap();
    let EditableNode::StateMachine(m) = &graph.root else {
        panic!()
    };
    let EditableNode::StateMachine(inner) = &m.states[0].node else {
        panic!()
    };
    let EditableNode::StateMachine(other) = &m.states[1].node else {
        panic!()
    };
    assert_ne!(inner.initial, other.initial);
    assert_ne!(inner.initial, m.initial);
}

#[test]
fn replacement_rejects_incompatible_future_keys_without_changing_the_session() {
    let (graph, rig, _) = pilot();
    let mut session = AnimationGraphPreviewSession::new(&graph, rig).unwrap();
    session.scrub(ms(80)).unwrap();
    session
        .set_parameter("moving", AnimParam::Bool(true))
        .unwrap();
    session.scrub(ms(20)).unwrap();
    let before = session.snapshot().clone();
    for name in ["other", "moving"] {
        let replacement = EditableAnimationGraph::from_ron(&format!(
            r#"(parameters:[(name:"{name}",default:Int(0))],root:Clip((clip:Asset("919617ea-c89c-4f83-9cce-b084de435a83"))))"#
        )).unwrap();
        assert!(
            matches!(session.replace_graph(&replacement), Err(AnimationGraphError::Parameter(key)) if key == "moving")
        );
        assert_eq!(session.snapshot(), &before);
    }
    session.scrub(ms(100)).unwrap();
    assert_eq!(
        session.snapshot().parameters["moving"],
        Some(AnimParam::Bool(true))
    );
}
