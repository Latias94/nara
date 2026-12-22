use nara_core::{Affine3A, AssetId, DocumentId, EntityUuid, Quat, Vec2, Vec3, vfs::VfsPath};
use nara_editor_core::{EditorCommand, EditorDocument, EditorError, EditorRegistry, EditorSession};
use nara_editor_viewport::viewport::{Gizmo2D, GizmoDelta2D, GizmoSelection2D, WorldPoint};
use nara_reflect::{
    ComponentCapability, ComponentFieldId, ComponentFieldPath, ComponentFieldSchema,
    ComponentSchema, ComponentSchemaCatalog, ComponentSchemaVersion, ComponentTypeId,
    ComponentValue, ComponentValueKind,
};
use nara_scene::{
    authoring::{
        PrefabInstance, SceneAssetRecord, SceneComponent, SceneDocument, SceneEntity,
        builtin_component_schemas, prefab::PrefabError,
    },
    spatial::Transform,
};

fn id(n: u64) -> EntityUuid {
    format!("fc46193e-2e80-4a44-934a-{n:012x}").parse().unwrap()
}

fn document() -> SceneDocument {
    SceneDocument::new(
        "97270f99-fd97-483f-a605-a1e7acaea745"
            .parse::<DocumentId>()
            .unwrap(),
    )
}

fn prefab_asset(number: u64, hint: &str) -> SceneAssetRecord {
    SceneAssetRecord {
        id: AssetId::try_from_uuid(id(number).as_uuid()).unwrap(),
        hint: VfsPath::new(hint).unwrap(),
    }
}

fn prefab_mount(number: u64, asset: AssetId) -> SceneEntity {
    let mut row = SceneEntity::new(id(number), format!("Instance {number}"));
    row.prefab = Some(PrefabInstance::new(asset));
    row
}

fn scene_row(scene: &SceneDocument, entity: EntityUuid) -> &SceneEntity {
    scene.entities.iter().find(|row| row.id == entity).unwrap()
}

fn component() -> ComponentTypeId {
    ComponentTypeId::new("night_relay.RunRules")
}

fn field() -> ComponentFieldPath {
    ComponentFieldPath::from_fields(["shield"])
}

fn registry() -> EditorRegistry {
    registry_with(rules_schema(
        ComponentSchemaVersion::ONE,
        ComponentValueKind::U64,
    ))
}

fn rules_schema(version: ComponentSchemaVersion, kind: ComponentValueKind) -> ComponentSchema {
    ComponentSchema::new(component(), "Run Rules", version)
        .with_capabilities(ComponentCapability::SCENE_AUTHORING)
        .with_fields([ComponentFieldSchema::required(
            ComponentFieldId::new("shield"),
            "Shield",
            field(),
            kind,
        )
        .with_capabilities(ComponentCapability::SCENE_AUTHORING)])
}

fn registry_with(schema: ComponentSchema) -> EditorRegistry {
    EditorRegistry::new(
        builtin_component_schemas().unwrap(),
        ComponentSchemaCatalog::from_components([schema]).unwrap(),
    )
    .unwrap()
}

fn actor(n: u64, value: u64) -> SceneEntity {
    let mut row = SceneEntity::new(id(n), format!("Actor {n}"));
    row.components.insert(
        component(),
        SceneComponent::known(
            ComponentSchemaVersion::ONE,
            ComponentValue::map([("shield", ComponentValue::U64(value))]),
        ),
    );
    row.set(&Transform::from_xy(n as f32, 0.0)).unwrap();
    row
}

#[test]
fn gizmo_applies_one_world_space_edit_across_selected_roots() {
    let mut scene = document();
    let mut separate = actor(1, 1);
    let outer = Transform {
        translation: Vec3::new(8.0, 0.0, 0.0),
        rotation: Quat::from_rotation_z(std::f32::consts::FRAC_PI_2),
        scale: Vec3::new(2.0, 1.0, 1.0),
    };
    separate.parent = Some(id(4));
    separate.set(&Transform::from_xy(2.0, 0.0)).unwrap();
    let mut inherited = actor(2, 1);
    inherited.parent = Some(id(5));
    let mut pivot = actor(3, 1);
    pivot.set(&Transform::from_xy(10.0, 0.0)).unwrap();
    let mut other_parent = actor(4, 1);
    other_parent.set(&outer).unwrap();
    let mut middle = actor(5, 1);
    middle.parent = Some(id(3));
    scene.entities = vec![separate, inherited, pivot, other_parent, middle];
    let mut session = EditorSession::new(EditorDocument::new(scene).unwrap(), registry());
    session.selection_mut().replace([id(1), id(2), id(3)]);
    let gizmo = Gizmo2D::new(WorldPoint(Vec2::new(10.0, 0.0)), 0.0).unwrap();
    let begin = |session: &mut EditorSession| {
        GizmoSelection2D::begin(session, gizmo, |parent| {
            assert_eq!(parent, id(4));
            Some(outer.affine())
        })
        .unwrap()
        .unwrap()
    };
    let transform = |session: &EditorSession, entity| {
        session
            .preview_scene()
            .entities
            .iter()
            .find(|row| row.id == entity)
            .unwrap()
            .typed::<Transform>()
            .unwrap()
            .unwrap()
    };
    let assert_position = |session: &EditorSession, entity, expected: Vec2| {
        let local = transform(session, entity).translation;
        let world = if entity == id(1) {
            outer.affine().transform_point3(local).truncate()
        } else {
            local.truncate()
        };
        assert!(
            world.abs_diff_eq(expected, 0.0001),
            "{world:?} vs {expected:?}"
        );
    };

    let mut selection = begin(&mut session);
    for distance in [Vec2::new(1.0, 0.0), Vec2::new(4.0, -2.0)] {
        assert!(
            selection
                .apply(&mut session, GizmoDelta2D::Translation(distance))
                .unwrap()
        );
    }
    assert!(selection.commit(&mut session));
    assert_position(&session, id(1), Vec2::new(12.0, 2.0));
    assert_position(&session, id(3), Vec2::new(14.0, -2.0));
    assert_eq!(transform(&session, id(2)), Transform::from_xy(2.0, 0.0));
    assert!(session.undo().unwrap());
    assert!(!session.can_undo());
    assert_position(&session, id(1), Vec2::new(8.0, 4.0));
    assert_position(&session, id(3), Vec2::new(10.0, 0.0));

    let mut selection = begin(&mut session);
    assert!(
        selection
            .apply(
                &mut session,
                GizmoDelta2D::Rotation(std::f32::consts::FRAC_PI_2)
            )
            .unwrap()
    );
    assert_position(&session, id(1), Vec2::new(6.0, -2.0));
    assert_position(&session, id(3), Vec2::new(10.0, 0.0));
    assert!((transform(&session, id(1)).z_angle() - std::f32::consts::FRAC_PI_2).abs() < 0.0001);
    assert!(selection.cancel(&mut session));

    let mut selection = begin(&mut session);
    let factors = Vec2::new(2.0, 0.5);
    assert!(
        selection
            .apply(&mut session, GizmoDelta2D::Scale(factors))
            .unwrap()
    );
    assert_position(&session, id(1), Vec2::new(6.0, 2.0));
    assert_position(&session, id(3), Vec2::new(10.0, 0.0));
    assert!(
        transform(&session, id(1))
            .scale
            .abs_diff_eq(Vec3::new(0.5, 2.0, 1.0), 0.0001)
    );
    assert!(
        transform(&session, id(3))
            .scale
            .truncate()
            .abs_diff_eq(factors, 0.0001)
    );
    assert!(selection.cancel(&mut session));
    assert_position(&session, id(1), Vec2::new(8.0, 4.0));
}

#[test]
fn local_gizmo_ticks_keep_authored_and_preview_tables_and_roll_back_failed_batches() {
    let asset = prefab_asset(104, "prop.prefab.ron");
    let mut source = document();
    source.entities.push(actor(11, 5));
    let mut child = actor(2, 2);
    child.parent = Some(id(1));
    let mut scene = document();
    scene.assets.insert("prop".into(), asset.clone());
    scene.entities = vec![
        actor(1, 1),
        child,
        SceneEntity::new(id(3), "No rules"),
        prefab_mount(4, asset.id),
    ];
    let mut session = EditorSession::new(EditorDocument::new(scene.clone()).unwrap(), registry());
    let rename = |name: &str| EditorCommand::Rename {
        entity: id(2),
        name: name.into(),
    };
    assert!(matches!(
        session.apply(rename("Pending prefab")),
        Err(EditorError::Prefab(PrefabError::Load { asset: missing, .. })) if missing == asset.id
    ));
    assert_eq!(session.document().scene(), &scene);
    session.set_prefabs([(asset.id, source)].into()).unwrap();
    let baseline = session.preview_scene().clone();
    let storage = |session: &EditorSession| {
        (
            session.document().scene().entities.as_ptr(),
            session.preview_scene().entities.as_ptr(),
            scene_row(session.preview_scene(), id(4)).name.as_ptr(),
        )
    };
    let before = storage(&session);
    assert!(
        !session
            .apply(EditorCommand::Batch(vec![
                rename("Temporary name"),
                EditorCommand::Batch(vec![rename("Actor 2")]),
            ]))
            .unwrap()
    );
    assert!(!session.can_undo());

    session.selection_mut().replace([id(2)]);
    let gizmo = Gizmo2D::new(WorldPoint(Vec2::ZERO), 0.0).unwrap();
    let mut selected = GizmoSelection2D::begin(&mut session, gizmo, |_| Some(Affine3A::IDENTITY))
        .unwrap()
        .unwrap();
    let gesture = session.gizmo_lease().unwrap().gesture().clone();
    for distance in [1.0, 2.0, 3.0] {
        assert!(
            selected
                .apply(&mut session, GizmoDelta2D::Translation(Vec2::X * distance))
                .unwrap()
        );
        assert_eq!(storage(&session), before);
    }
    let committed_tick = session.preview_scene().clone();
    assert!(matches!(
        session.apply_gesture(
            &gesture,
            EditorCommand::SetField {
                entities: vec![id(2), id(3)],
                component: component(),
                path: field(),
                value: ComponentValue::U64(9),
            }
        ),
        Err(EditorError::GizmoLeaseScope)
    ));
    assert_eq!(session.preview_scene(), &committed_tick);
    let authored = scene_row(session.document().scene(), id(2));
    assert_eq!(authored, scene_row(&committed_tick, id(2)));
    assert!(selected.commit(&mut session));
    assert!(session.undo().unwrap());
    assert!(!session.can_undo());
    assert_eq!(session.preview_scene(), &baseline);
    assert!(session.redo().unwrap());
    assert_eq!(session.preview_scene(), &committed_tick);

    let gesture = session.begin_gesture().unwrap();
    assert!(
        matches!(session.apply_gesture(&gesture,EditorCommand::SetField {
            entities: vec![id(2), id(3)],component:component(),path:field(),value:ComponentValue::U64(9),
        }),Err(EditorError::MissingComponent { entity, .. }) if entity == id(3))
    );
    assert_eq!(session.preview_scene(), &committed_tick);
    assert!(session.apply_gesture(&gesture, rename("Rollback")).unwrap());
    assert!(session.cancel_gesture(&gesture));
    assert_eq!(session.preview_scene(), &committed_tick);
}

#[test]
fn gizmo_2d_rejects_read_only_and_missing_inherited_transforms_before_leasing() {
    use nara_editor_viewport::viewport_common::GizmoTransformError;
    let gizmo = Gizmo2D::new(WorldPoint(Vec2::ZERO), 0.0).unwrap();
    let mut scene = document();
    scene.entities.push(actor(1, 1));
    let readonly = EditorRegistry::new(
        [ComponentSchema::new(
            ComponentTypeId::new(<Transform as nara_reflect::Schema>::COMPONENT_ID),
            "Transform",
            ComponentSchemaVersion::ONE,
        )],
        ComponentSchemaCatalog::default(),
    )
    .unwrap();
    let mut session = EditorSession::new(EditorDocument::new(scene).unwrap(), readonly);
    session.selection_mut().replace([id(1)]);
    assert!(matches!(
        GizmoSelection2D::begin(&mut session, gizmo, |_| panic!()),
        Err(GizmoTransformError::Editor(EditorError::ReadOnlyComponent(
            _
        )))
    ));
    assert!(!session.gesture_active());
    let asset = prefab_asset(104, "prop.prefab.ron");
    let mut source = document();
    let mut child = SceneEntity::new(id(12), "child");
    child.parent = Some(id(11));
    source.entities = vec![actor(11, 5), child];
    let mut scene = document();
    scene.assets.insert("prop".into(), asset.clone());
    scene.entities.push(prefab_mount(1, asset.id));
    let mut session = EditorSession::new(EditorDocument::new(scene).unwrap(), registry());
    session.set_prefabs([(asset.id, source)].into()).unwrap();
    let child = session
        .preview_scene()
        .entities
        .iter()
        .find(|row| row.parent == Some(id(1)))
        .unwrap()
        .id;
    session.selection_mut().replace([child]);
    assert!(matches!(
        GizmoSelection2D::begin(&mut session, gizmo, |_| panic!()),
        Err(GizmoTransformError::Editor(
            EditorError::InheritedPrefabChild
        ))
    ));
    assert!(!session.gesture_active());
}

#[test]
fn abandoned_or_stale_2d_gizmo_cannot_modify_another_gesture() {
    let mut scene = document();
    scene.entities.push(actor(1, 1));
    let mut session = EditorSession::new(EditorDocument::new(scene.clone()).unwrap(), registry());
    session.selection_mut().replace([id(1)]);
    let gizmo = Gizmo2D::new(WorldPoint(Vec2::ZERO), 0.0).unwrap();
    let begin = |s: &mut EditorSession| {
        GizmoSelection2D::begin(s, gizmo, |_| panic!())
            .unwrap()
            .unwrap()
    };
    let delta = GizmoDelta2D::Translation(Vec2::X);
    let mut selection = begin(&mut session);
    assert!(selection.apply(&mut session, delta).unwrap());
    assert!(!selection.apply(&mut session, delta).unwrap());
    drop(selection);
    let mut stale = begin(&mut session);
    assert_eq!(session.document().scene(), &scene);
    let owner = session.gizmo_lease().unwrap().gesture().clone();
    session.cancel_gesture(&owner);
    let fresh = begin(&mut session);
    assert!(matches!(
        stale.apply(&mut session, delta),
        Err(
            nara_editor_viewport::viewport_common::GizmoTransformError::Editor(
                EditorError::StaleGesture
            )
        )
    ));
    assert!(!stale.cancel(&mut session));
    assert!(session.gesture_active());
    assert!(!fresh.commit(&mut session));
}
