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
fn ordinary_source_scene_and_spatial_edits_cannot_split_paired_redo() {
    use nara_dev_protocol::editor_ipc::{
        EditorIpcErrorCode, ProposalDecisionWire, ProposalOpWire, ProposalStateWire,
        SubmitProposalWire,
    };

    let mut fixture = Fixture::new(None);
    let transaction = apply_override(&mut fixture, &[10, 11]);
    let Fixture {
        mut workspace,
        first,
        source,
        ..
    } = fixture;
    workspace.undo(first).unwrap();
    let revisions = workspace.revisions();
    for (document, partner, entity) in [(first, source, 2), (source, first, 1)] {
        assert!(
            matches!(workspace.apply(document, rename(entity, "Branch")),
            Err(EditorError::PairedHistoryBlocked { transaction: found, blocking_doc, reason: PairedHistoryBlockReason::WouldDiscardPartnerBoundary })
            if found == transaction && blocking_doc == partner)
        );
        let snapshot = workspace.authoring_snapshot(document).unwrap();
        let proposal_id = document.to_string();
        let proposal = SubmitProposalWire {
            proposal_id: proposal_id.clone(),
            document_id: document,
            expected_entity_revs: snapshot.expected_entity_revs([id(entity)]),
            base_scene_rev: snapshot.base_scene_rev,
            spatial_read_revs: BTreeMap::new(),
            ops: vec![ProposalOpWire::SetField {
                entity: id(entity),
                component: component().to_string(),
                field_path: "slots[0]".into(),
                value_ron: "99".into(),
            }],
            verify_badges: None,
            summary: None,
        };
        let status = workspace.submit_proposal(proposal).unwrap();
        assert_eq!(status.state, ProposalStateWire::Pending);
        assert!(!status.diffs.is_empty());
        let blocked = workspace
            .decide_proposal(ProposalDecisionWire::AcceptAll { proposal_id })
            .unwrap_err();
        assert_eq!(blocked.code, EditorIpcErrorCode::Conflict);
        assert!(blocked.message.contains(&partner.to_string()));
    }
    assert_eq!(workspace.revisions(), revisions);
    assert!(workspace.redo(source).unwrap());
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
