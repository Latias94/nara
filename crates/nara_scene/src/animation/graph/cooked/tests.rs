use super::*;

#[cfg(all(feature = "runtime", not(target_arch = "wasm32")))]
mod asset_links;

const CLIP: AssetProductRef = AssetProductRef::primary(
    match nara_core::AssetId::try_from_uuid(Uuid::from_u128(1)) {
        Ok(id) => id,
        Err(_) => panic!("fixture asset ID"),
    },
);

fn clip_wire(clip: AssetProductRef) -> Vec<u8> {
    let mut bytes = b"NAGR\x01\x00\x00\x00\x01\x00\x00\x00".to_vec();
    bytes.extend(clip.to_bytes());
    bytes.extend(b"\x00\x00\x00\x00\x01\x00\x00\x00");
    bytes.extend(b"\x00\x00\x00\x00\x00\x00\x00\x00\x80\x3f\x00");
    bytes
}

#[test]
fn v1_clip_has_stable_framing_and_rejects_malformed_payloads() {
    let wire = clip_wire(CLIP);
    let graph = CookedAnimationGraph::from_cooked(&wire).unwrap();
    assert_eq!(graph.clip_dependencies(), &[CLIP]);
    assert_eq!(graph.encode_cooked().unwrap(), wire);
    for size in 0..wire.len() {
        assert!(
            CookedAnimationGraph::from_cooked(&wire[..size]).is_err(),
            "{size}"
        );
    }
    let mut trailing = wire.clone();
    trailing.push(0);
    assert!(CookedAnimationGraph::from_cooked(&trailing).is_err());
    for (offset, replacement) in [
        (4, 2),
        (6, 1),
        (8, 255),
        (44, 255),
        (53, 1),
        (57, 127),
        (62, 2),
    ] {
        let mut mutated = wire.clone();
        mutated[offset] = replacement;
        assert!(
            CookedAnimationGraph::from_cooked(&mutated).is_err(),
            "{offset}"
        );
    }
    let mut nonfinite = wire.clone();
    nonfinite[58..62].copy_from_slice(&f32::NAN.to_le_bytes());
    assert!(CookedAnimationGraph::from_cooked(&nonfinite).is_err());
    let mut nil = wire.clone();
    nil[12..28].fill(0);
    assert!(CookedAnimationGraph::from_cooked(&nil).is_err());
    let mut oversized = wire;
    oversized[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(CookedAnimationGraph::from_cooked(&oversized).is_err());
}

#[cfg(all(feature = "runtime", not(target_arch = "wasm32")))]
#[test]
fn npak_graph_requests_exact_clips_and_keeps_playing_on_reload_failure() {
    use nara_asset::{
        AssetAppExt, AssetServer, AssetStates, Assets, NpakEntryKind, RuntimeAssetSource,
        cooked::{NpakCompression, NpakInput, encode_npak},
        load_asset_product_sync, reload_asset_product_sync,
    };
    use nara_core::{AssetId, Vec3};

    use crate::{
        animation::{
            PropertyAnimationClip, PropertyPlaybackMode,
            graph::{
                AnimationGraph, AnimationGraphPlayer,
                tests::{app, ms, player, pose, translation},
            },
        },
        spatial::Transform3d,
    };

    let graph_ref = AssetProductRef::primary(AssetId::try_from_uuid(Uuid::from_u128(100)).unwrap());
    let clip = AssetProductRef::named(CLIP.source_id(), "Run").unwrap();
    let invalid_clip = AssetProductRef::named(CLIP.source_id(), "Invalid").unwrap();
    let clip_bytes = PropertyAnimationClip::new(
        ms(1000),
        PropertyPlaybackMode::Once,
        vec![translation(None, [(0, Vec3::X), (1000, 101.0 * Vec3::X)])],
        Vec::new(),
    )
    .unwrap()
    .encode_cooked()
    .unwrap();
    let mount = |bytes: &[u8]| {
        RuntimeAssetSource::from_npak_bytes(
            encode_npak(&[
                NpakInput::for_product(
                    graph_ref,
                    NpakEntryKind::AnimationGraph,
                    bytes,
                    NpakCompression::None,
                ),
                NpakInput::for_product(
                    clip,
                    NpakEntryKind::PropertyAnimation,
                    &clip_bytes,
                    NpakCompression::None,
                ),
                NpakInput::for_product(
                    invalid_clip,
                    NpakEntryKind::PropertyAnimation,
                    b"invalid clip bytes",
                    NpakCompression::None,
                ),
            ])
            .unwrap(),
        )
        .unwrap()
    };
    let mut app = app();
    app.set_asset_source(mount(&clip_wire(clip))).unwrap();
    let world = app.world_mut().unwrap();
    let graph = load_asset_product_sync::<AnimationGraph>(world, graph_ref).unwrap();
    assert_eq!(
        world
            .resource::<AssetStates>()
            .state(graph.id())
            .unwrap()
            .dependencies(),
        &[clip]
    );
    assert!(
        world
            .resource::<AssetServer>()
            .get_product_handle::<PropertyAnimationClip>(clip)
            .is_none()
    );
    let entity = world
        .spawn((Transform3d::IDENTITY, AnimationGraphPlayer::new(graph)))
        .id();
    app.step_fixed(ms(10)).unwrap();
    let handle = app
        .world()
        .resource::<AssetServer>()
        .get_product_handle::<PropertyAnimationClip>(clip)
        .unwrap();
    // Publish the linked request synchronously so this also works with the asynchronous asset feature.
    assert_eq!(
        load_asset_product_sync::<PropertyAnimationClip>(app.world_mut().unwrap(), clip).unwrap(),
        handle
    );
    app.step_fixed(ms(10)).unwrap();
    assert_eq!(pose(&app, entity).translation.x, 2.0);

    let revision = app
        .world()
        .resource::<Assets<AnimationGraph>>()
        .slot_revision(graph);
    app.set_asset_source(mount(b"invalid revision")).unwrap();
    assert!(
        reload_asset_product_sync::<AnimationGraph>(app.world_mut().unwrap(), graph_ref).is_err()
    );
    app.step_fixed(ms(10)).unwrap();
    assert_eq!(
        app.world()
            .resource::<Assets<AnimationGraph>>()
            .slot_revision(graph),
        revision
    );
    assert!(matches!(
        player(&app, entity).error(),
        Some(AnimationGraphError::FailedGraph(_))
    ));
    assert_eq!(pose(&app, entity).translation.x, 3.0);

    app.set_asset_source(mount(&clip_wire(invalid_clip)))
        .unwrap();
    reload_asset_product_sync::<AnimationGraph>(app.world_mut().unwrap(), graph_ref).unwrap();
    app.step_fixed(ms(10)).unwrap();
    assert_eq!(pose(&app, entity).translation.x, 4.0);
    assert!(
        load_asset_product_sync::<PropertyAnimationClip>(app.world_mut().unwrap(), invalid_clip)
            .is_err()
    );
    app.step_fixed(ms(10)).unwrap();
    assert!(matches!(
        player(&app, entity).error(),
        Some(AnimationGraphError::FailedClip(_))
    ));
    assert_eq!(pose(&app, entity).translation.x, 5.0);

    let world = app.world_mut().unwrap();
    let repaired = world
        .resource::<AssetServer>()
        .get_product_handle::<PropertyAnimationClip>(invalid_clip)
        .unwrap();
    world
        .resource_mut::<Assets<PropertyAnimationClip>>()
        .insert(
            repaired,
            PropertyAnimationClip::from_cooked(&clip_bytes).unwrap(),
        );
    assert!(matches!(
        world
            .resource::<AssetStates>()
            .state(repaired.id())
            .unwrap()
            .load_state(),
        nara_asset::LoadState::Failed { .. }
    ));
    app.step_fixed(ms(10)).unwrap();
    assert!(player(&app, entity).error().is_none());
    assert_eq!(pose(&app, entity).translation.x, 5.0);
}

#[cfg(all(feature = "cook", feature = "runtime"))]
#[test]
fn source_loader_bakes_a_graph_and_requests_its_clip() {
    use nara_asset::{
        AssetAppExt, AssetServer, Assets, NpakEntryKind, RuntimeAssetMode, RuntimeAssetSource,
        load_asset_product_sync,
        source::{MemoryAssetSource, asset_product_path},
    };

    use crate::animation::{
        PropertyAnimationClip,
        graph::{
            AnimationGraph, AnimationGraphPlayer,
            tests::{app, ms},
        },
    };

    let graph = AssetProductRef::named(CLIP.source_id(), "graph").unwrap();
    let mut files = MemoryAssetSource::default();
    files
        .insert(
            &asset_product_path(graph),
            format!(
                r#"AnimationGraph(root: Clip((clip: Asset("{}"))))"#,
                CLIP.source_id()
            )
            .into_bytes(),
        )
        .unwrap();
    files
        .insert(
            &asset_product_path(CLIP),
            b"PropertyAnimationClip(duration_ns: 20, tracks: [])",
        )
        .unwrap();
    let mut app = app();
    app.set_asset_source(RuntimeAssetSource::from_memory_products(
        RuntimeAssetMode::Source,
        files,
        [
            (graph, NpakEntryKind::AnimationGraph),
            (CLIP, NpakEntryKind::PropertyAnimation),
        ],
    ))
    .unwrap();
    let world = app.world_mut().unwrap();
    let handle = load_asset_product_sync::<AnimationGraph>(world, graph).unwrap();
    assert_eq!(
        world
            .resource::<Assets<AnimationGraph>>()
            .get(handle)
            .unwrap()
            .clip_dependencies(),
        &[CLIP]
    );
    world.spawn(AnimationGraphPlayer::new(handle));
    app.step_fixed(ms(10)).unwrap();
    assert!(
        app.world()
            .resource::<AssetServer>()
            .get_product_handle::<PropertyAnimationClip>(CLIP)
            .is_some()
    );
}

#[cfg(feature = "cook")]
const SOURCE: &str = r#"AnimationGraph(
    parameters: [
        (name: "y", default: Float(0.25)),
        (name: "start", default: Trigger),
        (name: "style", default: Int(0)),
        (name: "enabled", default: Bool(true)),
        (name: "x", default: Float(0.25)),
    ],
    root: StateMachine((
        initial: 0,
        aliases: [(name: "locomotion", states: [0])],
        transitions: [(from: Alias(0), to: 1, exit_time: Some(0.5), crossfade_ns: 20,
            conditions: [Trigger(parameter: "start"), Bool(parameter: "enabled", value: true),
                Int(parameter: "style", comparison: Equal, value: 0),
                Float(parameter: "x", comparison: Greater, value: 0.0)])],
        states: [
            (name: "move", on_enter: ["started"], on_exit: ["stopped"], node: Blend2D((
                x_parameter: "x", y_parameter: "y", time_sync: Phase,
                samples: [
                    ((0.0, 0.0), Clip((clip: Asset("00000000-0000-0000-0000-000000000001")))),
                    ((1.0, 0.0), Clip((clip: Product((source: "00000000-0000-0000-0000-000000000001",
                        product: (kind: "subproduct", id: "00000000-0000-0000-0000-000000000002"))), mode: Some(Loop), speed: 2.0))),
                    ((0.0, 1.0), Clip((clip: Asset("00000000-0000-0000-0000-000000000001"), mirror: true))),
                ],
            ))),
            (name: "act", node: AddLayer((
                base: Blend1D((parameter: "x", samples: [(0.0, Clip((clip: Asset("00000000-0000-0000-0000-000000000001"))))])),
                layer: Clip((clip: Asset("00000000-0000-0000-0000-000000000001"))),
                mask: Some((owner: 0.5, joints: {"00000000-0000-0000-0000-000000000003": 1.0})),
                mode: Additive, weight: Parameter("y"),
            ))),
        ],
    )),
)"#;

#[cfg(feature = "cook")]
#[test]
fn ron_compiles_all_node_kinds_and_preserves_named_state_tables() {
    use crate::animation::graph::AnimationGraphSource;

    let compile = || {
        AnimationGraphSource::from_ron(SOURCE)
            .unwrap()
            .cook()
            .unwrap()
    };
    let graph = compile();
    let wire = graph.encode_cooked().unwrap();
    assert_eq!(wire, compile().encode_cooked().unwrap());
    assert_eq!(graph.clip_dependencies().len(), 2);
    assert_eq!(graph.clip_dependencies()[0], CLIP);
    let decoded = CookedAnimationGraph::from_cooked(&wire).unwrap();
    assert_eq!(decoded.encode_cooked().unwrap(), wire);
    let Node::Machine(machine) = &decoded.data.nodes[decoded.data.root()].kind else {
        panic!("root machine")
    };
    assert_eq!(machine.states[0].on_enter, ["started"]);
    assert_eq!(machine.states[0].on_exit, ["stopped"]);
    assert_eq!(machine.aliases[0].name, "locomotion");
    assert_eq!(machine.transitions[0].from, TransitionSource::Alias(0));
    let Node::Blend2D { space: baked, .. } = &graph.data.nodes[machine.states[0].node].kind else {
        panic!("baked blend")
    };
    let Node::Blend2D { space: loaded, .. } = &decoded.data.nodes[machine.states[0].node].kind
    else {
        panic!("decoded blend")
    };
    assert_eq!(baked.topology, loaded.topology);
    #[cfg(feature = "runtime")]
    for value in [Vec2::ZERO, Vec2::splat(0.25), Vec2::ONE, Vec2::NEG_X] {
        assert_eq!(baked.weights(value), loaded.weights(value));
    }
    for corrupt in [
        |triangles: &mut [[u32; 3]], _: &mut [[u32; 2]]| triangles[0].swap(0, 1),
        |triangles: &mut [[u32; 3]], _: &mut [[u32; 2]]| triangles[0][0] = u32::MAX,
        |_: &mut [[u32; 3]], hull: &mut [[u32; 2]]| hull[0][1] = u32::MAX,
        |_: &mut [[u32; 3]], hull: &mut [[u32; 2]]| hull.swap(0, 1),
    ] {
        let mut corrupt_graph = CookedAnimationGraph::from_cooked(&wire).unwrap();
        let Node::Blend2D { space, .. } =
            &mut corrupt_graph.data.nodes[machine.states[0].node].kind
        else {
            unreachable!()
        };
        let Topology::Triangulated {
            triangles,
            hull_edges,
        } = &mut space.topology
        else {
            unreachable!()
        };
        corrupt(triangles, hull_edges);
        assert!(
            CookedAnimationGraph::from_cooked(&corrupt_graph.encode_cooked().unwrap()).is_err()
        );
    }
}

#[cfg(feature = "cook")]
#[test]
fn ron_rejects_nonfinite_inputs_duplicate_names_and_bad_references() {
    use crate::animation::graph::AnimationGraphSource;

    for (from, to) in [
        ("name: \"x\", default:", "name: \"y\", default:"),
        ("name: \"move\"", "name: \"act\""),
        ("name: \"locomotion\"", "name: \"move\""),
        ("states: [0]", "states: []"),
        ("states: [0]", "states: [5]"),
        ("from: Alias(0)", "from: Alias(5)"),
        ("from: Alias(0)", "from: State(5)"),
        ("speed: 2.0", "speed: NaN"),
        ("speed: 2.0", "unknown: 2.0"),
        (
            "00000000-0000-0000-0000-000000000002",
            "00000000-0000-0000-0000-000000000000",
        ),
    ] {
        assert!(
            AnimationGraphSource::from_ron(&SOURCE.replace(from, to)).is_err(),
            "{to}"
        );
    }
}

#[test]
fn child_edge_budget_rejects_a_blend_space_before_reading_its_topology() {
    let mut wire = clip_wire(CLIP);
    wire[48..52].copy_from_slice(&3_u32.to_le_bytes());
    let mut writer = Writer(wire);
    writer
        .node(&Node::Blend1D {
            parameter: 0,
            positions: vec![0.0],
            children: vec![0],
            time_sync: BlendTimeSync::Independent,
        })
        .unwrap();
    writer.byte(2);
    writer.index(0);
    writer.index(1);
    writer.tag(&SYNC, BlendTimeSync::Independent);
    // The first blend consumed one of the two edges. This blend should fail at its count.
    writer.index(2);
    assert!(matches!(
        CookedAnimationGraph::from_cooked(&writer.0),
        Err(InvalidCooked("child-edge budget exceeded"))
    ));
}

#[cfg(feature = "authoring")]
#[test]
fn authored_recursion_accepts_32_graph_levels_and_rejects_33() {
    use crate::animation::graph::{AnimationGraphSource, definition::MAX_DEPTH};

    let mut node = format!(r#"Clip((clip: Asset("{}")))"#, CLIP.source_id());
    let wrap = |node: &str| format!(r#"Blend1D((parameter: "x", samples: [(0.0, {node})]))"#);
    for _ in 1..MAX_DEPTH {
        node = wrap(&node);
    }
    let source = |node| {
        format!(r#"AnimationGraph(parameters: [(name: "x", default: Float(0.0))], root: {node})"#)
    };
    assert!(AnimationGraphSource::from_ron(&source(&node)).is_ok());
    assert!(matches!(
        AnimationGraphSource::from_ron(&source(&wrap(&node))),
        Err(AnimationGraphError::InvalidGraph(_))
    ));
}

#[cfg(feature = "cook")]
#[test]
fn authored_bone_mask_rejects_duplicate_joint_ids() {
    use crate::animation::graph::AnimationGraphSource;

    let joint = "00000000-0000-0000-0000-000000000003";
    let source = SOURCE.replace(
        &format!(r#""{joint}": 1.0"#),
        &format!(r#""{joint}": 1.0, "{joint}": 0.5"#),
    );
    let error = AnimationGraphSource::from_ron(&source).unwrap_err();
    assert!(matches!(error, AnimationGraphError::Source(_)));
    assert!(
        error
            .to_string()
            .contains(&format!("duplicate bone mask joint {joint}"))
    );
}
