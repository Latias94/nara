use std::{collections::BTreeMap, path::PathBuf};

use nara_core::{AssetId, DocumentId, EntityUuid, vfs::VfsPath};
use nara_editor_core::{
    EditorCommand, EditorDocument, EditorError, EditorRegistry, EditorSession, PrefabApplyWorkspace,
};
use nara_reflect::{
    ComponentCapability, ComponentFieldId, ComponentFieldSchema, ComponentSchema,
    ComponentSchemaCatalog, ComponentSchemaVersion, ComponentTypeId, ComponentValue,
    ComponentValueKind,
};
use nara_scene::authoring::{
    PrefabInstance, RawRon, SceneAssetRecord, SceneComponent, SceneDocument, SceneEntity,
    UnknownComponent, prefab::PrefabOverridePath,
};

fn entity(number: u32) -> EntityUuid {
    format!("5d73281d-60fb-47c2-af67-{number:012x}")
        .parse()
        .unwrap()
}

fn document(number: u32) -> SceneDocument {
    SceneDocument::new(DocumentId::try_from_uuid(entity(number).as_uuid()).unwrap())
}

fn asset(number: u32, hint: &str) -> SceneAssetRecord {
    SceneAssetRecord {
        id: AssetId::try_from_uuid(entity(number).as_uuid()).unwrap(),
        hint: VfsPath::new(hint).unwrap(),
    }
}

fn insert_opaque_component(row: &mut SceneEntity, payload: &str) -> ComponentTypeId {
    let component = ComponentTypeId::new("third_party.Lamp");
    row.components.insert(
        component.clone(),
        SceneComponent::Unknown(UnknownComponent {
            type_id: component.clone(),
            version: ComponentSchemaVersion(27),
            raw: RawRon::from_ron(payload).unwrap(),
        }),
    );
    component
}

struct SavedScene {
    _directory: tempfile::TempDir,
    path: PathBuf,
    session: EditorSession,
    external: SceneDocument,
}

impl SavedScene {
    fn with_redo(command: EditorCommand) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("lamp.scene.ron");
        let mut scene = document(10);
        scene.entities = ["Lamp", "Room"]
            .into_iter()
            .enumerate()
            .map(|(index, name)| SceneEntity::new(entity(index as u32 + 1), name))
            .collect();
        scene.write(&path).unwrap();
        let mut session = EditorSession::new(
            EditorDocument::open(&path).unwrap(),
            EditorRegistry::default(),
        );
        assert!(session.apply(command).unwrap());
        assert!(session.undo().unwrap());
        assert!(!session.is_dirty());
        Self {
            _directory: directory,
            path,
            session,
            external: scene,
        }
    }

    fn with_rename_redo() -> Self {
        Self::with_redo(EditorCommand::Rename {
            entity: entity(1),
            name: "Desk Lamp".into(),
        })
    }

    fn reload(&mut self) {
        self.external.write(&self.path).unwrap();
        let disk = EditorDocument::open(&self.path).unwrap();
        assert!(
            self.session
                .reload_sources(Some(disk), BTreeMap::new())
                .unwrap()
        );
        assert!(!self.session.is_dirty());
    }

    fn save_and_reopen(&mut self) -> SceneDocument {
        self.session.save().unwrap();
        SceneDocument::read(&self.path).unwrap()
    }
}

#[test]
fn redo_preserves_an_external_edit_to_another_entity() {
    let mut fixture = SavedScene::with_rename_redo();
    fixture.external.entities[1].name = "Dining Room".into();
    fixture.reload();
    assert!(fixture.session.redo().unwrap());
    let reopened = fixture.save_and_reopen();
    assert_eq!(reopened.entities[0].name, "Desk Lamp");
    assert_eq!(reopened.entities[1], fixture.external.entities[1]);
}

#[test]
fn redo_and_undo_preserve_an_external_reparent_on_the_renamed_row() {
    let mut fixture = SavedScene::with_rename_redo();
    fixture.external.entities[0].parent = Some(entity(2));
    fixture.reload();
    assert!(fixture.session.redo().unwrap());
    let reopened = fixture.save_and_reopen();
    assert_eq!(reopened.entities[0].name, "Desk Lamp");
    assert_eq!(reopened.entities[0].parent, Some(entity(2)));

    assert!(fixture.session.undo().unwrap());
    let reopened = fixture.save_and_reopen();
    assert_eq!(reopened.entities[0].name, "Lamp");
    assert_eq!(reopened.entities[0].parent, Some(entity(2)));
    assert_eq!(reopened, fixture.external);
}

#[test]
fn redo_preserves_the_exact_opaque_component_payload_on_the_renamed_row() {
    let mut fixture = SavedScene::with_rename_redo();
    let payload = "/* retain these bytes */ Fixture(0x0a, [1,  2])";
    let id = insert_opaque_component(&mut fixture.external.entities[0], payload);
    fixture.reload();
    assert!(fixture.session.redo().unwrap());
    let reopened = fixture.save_and_reopen();
    assert_eq!(reopened.entities[0].name, "Desk Lamp");
    assert!(matches!(
        &reopened.entities[0].components[&id],
        SceneComponent::Unknown(component) if component.raw.as_ron() == payload
    ));
}

#[test]
fn reload_discards_a_rename_redo_for_an_externally_deleted_entity() {
    let mut fixture = SavedScene::with_rename_redo();
    fixture.external.entities.remove(0);
    fixture.reload();
    assert!(!fixture.session.can_redo());
    assert!(!fixture.session.redo().unwrap());
    assert_eq!(fixture.save_and_reopen(), fixture.external);
}

#[test]
fn explicit_redo_wins_a_same_field_conflict_and_undo_restores_the_external_value() {
    let mut fixture = SavedScene::with_rename_redo();
    fixture.external.entities[0].name = "External Lamp".into();
    fixture.external.entities[0].parent = Some(entity(2));
    fixture.reload();
    assert!(fixture.session.redo().unwrap());
    let reopened = fixture.save_and_reopen();
    assert_eq!(reopened.entities[0].name, "Desk Lamp");
    assert_eq!(reopened.entities[0].parent, Some(entity(2)));
    assert!(fixture.session.undo().unwrap());
    assert_eq!(fixture.save_and_reopen(), fixture.external);
}

#[test]
fn redo_merges_asset_bindings_by_alias() {
    let local = asset(31, "desk.png");
    let external = asset(32, "room.png");
    let mut fixture = SavedScene::with_redo(EditorCommand::DeclareAsset(local.clone()));
    fixture
        .external
        .assets
        .insert("room".into(), external.clone());
    fixture.reload();
    assert!(fixture.session.redo().unwrap());
    assert_eq!(
        fixture.save_and_reopen().assets,
        BTreeMap::from([("desk".into(), local), ("room".into(), external)])
    );
    assert!(fixture.session.undo().unwrap());
    assert_eq!(fixture.save_and_reopen(), fixture.external);
}

fn light_component() -> ComponentTypeId {
    ComponentTypeId::new("example.Light")
}

fn light(level: u64) -> SceneComponent {
    SceneComponent::known(
        ComponentSchemaVersion::ONE,
        ComponentValue::map([
            ("level", ComponentValue::U64(level)),
            ("range", ComponentValue::U64(5)),
        ]),
    )
}

fn paired_redo_after_reload(source_already_satisfied: bool) {
    let capabilities = ComponentCapability::SCENE_AUTHORING;
    let schema = ComponentSchema::new(light_component(), "Light", ComponentSchemaVersion::ONE)
        .with_capabilities(capabilities)
        .with_fields(["level", "range"].map(|field| {
            ComponentFieldSchema::required(
                ComponentFieldId::new(field),
                field,
                field.parse().unwrap(),
                ComponentValueKind::U64,
            )
            .with_capabilities(capabilities)
        }));
    let registry = EditorRegistry::new(
        [],
        ComponentSchemaCatalog::from_components([schema]).unwrap(),
    )
    .unwrap();
    let schemas = registry.catalog().components();
    let folder = tempfile::tempdir().unwrap();
    let source_path = folder.path().join("lamp.prefab.ron");
    let scene_path = folder.path().join("room.scene.ron");
    let prefab_asset = asset(33, "lamp.prefab.ron").id;

    let mut prefab = document(11);
    let mut lamp = SceneEntity::new(entity(3), "Lamp source");
    lamp.components.insert(light_component(), light(1));
    prefab.entities.push(lamp);

    let mut scene = document(12);
    let mut mount = SceneEntity::new(entity(4), "Lamp mount");
    mount.prefab = Some(PrefabInstance::new(prefab_asset));
    scene
        .entities
        .extend([mount, SceneEntity::new(entity(5), "Room")]);

    let open = |document: &SceneDocument, path| {
        document.write_with(path, schemas).unwrap();
        EditorSession::new(
            EditorDocument::open_with(path, schemas).unwrap(),
            registry.clone(),
        )
    };
    let mut workspace = PrefabApplyWorkspace::new();
    let source = workspace
        .open_prefab(prefab_asset, open(&prefab, &source_path))
        .unwrap();
    let scene = workspace.open_scene(open(&scene, &scene_path)).unwrap();
    assert!(
        workspace
            .apply(
                scene,
                EditorCommand::SetField {
                    entities: vec![entity(4)],
                    component: light_component(),
                    path: "level".parse().unwrap(),
                    value: ComponentValue::U64(2),
                }
            )
            .unwrap()
    );
    workspace.save(scene).unwrap();
    let edit = workspace
        .session(scene)
        .unwrap()
        .prefab_overrides(entity(4))
        .pop()
        .unwrap();
    let plan = workspace.prepare_prefab_apply(scene, &edit).unwrap();
    workspace.confirm_prefab_apply(plan).unwrap();
    assert!(workspace.undo(scene).unwrap());
    assert!(!workspace.session(source).unwrap().is_dirty());
    assert!(!workspace.session(scene).unwrap().is_dirty());

    let mut external_source = prefab;
    external_source.entities[0].name = "External source label".into();
    insert_opaque_component(&mut external_source.entities[0], "Future(/* keep */  1)");
    if source_already_satisfied {
        external_source.entities[0]
            .components
            .insert(light_component(), light(2));
    }
    external_source.write_with(&source_path, schemas).unwrap();
    let mut external_scene = SceneDocument::read_with(&scene_path, schemas).unwrap();
    external_scene.entities[0].parent = Some(entity(5));
    let range_key = PrefabOverridePath::new([], light_component(), "range".parse().unwrap())
        .unwrap()
        .canonical_key(registry.catalog());
    external_scene.entities[0]
        .prefab
        .as_mut()
        .unwrap()
        .overrides
        .insert(range_key.clone(), RawRon::from_ron("7").unwrap());
    external_scene.write_with(&scene_path, schemas).unwrap();

    assert!(workspace.reload_document(source).unwrap());
    let revisions = [source, scene].map(|id| workspace.session(id).unwrap().revision());
    assert!(matches!(
        workspace.redo(source),
        Err(EditorError::ExternalModification(_))
    ));
    assert_eq!(
        [source, scene].map(|id| workspace.session(id).unwrap().revision()),
        revisions
    );
    assert!(workspace.reload_document(scene).unwrap());

    assert!(workspace.redo(source).unwrap());
    assert_eq!(
        workspace.session(source).unwrap().is_dirty(),
        !source_already_satisfied
    );
    assert!(workspace.session(scene).unwrap().is_dirty());
    workspace.save(source).unwrap();
    workspace.save(scene).unwrap();
    let mut expected_source = external_source.clone();
    expected_source.entities[0]
        .components
        .insert(light_component(), light(2));
    let mut expected_scene = external_scene.clone();
    expected_scene.entities[0]
        .prefab
        .as_mut()
        .unwrap()
        .overrides
        .retain(|key, _| *key == range_key);
    assert_eq!(
        SceneDocument::read_with(&source_path, schemas).unwrap(),
        expected_source
    );
    assert_eq!(
        SceneDocument::read_with(&scene_path, schemas).unwrap(),
        expected_scene
    );

    assert!(workspace.undo(scene).unwrap());
    assert_eq!(
        workspace.session(source).unwrap().document().scene(),
        &external_source
    );
    assert_eq!(
        workspace.session(scene).unwrap().document().scene(),
        &external_scene
    );
}

#[test]
fn paired_redo_and_undo_preserve_external_edits_to_both_documents() {
    paired_redo_after_reload(false);
}

#[test]
fn paired_redo_keeps_the_boundary_when_one_half_is_already_satisfied() {
    paired_redo_after_reload(true);
}
