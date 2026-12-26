use std::{collections::BTreeMap, path::PathBuf};

use nara_core::{AssetId, DocumentId, EntityUuid, vfs::VfsPath};
use nara_editor_core::{
    DocumentWorkspace, EditorCommand, EditorDocument, EditorError, EditorRegistry, EditorSession,
};
use nara_reflect::{
    AssetReferenceDemand, ComponentCapability, ComponentFieldId, ComponentFieldSchema,
    ComponentSchema, ComponentSchemaCatalog, ComponentSchemaVersion, ComponentTypeId,
    ComponentValue, ComponentValueKind, ComponentValueShape,
};
use nara_scene::authoring::{
    PrefabInstance, RawRon, SceneAssetRecord, SceneComponent, SceneDocument, SceneEntity,
    UnknownComponent,
    prefab::{PrefabOverridePath, encode_override_value},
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
        let mut scene = document(10);
        scene.entities = ["Lamp", "Room"]
            .into_iter()
            .enumerate()
            .map(|(index, name)| SceneEntity::new(entity(index as u32 + 1), name))
            .collect();
        let mut saved = Self::open(scene, EditorRegistry::default());
        saved.queue_redo(command);
        saved
    }

    fn open(external: SceneDocument, registry: EditorRegistry) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("lamp.scene.ron");
        let schemas = registry.catalog().components();
        external.write_with(&path, schemas).unwrap();
        let session =
            EditorSession::new(EditorDocument::open_with(&path, schemas).unwrap(), registry);
        Self {
            _directory: directory,
            path,
            session,
            external,
        }
    }

    fn queue_redo(&mut self, command: EditorCommand) {
        assert!(self.session.apply(command).unwrap());
        assert!(self.session.undo().unwrap());
        assert!(!self.session.is_dirty());
    }

    fn with_rename_redo() -> Self {
        Self::with_redo(EditorCommand::Rename {
            entity: entity(1),
            name: "Desk Lamp".into(),
        })
    }

    fn reload_disk(&mut self) -> Result<bool, EditorError> {
        let schemas = self.session.registry().catalog().components();
        self.external.write_with(&self.path, schemas).unwrap();
        let disk = EditorDocument::open_with(&self.path, schemas).unwrap();
        self.session.reload_sources(Some(disk), BTreeMap::new())
    }

    fn reload(&mut self) {
        assert!(self.reload_disk().unwrap());
        assert!(!self.session.is_dirty());
    }

    fn save_and_reopen(&mut self) -> SceneDocument {
        self.session.save().unwrap();
        SceneDocument::read_with(&self.path, self.session.registry().catalog().components())
            .unwrap()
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

#[test]
fn redo_allocates_an_alias_when_the_original_binding_was_taken_on_disk() {
    let local = asset(31, "desk.png");
    let external = asset(32, "other/desk.png");
    let existing_suffix = asset(33, "desk-alt.png");
    let mut fixture = SavedScene::with_redo(EditorCommand::DeclareAsset(local.clone()));
    fixture.external.assets = BTreeMap::from([
        ("desk".into(), external.clone()),
        ("desk_2".into(), existing_suffix.clone()),
    ]);
    fixture.reload();
    assert!(fixture.session.redo().unwrap());
    assert_eq!(
        fixture.save_and_reopen().assets,
        BTreeMap::from([
            ("desk".into(), external),
            ("desk_2".into(), existing_suffix),
            ("desk_3".into(), local),
        ])
    );
    assert!(fixture.session.undo().unwrap());
    assert_eq!(fixture.save_and_reopen(), fixture.external);
}

fn light_component() -> ComponentTypeId {
    ComponentTypeId::new("example.Light")
}

fn light(level: u64, range: u64) -> SceneComponent {
    SceneComponent::known(
        ComponentSchemaVersion::ONE,
        ComponentValue::map([
            ("level", ComponentValue::U64(level)),
            ("range", ComponentValue::U64(range)),
            (
                "profile",
                ComponentValue::map([
                    ("exposure", ComponentValue::U64(1)),
                    ("contrast", ComponentValue::U64(5)),
                ]),
            ),
        ]),
    )
}

fn light_registry() -> EditorRegistry {
    let capabilities = ComponentCapability::SCENE_AUTHORING;
    let schema = ComponentSchema::new(light_component(), "Light", ComponentSchemaVersion::ONE)
        .with_capabilities(capabilities)
        .with_fields(
            [
                ("level", "level"),
                ("range", "range"),
                ("exposure", "profile.exposure"),
                ("contrast", "profile.contrast"),
            ]
            .map(|(field, path)| {
                ComponentFieldSchema::required(
                    ComponentFieldId::new(field),
                    field,
                    path.parse().unwrap(),
                    ComponentValueKind::U64,
                )
                .with_capabilities(capabilities)
            }),
        )
        .with_fields([ComponentFieldSchema::optional(
            ComponentFieldId::new("texture"),
            "Texture",
            "texture".parse().unwrap(),
            ComponentValueShape::stable_asset_ref(AssetReferenceDemand::Immediate),
        )
        .with_capabilities(capabilities)
        .with_reference_capabilities()]);
    EditorRegistry::new(
        [],
        ComponentSchemaCatalog::from_components([schema]).unwrap(),
    )
    .unwrap()
}

fn set_light(entity: EntityUuid, path: &str, value: ComponentValue) -> EditorCommand {
    EditorCommand::SetField {
        entities: vec![entity],
        component: light_component(),
        path: path.parse().unwrap(),
        value,
    }
}

fn light_field(session: &EditorSession, entity: EntityUuid, path: &str) -> ComponentValue {
    session
        .preview_scene()
        .entities
        .iter()
        .find(|row| row.id == entity)
        .unwrap()
        .components[&light_component()]
        .value()
        .unwrap()
        .read_path(&path.parse().unwrap())
        .unwrap()
}

fn lamp_scene() -> SceneDocument {
    let mut scene = document(10);
    let mut lamp = SceneEntity::new(entity(1), "Lamp");
    lamp.components.insert(light_component(), light(1, 5));
    scene.entities.push(lamp);
    scene
}

fn component_records(row: &mut SceneEntity) -> &mut BTreeMap<ComponentTypeId, SceneComponent> {
    match &mut row.prefab {
        Some(mount) => &mut mount.added_components,
        None => &mut row.components,
    }
}

#[test]
fn redo_merges_nested_fields_in_normal_and_prefab_added_components() {
    let prefab = asset(33, "fixture.prefab.ron").id;
    for added in [false, true] {
        let mut scene = lamp_scene();
        if added {
            let mut mount = PrefabInstance::new(prefab);
            mount.added_components = std::mem::take(&mut scene.entities[0].components);
            scene.entities[0].prefab = Some(mount);
        }
        let mut fixture = SavedScene::open(scene, light_registry());
        if added {
            let mut source = document(11);
            source.entities.push(SceneEntity::new(entity(3), "Source"));
            fixture
                .session
                .set_prefabs(BTreeMap::from([(prefab, source)]))
                .unwrap();
        }
        fixture.queue_redo(EditorCommand::Batch(vec![
            set_light(entity(1), "level", ComponentValue::U64(2)),
            set_light(entity(1), "profile.exposure", ComponentValue::U64(6)),
        ]));
        let mut external = light(1, 7);
        external
            .value_mut()
            .unwrap()
            .set_path(&"profile.contrast".parse().unwrap(), ComponentValue::U64(9))
            .unwrap();
        component_records(&mut fixture.external.entities[0])
            .insert(light_component(), external.clone());
        fixture.reload();
        assert!(fixture.session.redo().unwrap());
        let mut reopened = fixture.save_and_reopen();
        let changed = external.value_mut().unwrap();
        changed
            .set_path(&"level".parse().unwrap(), ComponentValue::U64(2))
            .unwrap();
        changed
            .set_path(&"profile.exposure".parse().unwrap(), ComponentValue::U64(6))
            .unwrap();
        assert_eq!(
            component_records(&mut reopened.entities[0])[&light_component()],
            external
        );
        assert!(fixture.session.undo().unwrap());
        assert_eq!(fixture.save_and_reopen(), fixture.external);
    }
}

#[test]
fn reload_rejects_redo_over_an_externally_upgraded_opaque_component() {
    let mut fixture = SavedScene::open(lamp_scene(), light_registry());
    fixture.queue_redo(set_light(entity(1), "level", ComponentValue::U64(2)));
    let revision = fixture.session.revision();
    let original = fixture.session.document().scene().clone();
    fixture.external.entities[0].components.insert(
        light_component(),
        SceneComponent::Unknown(UnknownComponent {
            type_id: light_component(),
            version: ComponentSchemaVersion(2),
            raw: RawRon::from_ron("(level: 3, range: 7, future: 12)").unwrap(),
        }),
    );
    assert!(
        matches!(fixture.reload_disk(), Err(EditorError::ReloadHistoryConflict(source))
        if matches!(&*source, EditorError::RedoComponentConflict { entity: id, component }
            if *id == entity(1) && *component == light_component()))
    );
    assert_eq!(fixture.session.revision(), revision);
    assert_eq!(fixture.session.document().scene(), &original);
    assert!(fixture.session.can_redo());
    assert!(matches!(
        fixture.session.save(),
        Err(EditorError::ExternalModification(_))
    ));
    assert_eq!(
        SceneDocument::read(&fixture.path).unwrap(),
        fixture.external
    );
}

#[test]
fn a_satisfied_local_redo_recovers_its_intent_on_the_next_reload() {
    let mut fixture = SavedScene::open(lamp_scene(), light_registry());
    fixture.queue_redo(set_light(entity(1), "level", ComponentValue::U64(2)));
    for level in [2, 3] {
        fixture.external.entities[0]
            .components
            .insert(light_component(), light(level, 7));
        fixture.reload();
        assert_eq!(fixture.session.can_redo(), level == 3);
    }
    assert!(fixture.session.redo().unwrap());
    assert_eq!(
        light_field(&fixture.session, entity(1), "level"),
        ComponentValue::U64(2)
    );
    assert!(fixture.session.undo().unwrap());
    assert_eq!(fixture.save_and_reopen(), fixture.external);
}

#[test]
fn later_redo_rewrites_a_prefab_override_to_the_reallocated_alias() {
    let registry = light_registry();
    let prefab = asset(30, "lamp.prefab.ron").id;
    let local = asset(31, "desk.png");
    let external = asset(32, "external/desk.png");
    let prefabs = BTreeMap::from([(prefab, lamp_scene())]);
    let mut scene = document(12);
    scene.entities.extend([4, 5].map(|id| {
        let mut mount = SceneEntity::new(entity(id), "Lamp mount");
        mount.prefab = Some(PrefabInstance::new(prefab));
        mount
    }));
    let mut fixture = SavedScene::open(scene, registry.clone());
    fixture.session.set_prefabs(prefabs.clone()).unwrap();
    assert!(
        fixture
            .session
            .apply(EditorCommand::DeclareAsset(local.clone()))
            .unwrap()
    );
    assert!(
        fixture
            .session
            .apply(set_light(
                entity(4),
                "texture",
                ComponentValue::AssetReference(local.id)
            ))
            .unwrap()
    );
    assert!(fixture.session.undo().unwrap());
    assert!(fixture.session.undo().unwrap());

    fixture
        .external
        .assets
        .insert("desk".into(), external.clone());
    let path = PrefabOverridePath::new([], light_component(), "texture".parse().unwrap()).unwrap();
    let raw = encode_override_value(
        &path,
        &ComponentValue::AssetReference(external.id),
        registry.catalog(),
        &fixture.external.assets,
    )
    .unwrap();
    fixture.external.entities[1]
        .prefab
        .as_mut()
        .unwrap()
        .overrides
        .insert(path.canonical_key(registry.catalog()), raw);
    fixture.reload();
    assert!(fixture.session.redo().unwrap());
    assert!(fixture.session.redo().unwrap());
    let reopened = fixture.save_and_reopen();
    assert_eq!(
        reopened.assets,
        BTreeMap::from([
            ("desk".into(), external.clone()),
            ("desk_2".into(), local.clone())
        ])
    );
    let mut reopened = EditorSession::new(EditorDocument::new(reopened).unwrap(), registry);
    reopened.set_prefabs(prefabs).unwrap();
    assert_eq!(
        light_field(&reopened, entity(4), "texture"),
        ComponentValue::AssetReference(local.id)
    );
    assert_eq!(
        light_field(&reopened, entity(5), "texture"),
        ComponentValue::AssetReference(external.id)
    );
    assert!(fixture.session.undo().unwrap());
    assert!(fixture.session.undo().unwrap());
    assert_eq!(fixture.save_and_reopen(), fixture.external);
}

struct PairedLamp {
    _folder: tempfile::TempDir,
    source_path: PathBuf,
    scene_path: PathBuf,
    asset: AssetId,
    source: DocumentId,
    scene: DocumentId,
    workspace: DocumentWorkspace,
}

impl PairedLamp {
    fn pending_redo(registry: &EditorRegistry) -> Self {
        let schemas = registry.catalog().components();
        let folder = tempfile::tempdir().unwrap();
        let source_path = folder.path().join("lamp.prefab.ron");
        let scene_path = folder.path().join("room.scene.ron");
        let prefab_asset = asset(33, "lamp.prefab.ron").id;

        let mut prefab = document(11);
        let mut lamp = SceneEntity::new(entity(3), "Lamp source");
        lamp.components.insert(light_component(), light(1, 5));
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
        let mut workspace = DocumentWorkspace::new();
        let source = workspace
            .open_prefab(prefab_asset, open(&prefab, &source_path))
            .unwrap();
        let scene = workspace.open_scene(open(&scene, &scene_path)).unwrap();
        assert!(
            workspace
                .apply(scene, set_light(entity(4), "level", ComponentValue::U64(2)),)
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

        Self {
            _folder: folder,
            source_path,
            scene_path,
            asset: prefab_asset,
            source,
            scene,
            workspace,
        }
    }
}

fn paired_redo_after_reload(source_already_satisfied: bool) {
    let registry = light_registry();
    let schemas = registry.catalog().components();
    let PairedLamp {
        mut workspace,
        source,
        scene,
        ref source_path,
        ref scene_path,
        asset,
        ..
    } = PairedLamp::pending_redo(&registry);
    let mut external_source = workspace
        .session(source)
        .unwrap()
        .document()
        .scene()
        .clone();
    external_source.entities[0].name = "External source label".into();
    insert_opaque_component(&mut external_source.entities[0], "Future(/* keep */  1)");
    external_source.entities[0].components.insert(
        light_component(),
        light(if source_already_satisfied { 2 } else { 1 }, 11),
    );
    external_source.write_with(source_path, schemas).unwrap();
    let mut external_scene = SceneDocument::read_with(scene_path, schemas).unwrap();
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
    external_scene.write_with(scene_path, schemas).unwrap();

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
        .insert(light_component(), light(2, 11));
    let mut expected_scene = external_scene.clone();
    let expected_mount = expected_scene.entities[0].prefab.as_mut().unwrap();
    expected_mount.overrides.retain(|key, _| *key == range_key);
    expected_mount
        .override_baselines
        .retain(|key, _| *key == range_key);
    assert_eq!(
        SceneDocument::read_with(source_path, schemas).unwrap(),
        expected_source
    );
    assert_eq!(
        SceneDocument::read_with(scene_path, schemas).unwrap(),
        expected_scene
    );
    let mut reopened = DocumentWorkspace::new();
    reopened
        .open_prefab(
            asset,
            EditorSession::new(
                EditorDocument::open_with(source_path, schemas).unwrap(),
                registry.clone(),
            ),
        )
        .unwrap();
    reopened
        .open_scene(EditorSession::new(
            EditorDocument::open_with(scene_path, schemas).unwrap(),
            registry.clone(),
        ))
        .unwrap();
    assert_eq!(
        light_field(reopened.session(scene).unwrap(), entity(4), "level"),
        ComponentValue::U64(2)
    );
    assert_eq!(
        light_field(reopened.session(scene).unwrap(), entity(4), "range"),
        ComponentValue::U64(7)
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
    workspace.save(scene).unwrap();
    workspace.save(source).unwrap();
    assert_eq!(
        SceneDocument::read_with(source_path, schemas).unwrap(),
        external_source
    );
    assert_eq!(
        SceneDocument::read_with(scene_path, schemas).unwrap(),
        external_scene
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

#[test]
fn paired_redo_recovers_the_original_value_after_two_consecutive_reloads() {
    let registry = light_registry();
    let schemas = registry.catalog().components();
    let mut fixture = PairedLamp::pending_redo(&registry);
    let PairedLamp {
        workspace,
        asset,
        source,
        scene,
        source_path,
        ..
    } = &mut fixture;
    let (asset, source, scene) = (*asset, *source, *scene);
    let mut sibling = document(13);
    let mut mount = SceneEntity::new(entity(6), "Sibling lamp");
    mount.prefab = Some(PrefabInstance::new(asset));
    sibling.entities.push(mount);
    let sibling = workspace
        .open_scene(EditorSession::new(
            EditorDocument::new(sibling).unwrap(),
            registry.clone(),
        ))
        .unwrap();
    let sibling_level = |workspace: &DocumentWorkspace| {
        light_field(workspace.session(sibling).unwrap(), entity(6), "level")
    };
    let mut external = workspace
        .session(source)
        .unwrap()
        .document()
        .scene()
        .clone();
    for level in [2, 3] {
        external.entities[0]
            .components
            .insert(light_component(), light(level, 5));
        external.write_with(&*source_path, schemas).unwrap();
        assert!(workspace.reload_document(source).unwrap());
        assert!(workspace.session(source).unwrap().can_redo());
        assert_eq!(sibling_level(workspace), ComponentValue::U64(level));
    }

    assert!(workspace.redo(scene).unwrap());
    let tab = workspace.session(scene).unwrap();
    assert!(tab.prefab_overrides(entity(4)).is_empty());
    assert_eq!(light_field(tab, entity(4), "level"), ComponentValue::U64(2));
    assert_eq!(sibling_level(workspace), ComponentValue::U64(2));
    assert!(workspace.undo(source).unwrap());
    assert_eq!(
        workspace.session(source).unwrap().document().scene(),
        &external
    );
    assert_eq!(sibling_level(workspace), ComponentValue::U64(3));
    assert_eq!(
        workspace
            .session(scene)
            .unwrap()
            .prefab_overrides(entity(4))
            .len(),
        1
    );
}

#[test]
fn reload_rejects_paired_redo_after_a_new_root_reparents_the_original_root() {
    let registry = light_registry();
    let schemas = registry.catalog().components();
    for new_level in [10, 2] {
        let PairedLamp {
            mut workspace,
            source,
            scene,
            ref source_path,
            ..
        } = PairedLamp::pending_redo(&registry);
        let snapshot = |workspace: &DocumentWorkspace| {
            [source, scene].map(|id| {
                let tab = workspace.session(id).unwrap();
                (
                    tab.revision(),
                    tab.document().scene().clone(),
                    tab.preview_scene().clone(),
                    tab.can_redo(),
                    tab.is_dirty(),
                )
            })
        };
        let original = snapshot(&workspace);
        let mut external = original[0].1.clone();
        let mut new_root = SceneEntity::new(entity(7), "B");
        new_root
            .components
            .insert(light_component(), light(new_level, 5));
        external.entities[0].parent = Some(new_root.id);
        external.entities.push(new_root);
        external.write_with(source_path, schemas).unwrap();

        assert!(matches!(workspace.reload_document(source),
            Err(EditorError::PrefabApplyDocument { document, source })
                if document == scene && matches!(*source, EditorError::PrefabHistoryWouldBreak(ref error)
                    if matches!(**error, EditorError::PrefabApplyTargetChanged))));
        assert_eq!(snapshot(&workspace), original);
        assert!(matches!(
            workspace.redo(scene),
            Err(EditorError::ExternalModification(_))
        ));
        assert_eq!(snapshot(&workspace), original);
    }
}
