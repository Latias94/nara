use super::*;
use nara_core::Vec2;
use nara_editor_core::EditorCommand;
use nara_scene::authoring::SceneEntity;

#[test]
fn authored_order_rest_survives_fractional_preview_rewind_and_replay() {
    let (_copy, mut ws) = crate::workspace::fixture();
    let owner = ws.create(Vec2::ZERO, None, None).unwrap();
    let target = ws.create(Vec2::ONE, None, None).unwrap();
    let rest = RenderOrder2d {
        layer: 4,
        sub_order: 7.,
        y_sort_offset: Some(2.),
        sort_group: Some(3),
    };
    for entity in [owner, target] {
        let mut row = SceneEntity::new(entity, "Ordered preview");
        row.set(&Transform::IDENTITY).unwrap();
        row.set(&rest).unwrap();
        assert!(ws.apply(EditorCommand::Delete(vec![entity])));
        assert!(ws.apply(EditorCommand::Create(row)));
    }
    ws.select([owner]);
    let graph = EditableAnimationGraph::from_ron(r#"AnimationGraph(
        parameters: [(name: "show", default: Bool(false))],
        root: StateMachine((initial: 0, states: [
            (name: "idle", node: Clip((clip: Asset("00000000-0000-0000-0000-000000000001")))),
            (name: "show", node: Clip((clip: Asset("00000000-0000-0000-0000-000000000002")))),
        ], transitions: [(from: State(0), to: 1, conditions: [Bool(parameter: "show", value: true)])])),
    )"#).unwrap();
    let assets = graph.to_source().unwrap().clip_dependencies().to_vec();
    let idle = PropertyAnimationClip::from_ron("(duration_ns:100000000,tracks:[])").unwrap();
    let show = PropertyAnimationClip::from_ron(&format!(
        r#"(duration_ns:100000000, tracks:[
        (component:"nara.RenderOrder2d",path:"layer",keyframes:[(time_ns:0,value:I64(9))]),
        (target_child:Some("{target}"),component:"nara.RenderOrder2d",path:"sub_order",keyframes:[
            (time_ns:0,value:F32(2.0)),(time_ns:100000000,value:F32(12.0))]),
    ])"#
    ))
    .unwrap();
    let mut rig = PreviewRig {
        clips: [(assets[0], idle), (assets[1], show)].into(),
        ..Default::default()
    };
    assert!(
        !bind_render_order_rest(ws.session(), &mut rig)
            .unwrap()
            .is_empty()
    );
    assert_eq!(rig.owner_render_order_rest, Some(rest));
    assert_eq!(rig.render_order_rest[&target], rest);
    let mut preview = AnimationGraphPreviewSession::new(&graph, rig).unwrap();
    preview.select_bone(Some(target)).unwrap();
    assert_eq!(
        preview.snapshot().bone_pose.unwrap().local_render_order_2d,
        Some(rest)
    );
    preview.scrub(Duration::from_millis(10)).unwrap();
    preview
        .set_parameter("show", AnimParam::Bool(true))
        .unwrap();
    preview.scrub(Duration::from_millis(28)).unwrap();
    let forward = preview.snapshot().bone_pose.unwrap();
    let sampled = forward.local_render_order_2d.unwrap();
    assert!((2.0..4.0).contains(&sampled.sub_order));
    assert_eq!(sampled.layer, rest.layer);
    assert_eq!(sampled.sort_group, rest.sort_group);
    preview.scrub(Duration::ZERO).unwrap();
    assert_eq!(
        preview.snapshot().bone_pose.unwrap().local_render_order_2d,
        Some(rest)
    );
    preview.play();
    preview.advance(Duration::from_millis(28)).unwrap();
    assert_eq!(preview.snapshot().bone_pose.unwrap(), forward);
}

#[test]
fn authored_orderless_target_is_not_given_a_synthetic_order() {
    let (_copy, mut ws) = crate::workspace::fixture();
    let owner = ws.create(Vec2::ZERO, None, None).unwrap();
    let clip = PropertyAnimationClip::from_ron(&format!(r#"(duration_ns:100000000, tracks:[
        (component:"nara.RenderOrder2d",path:"layer",keyframes:[(time_ns:0,value:I64(9))]),
        (target_child:Some("{owner}"),component:"nara.RenderOrder2d",path:"sub_order",keyframes:[(time_ns:0,value:F32(2.0))]),
        (target_child:Some("00000000-0000-4000-8000-000000000099"),component:"nara.RenderOrder2d",path:"sub_order",keyframes:[(time_ns:0,value:F32(3.0))]),
    ])"#)).unwrap();
    let mut rig = PreviewRig {
        clips: [(
            nara_asset::AssetProductRef::primary(
                "00000000-0000-0000-0000-000000000001".parse().unwrap(),
            ),
            clip,
        )]
        .into(),
        ..Default::default()
    };
    assert!(
        !bind_render_order_rest(ws.session(), &mut rig)
            .unwrap()
            .is_empty()
    );
    assert_eq!(rig.owner_render_order_rest, None);
    assert!(rig.render_order_rest.is_empty());
}

#[test]
fn prefab_targets_without_player_scope_share_owner_and_match_source_mask() {
    use nara_editor_core::{EditorDocument, EditorRegistry};
    use nara_scene::authoring::{PrefabInstance, SceneDocument, builtin_component_schemas};
    let owner = "e66193e0-2e80-4a44-934a-08330b93cb77".parse().unwrap();
    let root = "e66193e0-2e80-4a44-934a-08330b93cb76".parse().unwrap();
    let child = "e66193e0-2e80-4a44-934a-08330b93cb75".parse().unwrap();
    let mut doc = SceneDocument::new("97270f99-fd97-483f-a605-a1e7acaea745".parse().unwrap());
    let mut prefab = SceneDocument::new("984b4fef-996d-4cfc-b84a-3cd00a0a8209".parse().unwrap());
    let asset = nara_core::AssetId::try_from_uuid(prefab.id.as_uuid()).unwrap();
    let mut instance = SceneEntity::new(owner, "Instance");
    instance.prefab = Some(PrefabInstance::new(asset));
    doc.entities.push(instance);
    for (id, parent, sub_order) in [(root, None, 7.), (child, Some(root), 4.)] {
        let mut row = SceneEntity::new(id, "Ordered");
        row.parent = parent;
        row.set(&RenderOrder2d {
            sub_order,
            ..Default::default()
        })
        .unwrap();
        prefab.entities.push(row);
    }
    let registry =
        EditorRegistry::new(builtin_component_schemas().unwrap(), Default::default()).unwrap();
    let mut session = EditorSession::new(EditorDocument::new(doc).unwrap(), registry);
    session.set_prefabs([(asset, prefab)].into()).unwrap();
    session.selection_mut().replace([owner]);
    let graph = EditableAnimationGraph::from_ron(&format!(
        r#"AnimationGraph(root:AddLayer((
        base:Clip((clip:Asset("00000000-0000-0000-0000-000000000001"))),
        layer:Clip((clip:Asset("00000000-0000-0000-0000-000000000002"))),
        mask:Some((joints:{{"{root}":1.0}})),mode:Override,weight:Constant(0.5))))"#
    ))
    .unwrap();
    let clips = graph.to_source().unwrap().clip_dependencies().to_vec();
    let mut rig = PreviewRig::default();
    rig.clips.insert(clips[0],PropertyAnimationClip::from_ron(&format!(r#"(duration_ns:100000000,tracks:[
        (component:"nara.RenderOrder2d",path:"sub_order",keyframes:[(time_ns:0,value:F32(20.0))]),
        (target_child:Some("{child}"),component:"nara.RenderOrder2d",path:"layer",keyframes:[(time_ns:0,value:I64(2))])])"#)).unwrap());
    rig.clips.insert(clips[1],PropertyAnimationClip::from_ron(&format!(r#"(duration_ns:100000000,tracks:[
        (target_child:Some("{root}"),component:"nara.RenderOrder2d",path:"sub_order",keyframes:[(time_ns:0,value:F32(12.0))])])"#)).unwrap());
    let bindings = bind_render_order_rest(&session, &mut rig).unwrap();
    assert_eq!(rig.render_order_rest[&child].sub_order, 4.);
    assert_eq!(rig.owner_render_order_rest.unwrap().sub_order, 7.);
    assert!(!rig.render_order_rest.contains_key(&root));
    let aliases = bindings
        .iter()
        .filter(|b| b.owner_alias)
        .filter_map(|b| b.target)
        .collect();
    let projected = nara_editor_core::bind_preview_owner(&graph, &mut rig, &aliases).unwrap();
    assert_eq!(rig.clips[&clips[1]].tracks()[0].target_child, None);
    let EditableNode::AddLayer {
        mask: Some(mask), ..
    } = &projected.root
    else {
        panic!()
    };
    assert_eq!(mask.weight(None), 1.);
    assert_eq!(mask.weight(Some(root)), 1.);
    AnimationGraphPreviewSession::new(&projected, rig).unwrap();
}

#[test]
fn failed_owner_retries_and_unrelated_revisions_preserve_transport_and_dispatch() {
    use std::fs;
    let (copy, ws) = crate::workspace::fixture();
    drop(ws);
    let assets = copy.path().join("assets");
    fs::write(assets.join("review.anim.ron.meta"),r#"AssetMeta(id:"919617ea-c89c-4f83-9cce-b084de435a83",importer:"nara.property-animation",settings:())"#).unwrap();
    fs::write(assets.join("review.anim.ron"),r#"(duration_ns:1000000000,tracks:[(component:"nara.RenderOrder2d",path:"layer",keyframes:[(time_ns:0,value:I64(9))])])"#).unwrap();
    fs::write(assets.join("review.animgraph.ron.meta"),r#"AssetMeta(id:"919617ea-c89c-4f83-9cce-b084de435a84",importer:"nara.animation-graph",settings:())"#).unwrap();
    fs::write(assets.join("review.animgraph.ron"),r#"AnimationGraph(parameters:[(name:"on",default:Bool(false))],root:Clip((clip:Asset("919617ea-c89c-4f83-9cce-b084de435a83"))))"#).unwrap();
    let mut ws = Workspace::open(
        copy.path(),
        nara_project::workflow::ProjectTrust::Untrusted,
        None,
    )
    .unwrap();
    let owner = ws.create(Vec2::ZERO, None, None).unwrap();
    let other = ws.create(Vec2::ONE, None, None).unwrap();
    let mut row = SceneEntity::new(owner, "Ordered preview");
    row.set(&Transform::IDENTITY).unwrap();
    row.set(&RenderOrder2d::default()).unwrap();
    assert!(ws.apply(EditorCommand::Delete(vec![owner])));
    assert!(ws.apply(EditorCommand::Create(row)));
    ws.select([]);
    ws.selected_asset = Some(VfsPath::new("review.animgraph.ron").unwrap());
    let mut store = DataStore::new();
    update(&ws, &mut store, 0., None);
    assert_eq!(
        crate::panels::get_bool(&store, "nara.anim.visible"),
        Some(false)
    );
    ws.select([owner]);
    update(&ws, &mut store, 0., Some("param/0"));
    assert_eq!(
        crate::panels::get_bool(&store, "nara.anim.visible"),
        Some(true),
        "{:?}",
        get_str(&store, "nara.timeline.error")
    );
    update(&ws, &mut store, 0., Some("next"));
    assert!(ws.apply(EditorCommand::Rename {
        entity: other,
        name: "Unrelated".into()
    }));
    update(&ws, &mut store, 0., Some("next"));
    assert_eq!(get_str(&store, "nara.timeline.clock"), Some("20.00 ms"));
    PANELS.with_borrow(|panels| {
        assert_eq!(
            panels
                .last()
                .unwrap()
                .1
                .controller
                .as_ref()
                .unwrap()
                .snapshot()
                .unwrap()
                .parameters["on"],
            Some(AnimParam::Bool(true))
        )
    });
    assert!(ws.apply(EditorCommand::SetField {
        entities: vec![owner],
        component: nara_reflect::ComponentTypeId::new("nara.RenderOrder2d"),
        path: "sub_order".parse().unwrap(),
        value: nara_reflect::ComponentValue::f64(7.).unwrap()
    }));
    update(&ws, &mut store, 0., Some("next"));
    assert_eq!(get_str(&store, "nara.timeline.clock"), Some("10.00 ms"));
}
