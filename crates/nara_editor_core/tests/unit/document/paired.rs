use std::{fs, path::Path};

use super::*;
use crate::{EditorDocument, EditorRegistry};
use nara_reflect::{
    ComponentCapability, ComponentFieldId, ComponentFieldPath, ComponentFieldSchema,
    ComponentSchema, ComponentSchemaCatalog, ComponentSchemaVersion, ComponentTypeId,
    ComponentValueKind, ComponentValueShape,
};
use nara_scene::authoring::{PrefabInstance, SceneComponent, SceneEntity};

fn id(number: u64) -> EntityUuid {
    format!("5f4f38b1-8fb4-4c73-bd72-{number:012x}")
        .parse()
        .unwrap()
}

fn doc(number: u64) -> SceneDocument {
    SceneDocument::new(DocumentId::try_from_uuid(id(number).as_uuid()).unwrap())
}

fn component() -> ComponentTypeId {
    ComponentTypeId::new("example.Inventory")
}

fn slots(values: &[u64]) -> ComponentValue {
    ComponentValue::List(values.iter().copied().map(ComponentValue::U64).collect())
}

fn registry() -> EditorRegistry {
    let capabilities = ComponentCapability::SCENE_AUTHORING;
    let schema = ComponentSchema::new(component(), "Inventory", ComponentSchemaVersion::ONE)
        .with_capabilities(capabilities)
        .with_fields([ComponentFieldSchema::required(
            ComponentFieldId::new("slots"),
            "Slots",
            "slots".parse().unwrap(),
            ComponentValueShape::list(ComponentValueKind::U64.into()),
        )
        .with_capabilities(capabilities)]);
    EditorRegistry::new(
        [],
        ComponentSchemaCatalog::from_components([schema]).unwrap(),
    )
    .unwrap()
}

fn session(scene: SceneDocument, save: Option<&Path>) -> EditorSession {
    let mut session = EditorSession::new(EditorDocument::new(scene).unwrap(), registry());
    if let Some(path) = save {
        session.save_as(path).unwrap();
    }
    session
}

fn set(entity: u64, path: &str, value: ComponentValue) -> EditorCommand {
    EditorCommand::SetField {
        entities: vec![id(entity)],
        component: component(),
        path: path.parse::<ComponentFieldPath>().unwrap(),
        value,
    }
}

fn projected(workspace: &DocumentWorkspace, document: DocumentId) -> ComponentValue {
    workspace
        .session(document)
        .unwrap()
        .preview_scene()
        .entities[0]
        .components[&component()]
        .value()
        .unwrap()
        .read_path(&"slots".parse().unwrap())
        .unwrap()
}

struct Fixture {
    workspace: DocumentWorkspace,
    source: DocumentId,
    first: DocumentId,
    sibling: DocumentId,
    second_sibling: DocumentId,
}

impl Fixture {
    fn new(folder: Option<&Path>) -> Self {
        let mut workspace = DocumentWorkspace::new();
        let asset = AssetId::try_from_uuid(id(99).as_uuid()).unwrap();
        let mut prefab = doc(11);
        let mut root = SceneEntity::new(id(1), "Inventory");
        root.components.insert(
            component(),
            SceneComponent::known(
                ComponentSchemaVersion::ONE,
                ComponentValue::map([("slots", slots(&[1, 2]))]),
            ),
        );
        prefab.entities.push(root);
        let source_path = folder.map(|folder| folder.join("inventory.prefab.ron"));
        let source = workspace
            .open_prefab(asset, session(prefab, source_path.as_deref()))
            .unwrap();
        let mut open_mount = |number, file: &str| {
            let mut scene = doc(number + 11);
            let mut mount = SceneEntity::new(id(number), "Mount");
            mount.prefab = Some(PrefabInstance::new(asset));
            scene.entities.push(mount);
            let path = folder.map(|folder| folder.join(file));
            workspace
                .open_scene(session(scene, path.as_deref()))
                .unwrap()
        };
        let first = open_mount(2, "first.scene.ron");
        let sibling = open_mount(3, "sibling.scene.ron");
        let second_sibling = open_mount(4, "second-sibling.scene.ron");
        Self {
            workspace,
            source,
            first,
            sibling,
            second_sibling,
        }
    }

    fn override_first(&mut self, values: &[u64]) -> PrefabFieldOverride {
        self.workspace
            .apply(self.first, set(2, "slots", slots(values)))
            .unwrap();
        self.workspace
            .session(self.first)
            .unwrap()
            .prefab_overrides(id(2))
            .pop()
            .unwrap()
    }
}

#[test]
fn both_cursors_gate_atomic_steps_without_mutating_siblings() {
    let folder = tempfile::tempdir().unwrap();
    let mut fixture = Fixture::new(Some(folder.path()));
    let edit = fixture.override_first(&[10, 11]);
    let Fixture {
        mut workspace,
        source,
        first,
        sibling,
        second_sibling,
    } = fixture;
    workspace
        .apply(sibling, set(3, "slots[1]", ComponentValue::U64(90)))
        .unwrap();
    workspace
        .apply(
            sibling,
            EditorCommand::Rename {
                entity: id(3),
                name: "Local label".into(),
            },
        )
        .unwrap();
    workspace.undo(sibling).unwrap();
    let sibling_before = workspace
        .session(sibling)
        .unwrap()
        .document()
        .scene()
        .clone();
    let clean_before = workspace
        .session(second_sibling)
        .unwrap()
        .document()
        .scene()
        .clone();
    let plan = workspace.prepare_prefab_apply(first, &edit).unwrap();
    assert_eq!(projected(&workspace, source), slots(&[1, 2]));
    let transaction = workspace.confirm_prefab_apply(plan).unwrap();
    let undo = workspace.undo_status(first);
    assert!(undo.available);
    assert_eq!(undo.depth, 2);
    assert_eq!(undo.label.as_deref(), Some("Apply Prefab Override"));
    assert_eq!(workspace.redo_status(first), UndoActionStatus::default());
    assert_eq!(projected(&workspace, source), slots(&[10, 11]));
    assert_eq!(projected(&workspace, first), slots(&[10, 11]));
    assert!(
        workspace
            .session(first)
            .unwrap()
            .prefab_overrides(id(2))
            .is_empty()
    );
    assert_eq!(projected(&workspace, sibling), slots(&[10, 90]));
    assert_eq!(projected(&workspace, second_sibling), slots(&[10, 11]));
    let local = workspace.session(sibling).unwrap();
    assert_eq!(local.document().scene(), &sibling_before);
    assert!(local.is_dirty() && local.can_undo() && local.can_redo());
    let clean = workspace.session(second_sibling).unwrap();
    assert_eq!(clean.document().scene(), &clean_before);
    assert!(!clean.is_dirty() && !clean.can_undo());
    workspace
        .apply(
            source,
            EditorCommand::Rename {
                entity: id(1),
                name: "Source label".into(),
            },
        )
        .unwrap();
    assert!(!workspace.undo_status(first).available);
    assert!(workspace.undo_status(source).available);
    let source_revision = workspace.session(source).unwrap().revision();
    let scene_revision = workspace.session(first).unwrap().revision();
    assert!(matches!(workspace.undo(first),
        Err(EditorError::PairedHistoryBlocked { transaction: found, blocking_doc, reason: PairedHistoryBlockReason::CursorNotAtBoundary })
        if found == transaction && blocking_doc == source
    ));
    assert_eq!(
        workspace.session(source).unwrap().revision(),
        source_revision
    );
    assert_eq!(workspace.session(first).unwrap().revision(), scene_revision);
    workspace.undo(source).unwrap();
    assert!(workspace.undo_status(first).available);
    workspace.undo(first).unwrap();
    assert!(workspace.redo_status(source).available);
    assert_eq!(projected(&workspace, source), slots(&[1, 2]));
    assert_eq!(projected(&workspace, first), slots(&[10, 11]));
    assert_eq!(projected(&workspace, sibling), slots(&[1, 90]));
    workspace.undo(first).unwrap();
    assert!(!workspace.redo_status(source).available);
    assert!(
        matches!(workspace.redo(source), Err(EditorError::PairedHistoryBlocked {
        blocking_doc, reason: PairedHistoryBlockReason::CursorNotAtBoundary, ..
    }) if blocking_doc == first)
    );
    workspace.redo(first).unwrap();
    workspace.redo(source).unwrap();
    workspace.redo(sibling).unwrap();
    assert_eq!(
        workspace
            .session(sibling)
            .unwrap()
            .document()
            .scene()
            .entities[0]
            .name,
        "Local label"
    );
    workspace.undo(sibling).unwrap();
    workspace.undo(sibling).unwrap();
    assert_eq!(projected(&workspace, sibling), slots(&[10, 11]));
}

#[test]
fn rejects_incompatible_reachable_undo_and_redo_states_with_no_publication() {
    for redo in [false, true] {
        let mut fixture = Fixture::new(None);
        let edit = fixture.override_first(&[10]);
        let Fixture {
            mut workspace,
            source,
            first,
            sibling,
            ..
        } = fixture;
        workspace
            .apply(sibling, set(3, "slots[1]", ComponentValue::U64(90)))
            .unwrap();
        if redo {
            workspace.undo(sibling).unwrap();
        } else {
            let old_override = workspace
                .session(sibling)
                .unwrap()
                .prefab_overrides(id(3))
                .pop()
                .unwrap();
            workspace
                .apply(sibling, EditorCommand::RevertPrefabOverride(old_override))
                .unwrap();
        }
        let revision = workspace.session(sibling).unwrap().revision();
        assert!(matches!(workspace.prepare_prefab_apply(first, &edit),
            Err(EditorError::PrefabApplyDocument { document, source })
            if document == sibling && matches!(*source, EditorError::PrefabHistoryWouldBreak(_))
        ));
        assert_eq!(workspace.session(sibling).unwrap().revision(), revision);
        assert_eq!(projected(&workspace, source), slots(&[1, 2]));
        assert_eq!(projected(&workspace, first), slots(&[10]));
        assert_eq!(workspace.session(sibling).unwrap().can_redo(), redo);
    }
}

#[test]
fn revalidates_a_sibling_revision_and_exact_disk_bytes() {
    let folder = tempfile::tempdir().unwrap();
    let mut fixture = Fixture::new(Some(folder.path()));
    let edit = fixture.override_first(&[10, 11]);
    let Fixture {
        mut workspace,
        source,
        first,
        sibling,
        second_sibling,
    } = fixture;
    let plan = workspace.prepare_prefab_apply(first, &edit).unwrap();
    workspace
        .apply(
            sibling,
            EditorCommand::Rename {
                entity: id(3),
                name: "New label".into(),
            },
        )
        .unwrap();
    assert!(matches!(
        workspace.confirm_prefab_apply(plan),
        Err(EditorError::StalePrefabApplyPlan)
    ));
    let plan = workspace.prepare_prefab_apply(first, &edit).unwrap();
    let path = workspace
        .session(second_sibling)
        .unwrap()
        .document()
        .path()
        .unwrap()
        .to_owned();
    let mut bytes = fs::read(&path).unwrap();
    bytes.push(b'\n');
    fs::write(&path, bytes).unwrap();
    assert!(
        matches!(workspace.confirm_prefab_apply(plan), Err(EditorError::ExternalModification(found)) if found == path)
    );
    assert_eq!(projected(&workspace, source), slots(&[1, 2]));
    assert_eq!(
        workspace.session(first).unwrap().prefab_overrides(id(2)),
        [edit]
    );
}

#[test]
fn new_apply_cannot_strand_an_open_siblings_paired_redo() {
    let mut fixture = Fixture::new(None);
    let first_edit = fixture.override_first(&[10, 11]);
    let Fixture {
        mut workspace,
        source,
        first,
        sibling,
        ..
    } = fixture;
    workspace
        .apply(sibling, set(3, "slots", slots(&[20, 21])))
        .unwrap();
    let edit = workspace
        .session(sibling)
        .unwrap()
        .prefab_overrides(id(3))
        .pop()
        .unwrap();
    let plan = workspace.prepare_prefab_apply(sibling, &edit).unwrap();
    let earlier = workspace.confirm_prefab_apply(plan).unwrap();
    workspace.undo(source).unwrap();
    assert!(matches!(
        workspace.prepare_prefab_apply(first, &first_edit),
        Err(EditorError::PairedHistoryBlocked {
            transaction,
            blocking_doc,
            reason: PairedHistoryBlockReason::WouldDiscardPartnerBoundary,
        }) if transaction == earlier && blocking_doc == sibling
    ));
    assert!(workspace.redo(sibling).unwrap());
    assert_eq!(projected(&workspace, source), slots(&[20, 21]));
    assert_eq!(projected(&workspace, first), slots(&[10, 11]));
    assert!(workspace.undo(sibling).unwrap());
    let plan = workspace.prepare_prefab_apply(sibling, &edit).unwrap();
    assert_ne!(workspace.confirm_prefab_apply(plan).unwrap(), earlier);
    assert!(workspace.undo(source).unwrap());
    assert_eq!(projected(&workspace, sibling), slots(&[20, 21]));
}

#[test]
fn ordered_saves_protect_the_on_disk_value_in_both_directions() {
    let folder = tempfile::tempdir().unwrap();
    let mut fixture = Fixture::new(Some(folder.path()));
    let edit = fixture.override_first(&[10, 11]);
    let Fixture {
        mut workspace,
        source,
        first,
        ..
    } = fixture;
    workspace.save(first).unwrap();
    let disk = |workspace: &DocumentWorkspace| {
        let read = |document| {
            let session = workspace.session(document).unwrap();
            SceneDocument::read_with(
                session.document().path().unwrap(),
                session.registry().catalog().components(),
            )
            .unwrap()
        };
        (read(source), read(first))
    };
    let before = disk(&workspace);
    let check_disk = |workspace: &DocumentWorkspace| {
        let (source, first) = disk(workspace);
        let expanded =
            nara_scene::authoring::prefab::expand_prefabs(&first, registry().catalog(), |_| {
                Ok::<_, EditorError>(source.clone())
            })
            .unwrap();
        let binding = expanded.document.entities[0].components[&component()]
            .value()
            .unwrap();
        assert_eq!(
            binding.read_path(&"slots".parse().unwrap()).unwrap(),
            slots(&[10, 11])
        );
    };
    let plan = workspace.prepare_prefab_apply(first, &edit).unwrap();
    workspace.confirm_prefab_apply(plan).unwrap();
    assert_eq!(disk(&workspace), before);
    assert_eq!(workspace.save_prerequisites(first).unwrap(), [source]);
    assert!(matches!(
        workspace.save(first),
        Err(EditorError::SavePrerequisites { .. })
    ));
    let copy = folder.path().join("copy.prefab.ron");
    assert!(
        matches!(workspace.save_as(source, &copy), Err(EditorError::PairedSavePathChanged(document)) if document == source)
    );
    assert!(!copy.exists());
    assert_eq!(disk(&workspace), before);
    workspace.save(source).unwrap();
    check_disk(&workspace);
    workspace.save(first).unwrap();
    check_disk(&workspace);
    workspace.undo(source).unwrap();
    assert_eq!(workspace.save_prerequisites(source).unwrap(), [first]);
    assert!(matches!(
        workspace.save(source),
        Err(EditorError::SavePrerequisites { .. })
    ));
    workspace.save(first).unwrap();
    check_disk(&workspace);
    workspace.save(source).unwrap();
    check_disk(&workspace);
    assert_eq!(disk(&workspace), before);
}

fn apply_override(fixture: &mut Fixture, values: &[u64]) -> PairedTransactionId {
    let edit = fixture.override_first(values);
    let plan = fixture
        .workspace
        .prepare_prefab_apply(fixture.first, &edit)
        .unwrap();
    fixture.workspace.confirm_prefab_apply(plan).unwrap()
}

fn rename(entity: u64, name: impl Into<String>) -> EditorCommand {
    EditorCommand::Rename {
        entity: id(entity),
        name: name.into(),
    }
}

#[test]
fn the_257th_push_cannot_evict_a_paired_undo_boundary() {
    let mut fixture = Fixture::new(None);
    let transaction = apply_override(&mut fixture, &[10, 11]);
    let Fixture {
        mut workspace,
        first,
        source,
        ..
    } = fixture;
    for step in 0..255 {
        assert!(
            workspace
                .apply(first, rename(2, format!("Edit {step}")))
                .unwrap()
        );
    }
    let revisions = workspace.revisions();
    assert!(matches!(workspace.apply(first, rename(2, "Eviction")),
        Err(EditorError::PairedHistoryBlocked { transaction: found, blocking_doc, reason: PairedHistoryBlockReason::WouldDiscardPartnerBoundary })
        if found == transaction && blocking_doc == source));
    assert_eq!(workspace.revisions(), revisions);
    assert_eq!(workspace.session(first).unwrap().history.entries.len(), 256);
    assert_eq!(
        workspace.session(first).unwrap().history.entries[0]
            .pair
            .as_ref()
            .unwrap()
            .transaction,
        transaction
    );
}

#[test]
fn nested_source_history_substitutes_undo_and_redo_definitions_in_consumers() {
    for redo in [false, true] {
        let mut fixture = Fixture::new(None);
        let p_asset = *fixture.workspace.sources.keys().next().unwrap();
        let q_asset = AssetId::try_from_uuid(id(101).as_uuid()).unwrap();
        let mut nested = doc(21);
        let mut root = SceneEntity::new(id(21), "Nested mount");
        root.prefab = Some(PrefabInstance::new(p_asset));
        nested.entities.push(root);
        let nested = fixture
            .workspace
            .open_prefab(q_asset, session(nested, None))
            .unwrap();
        fixture
            .workspace
            .apply(nested, set(21, "slots", slots(&[15, 16])))
            .unwrap();
        if redo {
            let local = fixture
                .workspace
                .session(nested)
                .unwrap()
                .prefab_overrides(id(21))
                .pop()
                .unwrap();
            fixture
                .workspace
                .apply(nested, EditorCommand::RevertPrefabOverride(local))
                .unwrap();
            fixture.workspace.undo(nested).unwrap();
        }
        let mut consumer = doc(22);
        let mut root = SceneEntity::new(id(22), "Consumer");
        root.prefab = Some(PrefabInstance::new(q_asset));
        consumer.entities.push(root);
        let mut incoming = session(consumer, None);
        incoming
            .set_prefabs(fixture.workspace.session(nested).unwrap().prefabs.clone())
            .unwrap();
        incoming
            .apply(set(22, "slots[1]", ComponentValue::U64(80)))
            .unwrap();
        let consumer = fixture.workspace.open_scene(incoming).unwrap();
        let edit = fixture.override_first(&[10]);
        let revisions = fixture.workspace.revisions();
        assert!(
            matches!(fixture.workspace.prepare_prefab_apply(fixture.first, &edit),
            Err(EditorError::PrefabApplyDocument { document, source })
            if document == consumer && matches!(*source, EditorError::PrefabHistoryWouldBreak(_)))
        );
        assert_eq!(fixture.workspace.revisions(), revisions);
    }
}

#[test]
fn paired_undo_replays_a_local_redo_with_the_forward_prefab_definition() {
    let mut fixture = Fixture::new(None);
    fixture
        .workspace
        .apply(fixture.source, set(1, "slots", slots(&[1])))
        .unwrap();
    apply_override(&mut fixture, &[10, 11]);
    let Fixture {
        mut workspace,
        first,
        source,
        ..
    } = fixture;
    workspace
        .apply(first, set(2, "slots[1]", ComponentValue::U64(99)))
        .unwrap();
    workspace.undo(first).unwrap();
    workspace.undo(source).unwrap();
    assert_eq!(projected(&workspace, source), slots(&[1]));
    workspace.redo(first).unwrap();
    workspace.redo(first).unwrap();
    assert_eq!(projected(&workspace, first), slots(&[10, 99]));
}

#[test]
fn pending_apply_does_not_validate_a_redo_branch_it_truncates() {
    let mut fixture = Fixture::new(None);
    let asset = *fixture.workspace.sources.keys().next().unwrap();
    let mut mount = SceneEntity::new(id(32), "Second mount");
    mount.prefab = Some(PrefabInstance::new(asset));
    fixture
        .workspace
        .apply(fixture.first, EditorCommand::Create(mount))
        .unwrap();
    let edit = fixture.override_first(&[10]);
    fixture
        .workspace
        .apply(fixture.first, set(32, "slots[1]", ComponentValue::U64(80)))
        .unwrap();
    fixture.workspace.undo(fixture.first).unwrap();
    let plan = fixture
        .workspace
        .prepare_prefab_apply(fixture.first, &edit)
        .unwrap();
    fixture.workspace.confirm_prefab_apply(plan).unwrap();
    assert!(!fixture.workspace.session(fixture.first).unwrap().can_redo());
    assert_eq!(projected(&fixture.workspace, fixture.source), slots(&[10]));
}

#[test]
fn incoming_scene_and_prefab_histories_are_checked_before_admission() {
    for source in [false, true] {
        for redo in [false, true] {
            let mut fixture = Fixture::new(None);
            let asset = *fixture.workspace.sources.keys().next().unwrap();
            let mut candidate = doc(28);
            let mut root = SceneEntity::new(id(28), "Incoming");
            root.prefab = Some(PrefabInstance::new(asset));
            candidate.entities.push(root);
            let document = candidate.id;
            let mut incoming = session(candidate, None);
            incoming
                .set_prefabs(
                    fixture
                        .workspace
                        .session(fixture.first)
                        .unwrap()
                        .prefabs
                        .clone(),
                )
                .unwrap();
            incoming
                .apply(set(28, "slots[1]", ComponentValue::U64(90)))
                .unwrap();
            if redo {
                incoming.undo().unwrap();
            } else {
                let edit = incoming.prefab_overrides(id(28)).pop().unwrap();
                incoming
                    .apply(EditorCommand::RevertPrefabOverride(edit))
                    .unwrap();
            }
            apply_override(&mut fixture, &[10]);
            let revisions = fixture.workspace.revisions();
            let result = if source {
                fixture
                    .workspace
                    .open_prefab(AssetId::try_from_uuid(id(102).as_uuid()).unwrap(), incoming)
            } else {
                fixture.workspace.open_scene(incoming)
            };
            assert!(
                matches!(result, Err(EditorError::PrefabApplyDocument { document: found, source })
                if found == document && matches!(*source, EditorError::PrefabHistoryWouldBreak(_)))
            );
            assert_eq!(fixture.workspace.revisions(), revisions);
        }
    }
}

#[test]
fn sibling_save_uses_the_saved_library_and_source_save_checks_the_saved_sibling() {
    let folder = tempfile::tempdir().unwrap();
    let mut fixture = Fixture::new(Some(folder.path()));
    let Fixture {
        workspace,
        source,
        sibling,
        ..
    } = &mut fixture;
    workspace
        .apply(*source, set(1, "slots", slots(&[1, 2, 3])))
        .unwrap();
    workspace
        .apply(*sibling, set(3, "slots[2]", ComponentValue::U64(90)))
        .unwrap();
    assert_eq!(workspace.save_prerequisites(*sibling).unwrap(), [*source]);
    workspace.save(*source).unwrap();
    workspace.save(*sibling).unwrap();

    let path = workspace
        .session(*sibling)
        .unwrap()
        .document
        .path()
        .unwrap()
        .to_owned();
    let original = fs::read(&path).unwrap();
    let mut external = original.clone();
    external.push(b'\n');
    fs::write(&path, external).unwrap();
    assert!(
        matches!(workspace.save(*source), Err(EditorError::ExternalModification(found)) if found == path)
    );
    workspace.reload_document(*sibling).unwrap();

    let local = workspace
        .session(*sibling)
        .unwrap()
        .prefab_overrides(id(3))
        .pop()
        .unwrap();
    workspace
        .apply(*sibling, EditorCommand::RevertPrefabOverride(local))
        .unwrap();
    for index in 0..256 {
        workspace
            .apply(*sibling, rename(3, format!("Saved sibling edit {index}")))
            .unwrap();
    }
    workspace
        .apply(*source, set(1, "slots", slots(&[1, 2])))
        .unwrap();
    assert_eq!(workspace.save_prerequisites(*source).unwrap(), [*sibling]);
    workspace.save(*sibling).unwrap();
    workspace.save(*source).unwrap();
}

#[test]
fn saving_a_source_requires_a_nested_prefab_repair_for_an_unchanged_saved_consumer() {
    use nara_scene::authoring::RawRon;

    let folder = tempfile::tempdir().unwrap();
    let Fixture {
        mut workspace,
        source,
        ..
    } = Fixture::new(Some(folder.path()));
    let asset = *workspace.sources.keys().next().unwrap();
    let nested_asset = AssetId::try_from_uuid(id(101).as_uuid()).unwrap();
    let mut nested = doc(21);
    let mut root = SceneEntity::new(id(21), "Nested mount");
    let mut mount = PrefabInstance::new(asset);
    mount.overrides.insert(
        "example.Inventory::slots[1]".into(),
        RawRon::from_ron("90").unwrap(),
    );
    root.prefab = Some(mount);
    nested.entities.push(root);
    let mut nested = session(nested, Some(&folder.path().join("nested.prefab.ron")));
    nested
        .set_prefabs(workspace.session(source).unwrap().prefabs.clone())
        .unwrap();
    let edit = nested.prefab_overrides(id(21)).pop().unwrap();
    nested
        .apply(EditorCommand::RevertPrefabOverride(edit))
        .unwrap();
    for index in 0..256 {
        nested
            .apply(rename(21, format!("Nested source edit {index}")))
            .unwrap();
    }
    let nested = workspace.open_prefab(nested_asset, nested).unwrap();
    let mut consumer = doc(22);
    for number in [22, 23] {
        let mut root = SceneEntity::new(id(number), "Consumer mount");
        root.prefab = Some(PrefabInstance::new(nested_asset));
        consumer.entities.push(root);
    }
    let consumer = workspace
        .open_scene(session(
            consumer,
            Some(&folder.path().join("nested-consumer.scene.ron")),
        ))
        .unwrap();
    workspace
        .apply(source, set(1, "slots", slots(&[1])))
        .unwrap();
    assert!(!workspace.session(consumer).unwrap().is_dirty());
    assert_eq!(workspace.save_prerequisites(source).unwrap(), [nested]);
    workspace.save(nested).unwrap();
    workspace.save(source).unwrap();
    assert_eq!(projected(&workspace, consumer), slots(&[1]));
}

#[test]
fn background_snapshot_cannot_save_outside_the_workspace() {
    let folder = tempfile::tempdir().unwrap();
    let mut fixture = Fixture::new(Some(folder.path()));
    let edit = fixture.override_first(&[10, 11]);
    let files = [fixture.first, fixture.source].map(|document| {
        fixture
            .workspace
            .session(document)
            .unwrap()
            .document()
            .path()
            .unwrap()
            .to_owned()
    });
    let before = files.each_ref().map(|path| fs::read(path).unwrap());
    let plan = fixture
        .workspace
        .prepare_prefab_apply(fixture.first, &edit)
        .unwrap();
    fixture.workspace.confirm_prefab_apply(plan).unwrap();
    let mut snapshot = fixture
        .workspace
        .session(fixture.first)
        .unwrap()
        .snapshot_for_background()
        .unwrap();
    assert!(matches!(
        snapshot.save(),
        Err(EditorError::WorkspaceManagedDocument)
    ));
    let new_file = folder.path().join("snapshot.scene.ron");
    assert!(matches!(
        snapshot.stage_new(&new_file),
        Err(EditorError::WorkspaceManagedDocument)
    ));
    let mut cloned = EditorSession::new(snapshot.document().clone(), registry());
    assert!(matches!(
        cloned.save(),
        Err(EditorError::WorkspaceManagedDocument)
    ));
    assert!(!new_file.exists());
    assert_eq!(files.each_ref().map(|path| fs::read(path).unwrap()), before);
}

#[test]
fn opposite_field_applies_reject_the_unsaveable_cycle_and_succeed_after_ordered_saves() {
    let folder = tempfile::tempdir().unwrap();
    let Fixture {
        mut workspace,
        source,
        first,
        ..
    } = Fixture::new(Some(folder.path()));
    for (field, value) in [("slots[0]", 10), ("slots[1]", 11)] {
        workspace
            .apply(first, set(2, field, ComponentValue::U64(value)))
            .unwrap();
    }
    let edits = workspace.session(first).unwrap().prefab_overrides(id(2));
    let plan = workspace.prepare_prefab_apply(first, &edits[0]).unwrap();
    workspace.confirm_prefab_apply(plan).unwrap();
    workspace.save(source).unwrap();
    workspace.save(first).unwrap();
    workspace.undo(source).unwrap();
    let revisions = workspace.revisions();
    assert!(
        matches!(workspace.prepare_prefab_apply(first, &edits[1]), Err(EditorError::SaveDependencyCycle(cycle))
        if cycle.len() == 2 && cycle.contains(&first) && cycle.contains(&source))
    );
    assert_eq!(workspace.revisions(), revisions);
    workspace.save(first).unwrap();
    workspace.save(source).unwrap();
    let plan = workspace.prepare_prefab_apply(first, &edits[1]).unwrap();
    workspace.confirm_prefab_apply(plan).unwrap();
    workspace.save(source).unwrap();
    workspace.save(first).unwrap();
    let open = |document| {
        let tab = workspace.session(document).unwrap();
        EditorSession::new(
            super::super::EditorDocument::open_with(
                tab.document.path().unwrap(),
                tab.registry.catalog().components(),
            )
            .unwrap(),
            registry(),
        )
    };
    let mut reopened = DocumentWorkspace::new();
    reopened
        .open_prefab(*workspace.sources.keys().next().unwrap(), open(source))
        .unwrap();
    reopened.open_scene(open(first)).unwrap();
    assert_eq!(projected(&reopened, source), slots(&[1, 11]));
    assert_eq!(projected(&reopened, first), slots(&[10, 11]));
    assert!(workspace.obligations.is_empty());
    assert_eq!(workspace.pairs.len(), 1);
}

#[test]
fn external_sibling_reload_refreshes_baseline_and_allows_paired_undo() {
    let folder = tempfile::tempdir().unwrap();
    let mut fixture = Fixture::new(Some(folder.path()));
    apply_override(&mut fixture, &[10, 11]);
    let Fixture {
        mut workspace,
        source,
        sibling,
        second_sibling,
        ..
    } = fixture;
    let tab = workspace.session(sibling).unwrap();
    let path = tab.document.path().unwrap().to_owned();
    let mut replacement = tab.document.scene.clone();
    replacement.entities[0].name = "External label".into();
    replacement.write(&path).unwrap();
    assert!(
        matches!(workspace.undo(source), Err(EditorError::ExternalModification(found)) if found == path)
    );
    assert!(workspace.reload_document(sibling).unwrap());
    workspace.undo(source).unwrap();
    let tab = workspace.session(sibling).unwrap();
    assert_eq!(tab.document.scene(), &replacement);
    assert!(!tab.is_dirty() && tab.can_undo());
    workspace.close_document(second_sibling).unwrap();
    assert!(matches!(
        workspace.session(second_sibling),
        Err(EditorError::DocumentNotOpen(_))
    ));
    workspace.redo(source).unwrap();
}

#[test]
fn reload_rejects_paired_redo_when_an_external_override_changes_the_effective_value() {
    let folder = tempfile::tempdir().unwrap();
    let Fixture {
        mut workspace,
        source,
        first,
        ..
    } = Fixture::new(Some(folder.path()));
    assert!(
        workspace
            .apply(first, set(2, "slots[0]", ComponentValue::U64(10)))
            .unwrap()
    );
    workspace.save(first).unwrap();
    let tab = workspace.session(first).unwrap();
    let edit = tab.prefab_overrides(id(2)).pop().unwrap();
    let plan = workspace.prepare_prefab_apply(first, &edit).unwrap();
    workspace.confirm_prefab_apply(plan).unwrap();
    assert!(workspace.undo(first).unwrap());

    let tab = workspace.session(first).unwrap();
    let mut external = tab.document().scene().clone();
    let registry = tab.registry();
    let overrides = &mut external.entities[0].prefab.as_mut().unwrap().overrides;
    let replacement = PrefabOverridePath::new([], component(), "slots".parse().unwrap()).unwrap();
    let value = nara_scene::authoring::RawRon::from_ron("[99, 2]").unwrap();
    overrides.clear();
    overrides.insert(replacement.canonical_key(registry.catalog()), value);
    external
        .write_with(
            tab.document().path().unwrap(),
            registry.catalog().components(),
        )
        .unwrap();

    let revisions = workspace.revisions();
    assert!(matches!(workspace.reload_document(first),
        Err(EditorError::PrefabApplyDocument { document, source }) if document == first
            && matches!(*source, EditorError::PrefabHistoryWouldBreak(ref error)
                if matches!(**error, EditorError::PrefabApplyChangedValue))));
    assert_eq!(workspace.revisions(), revisions);
    assert_eq!(projected(&workspace, source), slots(&[1, 2]));
    assert_eq!(projected(&workspace, first), slots(&[10, 2]));
}

#[test]
fn gestures_merge_cancel_and_block_paired_history_at_the_partner() {
    let mut fixture = Fixture::new(None);
    let transaction = apply_override(&mut fixture, &[10, 11]);
    let Fixture {
        mut workspace,
        source,
        first,
        ..
    } = fixture;
    let gesture = workspace.begin_gesture(source).unwrap();
    workspace
        .apply_gesture(source, &gesture, rename(1, "Drag 1"))
        .unwrap();
    workspace
        .apply_gesture(source, &gesture, rename(1, "Drag 2"))
        .unwrap();
    assert!(
        matches!(workspace.undo(first), Err(EditorError::PairedHistoryBlocked { transaction: found, blocking_doc, reason: PairedHistoryBlockReason::GestureActive })
        if found == transaction && blocking_doc == source)
    );
    assert!(workspace.end_gesture(source, &gesture).unwrap());
    assert!(workspace.undo(source).unwrap());
    assert_eq!(
        workspace.session(source).unwrap().document.scene.entities[0].name,
        "Inventory"
    );
    assert!(workspace.undo(first).unwrap());
    let before = workspace.session(first).unwrap().history.cursor;
    let gesture = workspace.begin_gesture(first).unwrap();
    workspace
        .apply_gesture(first, &gesture, rename(2, "Cancelled"))
        .unwrap();
    assert!(matches!(
        workspace.end_gesture(first, &gesture),
        Err(EditorError::PairedHistoryBlocked { .. })
    ));
    assert!(workspace.cancel_gesture(first, &gesture).unwrap());
    assert_eq!(workspace.session(first).unwrap().history.cursor, before);
    assert!(workspace.redo(first).unwrap());
}

#[test]
fn workspace_identity_rejects_a_foreign_plan_even_with_matching_revisions() {
    let mut first = Fixture::new(None);
    let mut second = Fixture::new(None);
    let edit = first.override_first(&[10, 11]);
    second.override_first(&[10, 11]);
    let mut plan = first
        .workspace
        .prepare_prefab_apply(first.first, &edit)
        .unwrap();
    plan.revisions = second.workspace.revisions();
    assert!(matches!(
        second.workspace.confirm_prefab_apply(plan),
        Err(EditorError::StalePrefabApplyPlan)
    ));
}

#[test]
fn unrelated_documents_keep_their_projection_revision() {
    use crate::outliner::OutlinerSnapshot;

    let mut fixture = Fixture::new(None);
    let document = fixture
        .workspace
        .open_scene(session(doc(29), None))
        .unwrap();
    let tab = fixture.workspace.session(document).unwrap();
    let spatial = tab.authoring_snapshot();
    let snapshot = OutlinerSnapshot::from_session(tab, &BTreeSet::new());
    let revision = tab.revision();
    apply_override(&mut fixture, &[10, 11]);
    let tab = fixture.workspace.session(document).unwrap();
    assert_eq!(tab.revision(), revision);
    assert_eq!(tab.authoring_snapshot(), spatial);
    assert_eq!(
        OutlinerSnapshot::from_session(tab, &BTreeSet::new()).stamp(),
        snapshot.stamp()
    );
}

#[test]
fn failed_schema_refresh_keeps_every_open_session_and_revision() {
    let mut workspace = DocumentWorkspace::new();
    let first = workspace.open_scene(session(doc(1), None)).unwrap();
    let mut second = doc(2);
    let mut row = SceneEntity::new(id(3), "Unbound");
    row.components.insert(
        ComponentTypeId::new("example.MissingSchema"),
        SceneComponent::known(ComponentSchemaVersion::ONE, ComponentValue::U64(42)),
    );
    second.entities.push(row);
    let second = workspace.open_scene(session(second, None)).unwrap();
    let before = workspace.revisions();
    let next = EditorRegistry::new([], ComponentSchemaCatalog::default()).unwrap();
    assert!(workspace.set_registry_all(next).is_err());
    assert_eq!(workspace.revisions(), before);
    for id in [first, second] {
        assert!(
            workspace
                .session(id)
                .unwrap()
                .registry()
                .schema(&component())
                .is_some()
        );
    }
}

#[test]
fn paired_history_status_tracks_known_disk_conflicts() {
    let folder = tempfile::tempdir().unwrap();
    let mut fixture = Fixture::new(Some(folder.path()));
    apply_override(&mut fixture, &[10, 11]);
    let Fixture {
        mut workspace,
        first,
        source,
        sibling,
        ..
    } = fixture;
    for forward in [false, true] {
        let tab = workspace.session(sibling).unwrap();
        let path = tab.document.path().unwrap().to_owned();
        let mut replacement = tab.document.scene.clone();
        replacement.entities[0].name.push('x');
        replacement.write(&path).unwrap();
        assert!(workspace.history_status(first, forward).available);
        assert!(matches!(
            workspace.step_history(source, forward),
            Err(EditorError::ExternalModification(_))
        ));
        assert!(!workspace.history_status(first, forward).available);
        assert!(!workspace.history_status(source, forward).available);
        assert!(workspace.reload_document(sibling).unwrap());
        assert!(workspace.history_status(first, forward).available);
        assert!(workspace.step_history(first, forward).unwrap());
    }
}

#[test]
fn reload_removes_deleted_range_anchor() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("anchor.scene.ron");
    let mut scene = doc(8);
    scene.entities = vec![SceneEntity::new(id(1), "A"), SceneEntity::new(id(2), "B")];
    let mut workspace = DocumentWorkspace::new();
    let tab = workspace
        .open_scene(session(scene.clone(), Some(&path)))
        .unwrap();
    let selection = workspace.selection_mut(tab).unwrap();
    selection.replace([id(1)]);
    selection.select(id(2), crate::SelectionMode::Range, &[id(2)]);
    assert_eq!(selection.anchor(), Some(id(1)));
    scene.entities.remove(0);
    scene.write(&path).unwrap();
    assert!(workspace.reload_document(tab).unwrap());
    let selection = workspace.session(tab).unwrap().selection();
    assert_eq!(selection.entities(), [id(2)]);
    assert_eq!(selection.anchor(), Some(id(2)));
}

#[test]
fn close_document_prunes_sources_before_notifying_closed() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    struct PanicOnClosed {
        expected: DocumentId,
        saw_closed: Arc<AtomicBool>,
    }

    impl DocumentWorkspaceObserver for PanicOnClosed {
        fn workspace_changed(&mut self, change: DocumentWorkspaceChange<'_>) {
            if matches!(change, DocumentWorkspaceChange::Closed(id) if id == self.expected) {
                self.saw_closed.store(true, Ordering::Release);
                panic!("observer abort inside Closed notification");
            }
        }
    }

    let prefab = session(doc(50), None);
    let doc_id = prefab.document().scene().id;
    let saw_closed = Arc::new(AtomicBool::new(false));
    let mut workspace = DocumentWorkspace::with_observer(PanicOnClosed {
        expected: doc_id,
        saw_closed: Arc::clone(&saw_closed),
    });
    let asset = AssetId::try_from_uuid(id(50).as_uuid()).unwrap();
    let opened = workspace.open_prefab(asset, prefab).unwrap();
    assert_eq!(opened, doc_id);
    assert_eq!(workspace.sources.get(&asset), Some(&doc_id));

    // If `sources.retain` ran after `notify(Closed)`, unwinding from the observer would leave
    // the closed prefab dangling in `workspace.sources`.
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = workspace.close_document(doc_id);
    }));
    assert!(result.is_err());
    assert!(saw_closed.load(Ordering::Acquire));
    assert!(!workspace.sources.contains_key(&asset));
    assert!(workspace.sources.values().all(|&id| id != doc_id));
}

struct ThreeLayerFixture {
    workspace: DocumentWorkspace,
    base_asset: AssetId,
    enemy_base: DocumentId,
    boss_variant: DocumentId,
    chapter_02: DocumentId,
    other_scene: DocumentId,
}

impl ThreeLayerFixture {
    fn new(folder: Option<&Path>) -> Self {
        use nara_scene::authoring::{RawRon, prefab::PrefabVariant};

        let mut workspace = DocumentWorkspace::new();
        let base_asset = AssetId::try_from_uuid(id(501).as_uuid()).unwrap();
        let variant_asset = AssetId::try_from_uuid(id(502).as_uuid()).unwrap();

        let mut base_doc = doc(511);
        let mut root = SceneEntity::new(id(51), "EnemyBase");
        root.components.insert(
            component(),
            SceneComponent::known(
                ComponentSchemaVersion::ONE,
                ComponentValue::map([("slots", slots(&[1, 2]))]),
            ),
        );
        base_doc.entities.push(root);
        let base_path = folder.map(|f| f.join("enemy_base.prefab.ron"));
        let enemy_base = workspace
            .open_prefab(base_asset, session(base_doc, base_path.as_deref()))
            .unwrap();

        // Boss variant inherits enemy_base and shadows `slots[0] = 50`.
        let mut boss_doc = doc(512);
        let mut variant = PrefabVariant::new(base_asset);
        variant.overrides.insert(
            "example.Inventory::slots[0]".into(),
            RawRon::from_ron("50").unwrap(),
        );
        boss_doc.variant = Some(variant);
        let boss_path = folder.map(|f| f.join("boss.prefab.ron"));
        let mut boss_session = session(boss_doc, boss_path.as_deref());
        boss_session
            .set_prefabs(workspace.session(enemy_base).unwrap().prefabs.clone())
            .unwrap();
        let boss_variant = workspace.open_prefab(variant_asset, boss_session).unwrap();

        let mut open_scene = |doc_num: u64, mount_id: u64, asset: AssetId, file: &str| {
            let mut scene = doc(doc_num);
            let mut mount = SceneEntity::new(id(mount_id), "Mount");
            mount.prefab = Some(PrefabInstance::new(asset));
            scene.entities.push(mount);
            let path = folder.map(|f| f.join(file));
            workspace
                .open_scene(session(scene, path.as_deref()))
                .unwrap()
        };
        let chapter_02 = open_scene(513, 52, variant_asset, "chapter_02.scene.ron");
        let other_scene = open_scene(514, 53, variant_asset, "other.scene.ron");

        Self {
            workspace,
            base_asset,
            enemy_base,
            boss_variant,
            chapter_02,
            other_scene,
        }
    }
}

#[test]
fn three_document_atomic_apply_clears_shadowed_variant_override_and_undoes_from_any_tab() {
    let folder = tempfile::tempdir().unwrap();
    let ThreeLayerFixture {
        mut workspace,
        base_asset,
        enemy_base,
        boss_variant,
        chapter_02,
        other_scene: _,
    } = ThreeLayerFixture::new(Some(folder.path()));

    // Initial state: base=[1,2], boss=[50,2], chapter_02=[50,2].
    assert_eq!(projected(&workspace, enemy_base), slots(&[1, 2]));
    assert_eq!(projected(&workspace, boss_variant), slots(&[50, 2]));
    assert_eq!(projected(&workspace, chapter_02), slots(&[50, 2]));

    // Chapter overrides `slots[0]` to 99.
    workspace
        .apply(chapter_02, set(52, "slots[0]", ComponentValue::U64(99)))
        .unwrap();
    assert_eq!(projected(&workspace, chapter_02), slots(&[99, 2]));
    let edit = workspace
        .session(chapter_02)
        .unwrap()
        .prefab_overrides(id(52))
        .pop()
        .unwrap();

    // Test RevertPrefabOverrideToLayer: RootBase restores 1 (by writing an override matching
    // enemy_base since boss shadows it at 50), while Immediate reverts back to 50.
    workspace
        .apply(
            chapter_02,
            EditorCommand::RevertPrefabOverrideToLayer {
                edit: edit.clone(),
                target: PrefabLayerTarget::RootBase,
            },
        )
        .unwrap();
    assert_eq!(projected(&workspace, chapter_02), slots(&[1, 2]));
    workspace.undo(chapter_02).unwrap();
    assert_eq!(projected(&workspace, chapter_02), slots(&[99, 2]));

    // Apply directly from chapter_02 -> RootBase (enemy_base), atomically clearing the shadowed
    // override in intermediate boss.prefab.ron (pure variant-only ScenePatch!) AND chapter_02!
    let plan = workspace
        .prepare_prefab_apply_to_layer(chapter_02, &edit, PrefabLayerTarget::RootBase)
        .unwrap();
    assert_eq!(plan.target.asset, base_asset);
    assert_eq!(plan.target.source, enemy_base);
    assert_eq!(plan.target.participants.len(), 3);
    assert!(plan.target.participants.contains(&enemy_base));
    assert!(plan.target.participants.contains(&boss_variant));
    assert!(plan.target.participants.contains(&chapter_02));

    let _tx = workspace.confirm_prefab_apply(plan).unwrap();

    // All three documents now project [99, 2], boss variant's shadowed override was cleared,
    // and chapter_02's override was cleared!
    assert_eq!(projected(&workspace, enemy_base), slots(&[99, 2]));
    assert_eq!(projected(&workspace, boss_variant), slots(&[99, 2]));
    assert_eq!(projected(&workspace, chapter_02), slots(&[99, 2]));
    assert!(
        workspace
            .session(boss_variant)
            .unwrap()
            .document()
            .scene()
            .variant
            .as_ref()
            .unwrap()
            .overrides
            .is_empty()
    );
    assert!(
        workspace
            .session(chapter_02)
            .unwrap()
            .prefab_overrides(id(52))
            .is_empty()
    );

    // Single Undo and Redo from ANY of the 3 tabs atomically restores/reapplies all 3!
    for initiator in [chapter_02, boss_variant, enemy_base] {
        assert!(workspace.undo(initiator).unwrap());
        assert_eq!(projected(&workspace, enemy_base), slots(&[1, 2]));
        assert_eq!(projected(&workspace, boss_variant), slots(&[50, 2]));
        assert_eq!(projected(&workspace, chapter_02), slots(&[99, 2]));
        assert!(
            !workspace
                .session(boss_variant)
                .unwrap()
                .document()
                .scene()
                .variant
                .as_ref()
                .unwrap()
                .overrides
                .is_empty()
        );
        assert!(workspace.redo(initiator).unwrap());
        assert_eq!(projected(&workspace, enemy_base), slots(&[99, 2]));
        assert_eq!(projected(&workspace, boss_variant), slots(&[99, 2]));
        assert_eq!(projected(&workspace, chapter_02), slots(&[99, 2]));
        assert!(
            workspace
                .session(boss_variant)
                .unwrap()
                .document()
                .scene()
                .variant
                .as_ref()
                .unwrap()
                .overrides
                .is_empty()
        );
    }

    // Prefab -> ParentPrefab (prefab-as-consumer lifted restriction!):
    // Edit boss_variant directly and apply upward into enemy_base atomically!
    workspace
        .apply(boss_variant, set(51, "slots[1]", ComponentValue::U64(77)))
        .unwrap();
    assert_eq!(projected(&workspace, boss_variant), slots(&[99, 77]));
    let boss_edit = workspace
        .session(boss_variant)
        .unwrap()
        .prefab_overrides(id(51))
        .pop()
        .unwrap();
    let boss_plan = workspace
        .prepare_prefab_apply_to_layer(boss_variant, &boss_edit, PrefabLayerTarget::Immediate)
        .unwrap();
    workspace.confirm_prefab_apply(boss_plan).unwrap();
    assert_eq!(projected(&workspace, enemy_base), slots(&[99, 77]));
    assert_eq!(projected(&workspace, boss_variant), slots(&[99, 77]));
    assert!(workspace.undo(enemy_base).unwrap());
    assert_eq!(projected(&workspace, enemy_base), slots(&[99, 2]));
    assert_eq!(projected(&workspace, boss_variant), slots(&[99, 77]));
    assert!(workspace.redo(boss_variant).unwrap());
    assert_eq!(projected(&workspace, enemy_base), slots(&[99, 77]));
}

#[test]
fn upward_apply_rejects_unrepresentable_private_entity_reference() {
    use nara_scene::authoring::prefab::PrefabVariant;

    let ref_comp = ComponentTypeId::new("example.Link");
    let schema = ComponentSchema::new(ref_comp.clone(), "Link", ComponentSchemaVersion::ONE)
        .with_capabilities(ComponentCapability::SCENE_AUTHORING)
        .with_fields([ComponentFieldSchema::optional(
            ComponentFieldId::new("target"),
            "Target",
            "target".parse().unwrap(),
            ComponentValueShape::optional(ComponentValueShape::EntityRef),
        )
        .with_capabilities([
            ComponentCapability::Scene,
            ComponentCapability::Inspect,
            ComponentCapability::Edit,
            ComponentCapability::EntityRef,
        ])]);
    let reg = EditorRegistry::new(
        [],
        ComponentSchemaCatalog::from_components([schema]).unwrap(),
    )
    .unwrap();
    let make_session =
        |scene: SceneDocument| EditorSession::new(EditorDocument::new(scene).unwrap(), reg.clone());

    let mut workspace = DocumentWorkspace::new();
    let base_asset = AssetId::try_from_uuid(id(601).as_uuid()).unwrap();
    let var_asset = AssetId::try_from_uuid(id(602).as_uuid()).unwrap();

    let mut base_doc = doc(611);
    let mut root = SceneEntity::new(id(61), "Base");
    root.components.insert(
        ref_comp.clone(),
        SceneComponent::known(
            ComponentSchemaVersion::ONE,
            ComponentValue::map([("target", ComponentValue::Null)]),
        ),
    );
    base_doc.entities.push(root);
    let base_id = workspace
        .open_prefab(base_asset, make_session(base_doc))
        .unwrap();

    let mut var_doc = doc(612);
    var_doc.variant = Some(PrefabVariant::new(base_asset));
    let mut var_session = make_session(var_doc);
    var_session
        .set_prefabs(workspace.session(base_id).unwrap().prefabs.clone())
        .unwrap();
    let _var_id = workspace.open_prefab(var_asset, var_session).unwrap();

    let mut scene = doc(613);
    let mut mount = SceneEntity::new(id(62), "Mount");
    mount.prefab = Some(PrefabInstance::new(var_asset));
    let private_entity = SceneEntity::new(id(63), "PrivateSceneEntity");
    scene.entities = vec![mount, private_entity];
    let scene_id = workspace.open_scene(make_session(scene)).unwrap();

    // Point the prefab mount's `target` to a private scene-only entity, then try to apply upward.
    workspace
        .apply(
            scene_id,
            EditorCommand::SetField {
                entities: vec![id(62)],
                component: ref_comp,
                path: "target".parse().unwrap(),
                value: ComponentValue::EntityReference(id(63)),
            },
        )
        .unwrap();
    let edit = workspace
        .session(scene_id)
        .unwrap()
        .prefab_overrides(id(62))
        .pop()
        .unwrap();
    let Err(err) =
        workspace.prepare_prefab_apply_to_layer(scene_id, &edit, PrefabLayerTarget::RootBase)
    else {
        panic!("expected PrefabReferenceScope error for private entity");
    };
    assert!(
        matches!(err, EditorError::PrefabReferenceScope(found) if found == id(63)),
        "expected PrefabReferenceScope for private entity, got {err:?}"
    );
}

#[test]
fn overlapping_n_doc_transactions_and_capacity_eviction_block_atomically() {
    let ThreeLayerFixture {
        mut workspace,
        enemy_base,
        boss_variant,
        chapter_02,
        other_scene,
        ..
    } = ThreeLayerFixture::new(None);

    // T1(enemy_base, boss_variant, chapter_02)
    workspace
        .apply(chapter_02, set(52, "slots[0]", ComponentValue::U64(99)))
        .unwrap();
    let edit1 = workspace
        .session(chapter_02)
        .unwrap()
        .prefab_overrides(id(52))
        .pop()
        .unwrap();
    let plan1 = workspace
        .prepare_prefab_apply_to_layer(chapter_02, &edit1, PrefabLayerTarget::RootBase)
        .unwrap();
    let tx1 = workspace.confirm_prefab_apply(plan1).unwrap();

    // T2(boss_variant, other_scene): apply an override from other_scene -> Immediate (boss_variant).
    workspace
        .apply(other_scene, set(53, "slots[1]", ComponentValue::U64(44)))
        .unwrap();
    let edit2 = workspace
        .session(other_scene)
        .unwrap()
        .prefab_overrides(id(53))
        .pop()
        .unwrap();
    let plan2 = workspace
        .prepare_prefab_apply_to_layer(other_scene, &edit2, PrefabLayerTarget::Immediate)
        .unwrap();
    let _tx2 = workspace.confirm_prefab_apply(plan2).unwrap();

    // Overlapping T1(A,B,C) + T2(B,D): undoing from chapter_02 (C) MUST be blocked because
    // boss_variant (B) is now at T2's boundary, NOT T1's — leaving all 4 tabs untouched!
    let revisions_before = workspace.revisions();
    let blocked = workspace.undo(chapter_02).unwrap_err();
    assert!(matches!(
        blocked,
        EditorError::PairedHistoryBlocked {
            transaction,
            blocking_doc,
            reason: PairedHistoryBlockReason::CursorNotAtBoundary,
        } if transaction == tx1 && blocking_doc == boss_variant
    ));
    assert_eq!(workspace.revisions(), revisions_before);

    // Undoing T2 from other_scene (D) unlocks T1, then undoing T1 from enemy_base (A) succeeds!
    assert!(workspace.undo(other_scene).unwrap());
    assert_eq!(projected(&workspace, boss_variant), slots(&[99, 2]));
    assert!(workspace.undo(enemy_base).unwrap());
    assert_eq!(projected(&workspace, enemy_base), slots(&[1, 2]));
    assert_eq!(projected(&workspace, boss_variant), slots(&[50, 2]));
    assert_eq!(projected(&workspace, chapter_02), slots(&[99, 2]));

    // Redo T1 back and verify capacity eviction on a participant (`chapter_02`) of the 3-doc
    // transaction is blocked by `WouldDiscardPartnerBoundary`, leaving all 3 tabs untouched!
    assert!(workspace.redo(chapter_02).unwrap());
    // chapter_02 currently has 2 entries: [set_slot, T1]. After 254 edits, set_slot is still at 0;
    // the 255th edit evicts set_slot (putting T1 at index 0), and the 256th edit tries to evict T1!
    for i in 0..255 {
        workspace
            .apply(chapter_02, rename(52, format!("Chapter edit {i}")))
            .unwrap();
    }
    let rev_at_cap = workspace.revisions();
    let eviction = workspace
        .apply(chapter_02, rename(52, "Evicting edit"))
        .unwrap_err();
    assert!(matches!(
        eviction,
        EditorError::PairedHistoryBlocked {
            transaction,
            reason: PairedHistoryBlockReason::WouldDiscardPartnerBoundary,
            ..
        } if transaction == tx1
    ));
    assert_eq!(workspace.revisions(), rev_at_cap);
}

#[test]
fn multi_document_save_obligations_and_cas_preflight_enforce_dag_order() {
    let folder = tempfile::tempdir().unwrap();
    let ThreeLayerFixture {
        mut workspace,
        enemy_base,
        boss_variant,
        chapter_02,
        ..
    } = ThreeLayerFixture::new(Some(folder.path()));

    workspace
        .apply(chapter_02, set(52, "slots[0]", ComponentValue::U64(88)))
        .unwrap();
    let edit = workspace
        .session(chapter_02)
        .unwrap()
        .prefab_overrides(id(52))
        .pop()
        .unwrap();
    let plan = workspace
        .prepare_prefab_apply_to_layer(chapter_02, &edit, PrefabLayerTarget::RootBase)
        .unwrap();
    workspace.confirm_prefab_apply(plan).unwrap();

    // Save prerequisites MUST enforce enemy_base -> boss_variant -> chapter_02.
    let chapter_prereqs = workspace.save_prerequisites(chapter_02).unwrap();
    assert!(chapter_prereqs.contains(&enemy_base), "{chapter_prereqs:?}");
    assert!(
        chapter_prereqs.contains(&boss_variant),
        "{chapter_prereqs:?}"
    );
    let boss_prereqs = workspace.save_prerequisites(boss_variant).unwrap();
    assert_eq!(boss_prereqs, [enemy_base]);

    // Out-of-order save on chapter_02 or boss_variant MUST fail before writing any bytes!
    let chapter_path = workspace
        .session(chapter_02)
        .unwrap()
        .document()
        .path()
        .unwrap()
        .to_owned();
    let chapter_disk_before = fs::read(&chapter_path).unwrap();
    assert!(workspace.save(chapter_02).is_err());
    assert!(workspace.save(boss_variant).is_err());
    assert_eq!(fs::read(&chapter_path).unwrap(), chapter_disk_before);

    // CAS preflight failure: externally modify enemy_base on disk; save(enemy_base) rejects
    // without clobbering disk!
    let base_path = workspace
        .session(enemy_base)
        .unwrap()
        .document()
        .path()
        .unwrap()
        .to_owned();
    let mut external_bytes = fs::read(&base_path).unwrap();
    external_bytes.push(b'\n');
    fs::write(&base_path, &external_bytes).unwrap();
    assert!(matches!(
        workspace.save(enemy_base),
        Err(EditorError::ExternalModification(path)) if path == base_path
    ));
    assert_eq!(fs::read(&base_path).unwrap(), external_bytes);

    // Restore original disk bytes (or reload clean) and save all in topological order!
    let base_disk_clean = workspace
        .session(enemy_base)
        .unwrap()
        .document()
        .saved_scene
        .as_deref()
        .unwrap()
        .clone();
    base_disk_clean
        .write_with(
            &base_path,
            workspace
                .session(enemy_base)
                .unwrap()
                .registry()
                .catalog()
                .components(),
        )
        .unwrap();
    let save_plan = workspace.prepare_save_all().unwrap();
    let base_pos = save_plan
        .order
        .iter()
        .position(|&d| d == enemy_base)
        .unwrap();
    let boss_pos = save_plan
        .order
        .iter()
        .position(|&d| d == boss_variant)
        .unwrap();
    let chapter_pos = save_plan
        .order
        .iter()
        .position(|&d| d == chapter_02)
        .unwrap();
    assert!(base_pos < boss_pos && boss_pos < chapter_pos);
    for doc_id in save_plan.order {
        workspace.save(doc_id).unwrap();
    }
    assert!(!workspace.session(enemy_base).unwrap().is_dirty());
    assert!(!workspace.session(boss_variant).unwrap().is_dirty());
    assert!(!workspace.session(chapter_02).unwrap().is_dirty());
}

#[test]
fn abandoned_ordinary_gestures_restore_history_before_edit_save_and_close() {
    let folder = tempfile::tempdir().unwrap();
    let Fixture {
        mut workspace,
        first,
        sibling,
        ..
    } = Fixture::new(Some(folder.path()));
    drop(workspace.begin_gesture(first).unwrap());
    workspace.apply(first, rename(2, "One")).unwrap();
    workspace.apply(first, rename(2, "Two")).unwrap();
    workspace.undo(first).unwrap();
    let before = workspace.session(first).unwrap().document.scene.clone();
    let owner = workspace.begin_gesture(first).unwrap();
    let retained = owner.clone();
    drop(owner);
    workspace
        .apply_gesture(
            first,
            &retained,
            EditorCommand::Create(SceneEntity::new(id(202), "Transient")),
        )
        .unwrap();
    assert!(matches!(
        workspace.prepare_close(0),
        Err(EditorError::GestureActive)
    ));
    assert!(matches!(
        workspace.apply(sibling, rename(3, "Blocked")),
        Err(EditorError::GestureActive)
    ));
    drop(retained);
    assert_eq!(workspace.prepare_close(0).unwrap().dirty_documents, [first]);
    workspace.save(first).unwrap();
    let tab = workspace.session(first).unwrap();
    assert_eq!(tab.document.scene, before);
    assert_eq!(tab.document.saved_scene.as_deref(), Some(&before));
    assert!(workspace.redo(first).unwrap());
    assert!(workspace.undo(first).unwrap());
    assert!(workspace.undo(first).unwrap());
    assert!(workspace.redo(first).unwrap());
    let owner = workspace.begin_gesture(first).unwrap();
    workspace
        .apply_gesture(first, &owner, EditorCommand::Delete(vec![id(2)]))
        .unwrap();
    drop(owner);
    assert!(workspace.prepare_close(0).unwrap().is_clean());
    workspace.close_document(sibling).unwrap();
    assert_eq!(workspace.session(first).unwrap().document.scene, before);
    assert!(workspace.redo(first).unwrap());
}

#[test]
fn abandoned_ordinary_source_preview_restores_all_open_consumers() {
    let folder = tempfile::tempdir().unwrap();
    let Fixture {
        mut workspace,
        source,
        first,
        sibling,
        second_sibling,
    } = Fixture::new(Some(folder.path()));
    let owner = workspace.begin_gesture(source).unwrap();
    workspace
        .apply_gesture(source, &owner, set(1, "slots", slots(&[9])))
        .unwrap();
    drop(owner);
    assert!(workspace.prepare_close(0).unwrap().is_clean());
    assert_eq!(projected(&workspace, first), slots(&[9]));
    workspace.apply(first, rename(2, "After")).unwrap();
    for id in [first, sibling, second_sibling] {
        assert_eq!(projected(&workspace, id), slots(&[1, 2]));
    }
    assert!(!workspace.undo(source).unwrap());
}

#[test]
fn direct_and_staged_edits_publish_exactly_once() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct Count(Arc<AtomicUsize>);
    impl DocumentWorkspaceObserver for Count {
        fn workspace_changed(&mut self, change: DocumentWorkspaceChange<'_>) {
            if matches!(change, DocumentWorkspaceChange::Edited) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    let Fixture {
        mut workspace,
        first,
        source,
        ..
    } = Fixture::new(None);
    let count = Arc::new(AtomicUsize::new(0));
    workspace.observer = Some(Box::new(Count(count.clone())));
    for (tab, entity) in [(first, 2), (source, 1)] {
        assert!(workspace.apply(tab, rename(entity, "Different")).unwrap());
        assert!(!workspace.apply(tab, rename(entity, "Different")).unwrap());
        assert!(workspace.undo(tab).unwrap());
        assert!(workspace.redo(tab).unwrap());
        assert_eq!(count.swap(0, Ordering::Relaxed), 3);
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn save_project() -> (tempfile::TempDir, crate::EditorProject) {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir(root.path().join("assets")).unwrap();
    fs::write(
        root.path().join("nara.toml"),
        "[project]\nname='Saves'\nversion='1.0.0'\n",
    )
    .unwrap();
    let project = crate::EditorProject::open(root.path()).unwrap();
    (root, project)
}

#[test]
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn ordinary_dirty_mount_blocks_save_new_and_copy_including_preexisting_mounts() {
    use nara_core::vfs::VfsPath;
    let (_root, mut project) = save_project();
    let Fixture {
        mut workspace,
        source,
        first,
        ..
    } = Fixture::new(Some(project.asset_directory()));
    let asset = AssetId::try_from_uuid(id(99).as_uuid()).unwrap();
    let mut mount = SceneEntity::new(id(50), "New");
    mount.prefab = Some(PrefabInstance::new(asset));
    let untitled = workspace.open_scene(session(doc(51), None)).unwrap();
    workspace
        .apply(untitled, EditorCommand::Create(mount.clone()))
        .unwrap();
    let named = workspace.open_scene(session(doc(52), None)).unwrap();
    let (named_asset, _) = workspace
        .save_new_scene(
            &mut project,
            named,
            &VfsPath::new("named.scene.ron").unwrap(),
            0,
        )
        .unwrap();
    workspace
        .apply(named, EditorCommand::Create(mount))
        .unwrap();
    workspace
        .apply(source, set(1, "slots", slots(&[99])))
        .unwrap();
    let destination = VfsPath::new("copy.scene.ron").unwrap();
    let check = |err| {
        assert!(
            matches!(err, crate::ProjectError::Document(EditorError::SavePrerequisites { prerequisites, .. }) if prerequisites == [source])
        )
    };
    let result = workspace.save_selected(&mut project, |_| Some(named_asset), 0, Some(named));
    assert!(result.saved_documents.is_empty());
    let [WorkspaceSaveError::Write(_, error)] = result.failures.as_slice() else {
        panic!("unexpected save result: {result:?}")
    };
    assert!(
        matches!(error.as_ref(), EditorError::SavePrerequisites {prerequisites,..} if prerequisites == &[source])
    );
    check(
        workspace
            .save_new_scene(&mut project, untitled, &destination, 0)
            .unwrap_err(),
    );
    for original in [first, named] {
        check(
            workspace
                .save_scene_copy(&mut project, original, doc(53).id, &destination)
                .unwrap_err(),
        );
    }
    assert!(
        !project
            .asset_directory()
            .join(destination.as_str())
            .exists()
    );
}

#[test]
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn published_saves_keep_identity_baselines_and_warnings_after_sync_failure() {
    use crate::document::{disk::FAIL_SCENE_SYNC, journal::FAIL_MANIFEST_SYNC};
    use nara_core::vfs::VfsPath;
    let (root, mut project) = save_project();
    let mut ws = DocumentWorkspace::new();
    let mut scene = doc(71);
    scene.entities.push(SceneEntity::new(id(72), "Before"));
    let original = ws.open_scene(session(scene, None)).unwrap();
    let path = VfsPath::new("original.scene.ron").unwrap();
    let copy_path = VfsPath::new("copy.scene.ron").unwrap();
    let copy = doc(73).id;
    let verify = |ws: &DocumentWorkspace,
                  project: &crate::EditorProject,
                  tab,
                  asset,
                  path: &VfsPath,
                  summary: WorkspaceSaveSummary| {
        assert!(summary.failures.is_empty(), "{summary:?}");
        assert_eq!(summary.saved_documents, [tab]);
        assert_eq!(summary.warnings.len(), 1);
        let session = ws.session(tab).unwrap();
        assert!(!session.is_dirty());
        session.document.check_baseline().unwrap();
        assert_eq!(project.asset_reference(path).unwrap().id, asset);
        let reopened = crate::EditorProject::open(root.path()).unwrap();
        assert_eq!(reopened.asset_reference(path).unwrap().id, asset);
        assert_eq!(
            reopened.open_document(path).unwrap().scene(),
            session.document.scene()
        );
    };
    FAIL_SCENE_SYNC.set(true);
    let (asset, summary) = ws.save_new_scene(&mut project, original, &path, 0).unwrap();
    verify(&ws, &project, original, asset, &path, summary);
    ws.apply(original, rename(72, "After")).unwrap();
    FAIL_SCENE_SYNC.set(true);
    let summary = ws.save_selected(&mut project, |_| Some(asset), 0, Some(original));
    verify(&ws, &project, original, asset, &path, summary);
    assert!(
        ws.save_selected(&mut project, |_| Some(asset), 0, None)
            .saved_documents
            .is_empty()
    );
    assert!(ws.session(original).unwrap().last_save_warning().is_none());
    FAIL_SCENE_SYNC.set(true);
    let (new_asset, summary) = ws
        .save_scene_copy(&mut project, original, copy, &copy_path)
        .unwrap();
    assert_ne!(new_asset, asset);
    verify(&ws, &project, copy, new_asset, &copy_path, summary);
    let mut standalone = EditorSession::new(project.open_document(&path).unwrap(), registry());
    standalone.apply(rename(72, "Standalone")).unwrap();
    FAIL_SCENE_SYNC.set(true);
    standalone.save().unwrap();
    assert!(standalone.last_save_warning().is_some());
    assert!(!standalone.is_dirty());
    standalone.document.check_baseline().unwrap();
    standalone.save().unwrap();
    assert_eq!(standalone.last_save_warning(), None);
    ws.open_scene(standalone).unwrap();
    for tab in [original, copy] {
        ws.apply(tab, rename(72, "Both")).unwrap();
    }
    FAIL_MANIFEST_SYNC.set(true);
    let summary = ws.save_selected(
        &mut project,
        |id| Some(if id == copy { new_asset } else { asset }),
        0,
        None,
    );
    assert!(summary.failures.is_empty(), "{summary:?}");
    assert_eq!(summary.warnings.len(), 1);
    assert_eq!(summary.saved_documents.len(), 2);
    assert!(ws.pending_saves.is_empty());
    assert!(ws.prepare_close(0).unwrap().is_clean());
    for tab in [original, copy] {
        ws.session(tab).unwrap().document.check_baseline().unwrap();
    }
    assert!(
        !nara_core::ProjectWorkspaceLayout::new(root.path())
            .save_journal_pending()
            .exists()
    );
}

#[test]
fn standalone_save_rolls_back_an_abandoned_structural_edit() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("standalone.scene.ron");
    let mut tab = session(doc(91), Some(&path));
    let token = tab.begin_gesture().unwrap();
    tab.apply_gesture(
        &token,
        EditorCommand::Create(SceneEntity::new(id(92), "Transient")),
    )
    .unwrap();
    drop(token);
    tab.save().unwrap();
    assert_eq!(SceneDocument::read(path).unwrap(), doc(91));
    assert!(!tab.gesture_active());
    assert!(!tab.can_undo());
}

#[test]
fn abandoned_mount_is_absent_from_save_prerequisites() {
    let Fixture {
        mut workspace,
        source,
        ..
    } = Fixture::new(None);
    workspace
        .apply(source, set(1, "slots", slots(&[9])))
        .unwrap();
    let scene = workspace.open_scene(session(doc(81), None)).unwrap();
    let mut mount = SceneEntity::new(id(82), "Temporary");
    mount.prefab = Some(PrefabInstance::new(
        AssetId::try_from_uuid(id(99).as_uuid()).unwrap(),
    ));
    let owner = workspace.begin_gesture(scene).unwrap();
    workspace
        .apply_gesture(scene, &owner, EditorCommand::Create(mount))
        .unwrap();
    assert!(matches!(
        workspace.save_prerequisites(scene),
        Err(EditorError::GestureActive)
    ));
    drop(owner);
    assert!(workspace.save_prerequisites(scene).unwrap().is_empty());
    assert!(workspace.poll_gizmo_lease().unwrap());
    assert!(workspace.save_prerequisites(scene).unwrap().is_empty());
}

#[test]
fn abandoned_preview_allows_history_copy_and_confirmable_prefab_plans() {
    let mut fixture = Fixture::new(None);
    let edit = fixture.override_first(&[8]);
    let Fixture {
        mut workspace,
        first,
        source,
        ..
    } = fixture;
    workspace.selection_mut(first).unwrap().replace([id(2)]);
    let owner = workspace.begin_gesture(first).unwrap();
    workspace
        .apply_gesture(first, &owner, rename(2, "Preview"))
        .unwrap();
    assert!(!workspace.undo_status(first).available);
    assert!(matches!(
        workspace.copy_selected_entities(first),
        Err(EditorError::GestureActive)
    ));
    drop(owner);
    assert!(workspace.undo_status(first).available);
    assert!(workspace.session(first).unwrap().can_undo());
    assert!(workspace.copy_selected_entities(first).unwrap());
    assert_eq!(
        workspace.session(first).unwrap().document.scene.entities[0].name,
        "Mount"
    );
    let owner = workspace.begin_gesture(source).unwrap();
    workspace
        .apply_gesture(source, &owner, set(1, "slots", slots(&[4])))
        .unwrap();
    drop(owner);
    let plan = workspace.prepare_prefab_apply(first, &edit).unwrap();
    workspace.confirm_prefab_apply(plan).unwrap();
    assert_eq!(projected(&workspace, first), slots(&[8]));
    let mut scene = doc(81);
    scene.entities.push(SceneEntity::new(id(82), "Row"));
    let mut standalone = session(scene, None);
    standalone.selection_mut().replace([id(82)]);
    drop(standalone.begin_gesture().unwrap());
    assert!(standalone.copy_selected_entities().unwrap());
}

#[test]
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn rejected_new_and_copy_paths_create_no_document_locks() {
    use nara_core::vfs::VfsPath;
    let (_root, mut project) = save_project();
    let mut ws = DocumentWorkspace::new();
    let named = ws.open_scene(session(doc(71), None)).unwrap();
    ws.save_new_scene(
        &mut project,
        named,
        &VfsPath::new("original.scene.ron").unwrap(),
        0,
    )
    .unwrap();
    let untitled = ws.open_scene(session(doc(72), None)).unwrap();
    for name in [
        "nested/bad.txt",
        ".hidden/ok.scene.ron",
        "nested/.bad.scene.ron",
    ] {
        let path = VfsPath::new(name).unwrap();
        let dir = project
            .asset_directory()
            .join(name)
            .parent()
            .unwrap()
            .to_owned();
        fs::create_dir_all(&dir).unwrap();
        assert!(matches!(
            ws.save_new_scene(&mut project, untitled, &path, 0),
            Err(crate::ProjectError::NotScene(_))
        ));
        assert!(matches!(
            ws.save_scene_copy(&mut project, named, doc(73).id, &path),
            Err(crate::ProjectError::NotScene(_))
        ));
        assert_eq!(fs::read_dir(dir).unwrap().count(), 0);
    }
}

#[test]
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn failed_target_barrier_preserves_journal_and_recovers_every_published_baseline() {
    use nara_core::{ProjectWorkspaceLayout, vfs::VfsPath};
    let (root, mut project) = save_project();
    let mut ws = DocumentWorkspace::new();
    let mut ids = BTreeMap::new();
    for number in [71, 72] {
        let mut scene = doc(number);
        scene.entities.push(SceneEntity::new(id(73), "Before"));
        let tab = ws.open_scene(session(scene, None)).unwrap();
        fs::create_dir(project.asset_directory().join(number.to_string())).unwrap();
        let path = VfsPath::new(format!("{number}/level.scene.ron")).unwrap();
        let (asset, _) = ws.save_new_scene(&mut project, tab, &path, 0).unwrap();
        ids.insert(tab, asset);
        ws.enable_autosave(tab, project.asset_directory().parent().unwrap())
            .unwrap();
        ws.apply(tab, rename(73, "Published")).unwrap();
        assert!(ws.session(tab).unwrap().write_autosave().unwrap());
    }
    crate::document::disk::FAIL_SCENE_SYNC.set(true);
    let result = ws.save_selected(&mut project, |tab| ids.get(&tab).copied(), 0, None);
    assert!(result.failures.is_empty(), "{result:?}");
    assert_eq!(result.saved_documents.len(), 2);
    assert_eq!(result.warnings.len(), 1);
    assert_eq!(ws.pending_saves.len(), 2);
    let manifest = ProjectWorkspaceLayout::new(root.path()).save_journal_pending();
    assert!(manifest.exists());
    for (index, &tab) in ids.keys().enumerate() {
        assert!(
            manifest
                .with_file_name(format!("backup-{index}.tmp"))
                .exists()
        );
        let session = ws.session(tab).unwrap();
        assert!(!session.is_dirty());
        session.document.check_baseline().unwrap();
        assert!(session.autosave_cleanup().is_none());
    }
    let result = ws.save_selected(&mut project, |tab| ids.get(&tab).copied(), 0, None);
    assert!(result.failures.is_empty(), "{result:?}");
    assert_eq!(result.saved_documents.len(), 2);
    assert!(result.warnings.is_empty());
    assert!(ws.pending_saves.is_empty());
    assert!(!manifest.exists());
}

#[test]
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn standalone_prefab_overwrite_reports_durability_through_both_apis() {
    let (root, project) = save_project();
    let mut prefab = doc(80);
    prefab.entities.push(SceneEntity::new(id(81), "Before"));
    let path = project.asset_directory().join("piece.prefab.ron");
    prefab.write(&path).unwrap();
    let project = crate::EditorProject::open(root.path()).unwrap();
    let asset = project
        .asset_reference(&nara_core::vfs::VfsPath::new("piece.prefab.ron").unwrap())
        .unwrap()
        .id;
    let expected = BTreeMap::from([(asset, prefab.clone())]);
    prefab.entities[0].name = "Published".into();
    let catalog = ComponentSchemaCatalog::default();
    crate::document::disk::FAIL_SCENE_SYNC.set(true);
    let warning = project
        .write_prefab_with_warning(asset, &prefab, &expected, &catalog)
        .unwrap();
    assert!(warning.as_deref().unwrap().contains("piece.prefab.ron"));
    assert_eq!(project.last_prefab_save_warning(), warning);
    assert_eq!(SceneDocument::read(&path).unwrap(), prefab);
    let expected = BTreeMap::from([(asset, prefab.clone())]);
    crate::document::disk::FAIL_SCENE_SYNC.set(true);
    project
        .write_prefab(asset, &prefab, &expected, &catalog)
        .unwrap();
    assert!(project.last_prefab_save_warning().is_some());
    project
        .write_prefab(asset, &prefab, &expected, &catalog)
        .unwrap();
    assert!(project.last_prefab_save_warning().is_none());
}
