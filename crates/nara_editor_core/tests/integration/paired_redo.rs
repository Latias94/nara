use std::collections::BTreeMap;

use nara_core::{AssetId, DocumentId, EntityUuid};
use nara_editor_core::spatial_ai::ProposalWorkspace;
use nara_editor_core::{
    EditorCommand, EditorDocument, EditorError, EditorRegistry, EditorSession,
    PairedHistoryBlockReason, PairedTransactionId, PrefabFieldOverride,
};
use nara_reflect::{
    ComponentCapability, ComponentFieldId, ComponentFieldPath, ComponentFieldSchema,
    ComponentSchema, ComponentSchemaCatalog, ComponentSchemaVersion, ComponentTypeId,
    ComponentValue, ComponentValueKind, ComponentValueShape,
};
use nara_scene::authoring::{PrefabInstance, SceneComponent, SceneDocument, SceneEntity};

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

fn session(scene: SceneDocument) -> EditorSession {
    EditorSession::new(EditorDocument::new(scene).unwrap(), registry())
}

fn set(entity: u64, path: &str, value: ComponentValue) -> EditorCommand {
    EditorCommand::SetField {
        entities: vec![id(entity)],
        component: component(),
        path: path.parse::<ComponentFieldPath>().unwrap(),
        value,
    }
}

struct Fixture {
    workspace: ProposalWorkspace,
    source: DocumentId,
    first: DocumentId,
    siblings: [DocumentId; 2],
}

impl Fixture {
    fn new() -> Self {
        let mut workspace = ProposalWorkspace::new();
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
        let source = workspace.open_prefab(asset, session(prefab)).unwrap();
        let mut open_mount = |number| {
            let mut scene = doc(number + 11);
            let mut mount = SceneEntity::new(id(number), "Mount");
            mount.prefab = Some(PrefabInstance::new(asset));
            scene.entities.push(mount);
            workspace.open_scene(session(scene)).unwrap()
        };
        let first = open_mount(2);
        let siblings = [open_mount(3), open_mount(4)];
        Self {
            workspace,
            source,
            first,
            siblings,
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

    let mut fixture = Fixture::new();
    let transaction = apply_override(&mut fixture, &[10, 11]);
    let Fixture {
        mut workspace,
        first,
        source,
        siblings: [second, third],
    } = fixture;
    workspace.undo(first).unwrap();
    let documents = [first, source, second, third];
    let revisions = documents.map(|doc| workspace.session(doc).unwrap().revision());
    for (document, partner, entity) in [(first, source, 2), (source, first, 1)] {
        assert!(
            matches!(workspace.apply(document, rename(entity, "Branch")),
            Err(EditorError::PairedHistoryBlocked { transaction: found, blocking_doc, reason: PairedHistoryBlockReason::WouldDiscardPartnerBoundary })
            if found == transaction && blocking_doc == partner)
        );
        assert_eq!(
            documents.map(|doc| workspace.session(doc).unwrap().revision()),
            revisions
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
        assert_eq!(
            documents.map(|doc| workspace.session(doc).unwrap().revision()),
            revisions
        );
    }
    assert!(workspace.redo(source).unwrap());
}
