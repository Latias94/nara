use nara_editor_core::{
    DocumentWorkspace, EditorAssetAction, EditorCommand, EditorDocument, EditorExtensionBundle,
    EditorExtensionError, EditorExtensionId, EditorMenuExtension, EditorPanelDescriptor,
    EditorPanelDock, EditorRegistry, EditorSession, EditorValidationCommand,
    ExtensionCommandBinding, ExtensionContribution, ExtensionEditGrant, ExtensionHost,
    ExtensionHostError, ExtensionInput,
};

fn id(name: &str) -> EditorExtensionId {
    EditorExtensionId::new(format!("mygame.tools.{name}")).unwrap()
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod tool_cache {
    use nara_cook::{process::ProjectTrust, tool_cache::TOOL_DESCRIPTOR_CACHE_PATH};
    use nara_editor_core::{ProjectToolStatusSnapshot, ToolHealth};
    use std::fs;

    const CACHE: &str = r#"{
        "protocol_major":1,"project_identity":"Game",
        "manifest":{"target":"desktop","purpose":"runtime","host":"desktop","source":"game",
        "schema_providers":[],"products":[],"tools":[
            {"owner":"game","tool_id":"loot"},{"owner":"game","tool_id":"zones"}
        ]}}"#;

    #[test]
    fn cached_descriptors_grant_no_execution_rights() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        let read = |trust| ProjectToolStatusSnapshot::read_cache(root, "Game", trust);
        assert_eq!(
            read(ProjectTrust::Untrusted).active_health,
            Some(ToolHealth::Unavailable)
        );
        assert!(!root.join(".nara").exists());
        let path = root.join(TOOL_DESCRIPTOR_CACHE_PATH);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, CACHE).unwrap();
        for (trust, health) in [
            (ProjectTrust::Untrusted, ToolHealth::UntrustedCacheOnly),
            (ProjectTrust::Trusted, ToolHealth::Healthy),
        ] {
            let status = read(trust);
            assert_eq!(status.active_health, Some(health));
            assert_eq!(status.cached_tools.total, 2);
            assert_eq!(
                status.cached_tools.untrusted_cache,
                trust == ProjectTrust::Untrusted
            );
            assert_eq!(status.cached_tools.enabled, 0);
            assert_eq!(status.cached_tools.invalid, 0);
            assert!(status.active_tool.is_none() && status.diagnostic.is_none());
        }
        // The project worker acquires this lease before starting any executable.
        assert!(
            !nara_core::ProjectWorkspaceLayout::new(root)
                .tools_lock()
                .exists()
        );
        assert_eq!(fs::read_to_string(path).unwrap(), CACHE);
    }

    #[test]
    fn invalid_cache_discards_every_descriptor() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        let path = root.join(TOOL_DESCRIPTOR_CACHE_PATH);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        for text in [
            "{".to_owned(),
            CACHE.replace("Game", "Other"),
            CACHE.replace("zones", "loot"),
        ] {
            fs::write(&path, text).unwrap();
            let status =
                ProjectToolStatusSnapshot::read_cache(root, "Game", ProjectTrust::Untrusted);
            assert_eq!(status.active_health, Some(ToolHealth::Degraded));
            assert_eq!(status.cached_tools.invalid, 1);
            assert_eq!(status.cached_tools.total, 0);
            assert!(status.diagnostic.is_some());
            assert!(
                !nara_core::ProjectWorkspaceLayout::new(root)
                    .tools_lock()
                    .exists()
            );
        }
    }
}

fn menu(name: &str) -> EditorMenuExtension {
    EditorMenuExtension {
        id: id(name),
        menu_path: "Tools".into(),
        label: name.into(),
        shortcut: None,
        command_id: id("validate-drops"),
    }
}

#[test]
fn ids_validate_on_construction_and_deserialization() {
    for invalid in [
        "", " ", "single", ".a", "a.", "a..b", "a.b c", "a.é", "a.b/c",
    ] {
        assert!(matches!(
            EditorExtensionId::new(invalid),
            Err(EditorExtensionError::InvalidId(_))
        ));
        assert!(ron::from_str::<EditorExtensionId>(&format!("{invalid:?}")).is_err());
    }
    let key = id("validate-drops");
    let encoded = ron::to_string(&key).unwrap();
    assert_eq!(ron::from_str::<EditorExtensionId>(&encoded).unwrap(), key);
}

#[test]
fn descriptors_share_one_sorted_namespace_and_bundle_failure_is_atomic() {
    let mut host = ExtensionHost::default();
    let panel = EditorPanelDescriptor {
        id: id("panel"),
        title: "Loot".into(),
        blueprint_asset: Some("ui/loot.fretb".into()),
        default_dock: EditorPanelDock::Right,
    };
    let mut contribution = tools();
    contribution.bundle.menu_items = vec![menu("z"), menu("a")];
    contribution.bundle.panels.push(panel.clone());
    contribution
        .bundle
        .validation_commands
        .push(EditorValidationCommand {
            id: id("check"),
            label: "Check".into(),
            description: "Validate loot tables".into(),
            command_id: id("validate-drops"),
        });
    host.install(contribution).unwrap();
    let mut invalid = tools();
    invalid.bundle.panels.push(panel.clone());
    invalid.bundle.menu_items = vec![menu("b"), menu("panel")];
    assert!(
        matches!(host.install(invalid), Err(ExtensionHostError::Descriptor(EditorExtensionError::DuplicateId(key))) if key == id("panel"))
    );
    let registry = host.catalog();
    assert_eq!(registry.panels().next(), Some(&panel));
    assert_eq!(
        registry.validation_commands().next().unwrap().id,
        id("check")
    );
    assert_eq!(
        registry.menu_items().cloned().collect::<Vec<_>>(),
        [menu("a"), menu("z")]
    );
}

#[test]
fn asset_actions_match_exact_extensions_and_wildcards_in_id_order() {
    let mut host = ExtensionHost::default();
    let mut contribution = tools();
    for (name, extensions) in [
        ("scene", vec![".scene.ron".into()]),
        ("image", vec![".png".into()]),
        ("all", vec![]),
    ] {
        contribution.bundle.asset_actions.push(EditorAssetAction {
            id: id(name),
            label: name.into(),
            extensions,
            command_id: id("validate-drops"),
        });
    }
    host.install(contribution).unwrap();
    let registry = host.catalog();
    let labels = |extension: &str| {
        registry
            .asset_actions_for(extension)
            .map(|a| a.label.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(labels("PNG"), ["all", "image"]);
    assert_eq!(labels(".png"), ["all", "image"]);
    assert_eq!(labels("apng"), ["all"]);
    assert_eq!(labels("levels/level.SCENE.Ron"), ["all", "scene"]);
    assert_eq!(labels("level.cutscene.ron"), ["all"]);
}

use nara_core::{DocumentId, EntityUuid};
use nara_reflect::{ComponentFieldPath, ComponentTypeId, ComponentValue};
use nara_scene::authoring::{SceneDocument, SceneEntity};
use std::sync::Arc;

fn entity(n: u32) -> EntityUuid {
    format!("4b155926-2e80-4a44-934a-{n:012x}").parse().unwrap()
}

fn open(ws: &mut DocumentWorkspace, n: u32) -> DocumentId {
    let mut scene = SceneDocument::new(DocumentId::try_from_uuid(entity(n).as_uuid()).unwrap());
    scene.entities = vec![
        SceneEntity::new(entity(1), "A"),
        SceneEntity::new(entity(2), "B"),
    ];
    let mut session = EditorSession::new(
        EditorDocument::new(scene).unwrap(),
        EditorRegistry::default(),
    );
    session.selection_mut().replace([entity(1), entity(2)]);
    ws.open_scene(session).unwrap()
}

fn tools() -> ExtensionContribution {
    ExtensionContribution {
        inspector_fields: vec![],
        owner: "mygame.tools".into(),
        bundle: EditorExtensionBundle {
            menu_items: vec![menu("run")],
            ..Default::default()
        },
        commands: vec![ExtensionCommandBinding {
            id: id("validate-drops"),
            available: None,
            handler: Arc::new(|session, _| {
                Ok(session
                    .selection()
                    .entities()
                    .iter()
                    .map(|&entity| EditorCommand::Rename {
                        entity,
                        name: "Edited".into(),
                    })
                    .collect())
            }),
            grant: ExtensionEditGrant::DocumentBatch,
        }],
    }
}

#[test]
fn install_and_remove_leave_three_documents_and_drag_untouched() {
    let mut ws = DocumentWorkspace::new();
    let ids = [10, 11, 12].map(|n| open(&mut ws, n));
    let drag = ws.begin_gesture(ids[1]).unwrap();
    let stamps = || ids.map(|id| ws.session(id).unwrap().stamp());
    let before = stamps();
    let mut host = ExtensionHost::default();
    let lease = host.install(tools()).unwrap();
    assert_eq!(stamps(), before);
    assert!(host.remove(&lease.clone()).unwrap());
    assert_eq!(stamps(), before);
    assert!(ws.session(ids[1]).unwrap().owns_gesture(&drag));
}

#[test]
fn invalid_replacement_preserves_proposal_and_undo_outlives_owner() {
    let mut ws = DocumentWorkspace::new();
    let doc = open(&mut ws, 10);
    let mut host = ExtensionHost::default();
    let lease = host.install(tools()).unwrap();
    let pending = host
        .plan(
            &id("run"),
            ws.session(doc).unwrap(),
            ExtensionInput::default(),
        )
        .unwrap();
    for invalid in [
        menu("run"),
        EditorMenuExtension {
            id: EditorExtensionId::new("foreign.menu").unwrap(),
            ..menu("x")
        },
        EditorMenuExtension {
            command_id: id("unbound"),
            ..menu("y")
        },
    ] {
        let mut replacement = tools();
        replacement.bundle.menu_items.push(invalid);
        assert!(host.install(replacement).is_err());
    }
    assert!(host.catalog().command(&id("run")).is_some());
    assert!(host.commit(&mut ws, doc, pending).unwrap());
    assert!(host.remove(&lease).unwrap());
    assert!(
        ws.session(doc)
            .unwrap()
            .document()
            .scene()
            .entities
            .iter()
            .all(|row| row.name == "Edited")
    );
    assert!(ws.undo(doc).unwrap());
    assert!(!ws.session(doc).unwrap().can_undo());
    assert_eq!(
        ws.session(doc).unwrap().document().scene().entities[0].name,
        "A"
    );
}

#[test]
fn stale_generation_selection_lock_and_undo_reject_proposals() {
    let mut ws = DocumentWorkspace::new();
    let doc = open(&mut ws, 10);
    let mut host = ExtensionHost::default();
    let old = host.install(tools()).unwrap();
    let pending = host
        .plan(
            &id("run"),
            ws.session(doc).unwrap(),
            ExtensionInput::default(),
        )
        .unwrap();
    host.install(tools()).unwrap();
    assert!(!host.remove(&old).unwrap());
    assert!(host.commit(&mut ws, doc, pending).is_err());
    let plan = |ws: &DocumentWorkspace| {
        host.plan(
            &id("validate-drops"),
            ws.session(doc).unwrap(),
            ExtensionInput::default(),
        )
        .unwrap()
    };
    let pending = plan(&ws);
    ws.selection_mut(doc).unwrap().replace([entity(1)]);
    assert!(host.commit(&mut ws, doc, pending).is_err());
    let pending = plan(&ws);
    ws.selection_mut(doc).unwrap().toggle_lock(entity(1));
    assert!(host.commit(&mut ws, doc, pending).is_err());
    assert!(!ws.session(doc).unwrap().can_undo());
    ws.selection_mut(doc).unwrap().replace([entity(2)]);
    let pending = plan(&ws);
    host.commit(&mut ws, doc, pending).unwrap();
    let pending = plan(&ws);
    ws.undo(doc).unwrap();
    assert!(host.commit(&mut ws, doc, pending).is_err());
    assert!(!ws.session(doc).unwrap().can_undo());
}

#[test]
fn nested_field_edits_require_both_selection_and_grant() {
    let mut ws = DocumentWorkspace::new();
    let doc = open(&mut ws, 10);
    ws.selection_mut(doc).unwrap().replace([entity(1)]);
    for (target, field) in [(2, "health"), (1, "shield")] {
        let mut contribution = tools();
        contribution.commands[0].grant = ExtensionEditGrant::FieldWriteSelected {
            component: ComponentTypeId::new("test.Vitals"),
            path: ComponentFieldPath::from_fields(["health"]),
        };
        contribution.commands[0].handler = Arc::new(move |_, _| {
            Ok(vec![EditorCommand::Batch(vec![EditorCommand::SetField {
                component: ComponentTypeId::new("test.Vitals"),
                path: ComponentFieldPath::from_fields([field]),
                entities: vec![entity(target)],
                value: ComponentValue::U64(9),
            }])])
        });
        let mut host = ExtensionHost::default();
        host.install(contribution).unwrap();
        assert!(matches!(
            host.plan(
                &id("run"),
                ws.session(doc).unwrap(),
                ExtensionInput::default()
            ),
            Err(ExtensionHostError::Denied)
        ));
        assert!(!ws.session(doc).unwrap().can_undo());
    }
}

#[test]
fn inspector_specificity_ties_and_reinstallation_are_deterministic() {
    use nara_editor_core::{
        AggregateState, InspectorControlSpec,
        InspectorExtensionMode::{Decorate, Replace},
        InspectorField, InspectorFieldExtension,
        InspectorFieldMatcher::{ExactField, FieldAttribute, ValueShape},
        InspectorFieldState, InspectorValue,
    };
    use nara_reflect::{ComponentFieldId, ComponentFieldSchema, ComponentValueKind};

    let component = ComponentTypeId::new("test.Entry");
    let path = ComponentFieldPath::from_fields(["weight"]);
    let field = InspectorField {
        schema: ComponentFieldSchema::required(
            ComponentFieldId::new("weight"),
            "weight",
            path.clone(),
            ComponentValueKind::U64,
        )
        .with_attribute("probability", ComponentValue::Bool(true)),
        value: InspectorValue::Missing,
        editable: false,
        state: InspectorFieldState {
            targets: vec![],
            aggregate: AggregateState::MissingOnSome,
        },
    };
    let scene = SceneDocument::new(DocumentId::try_from_uuid(entity(10).as_uuid()).unwrap());
    let context = field.context(&component, &scene);
    let exact = ExactField {
        component: component.clone(),
        path: path.clone(),
    };
    let attribute = FieldAttribute {
        key: "probability".into(),
    };
    let shape = ValueShape {
        shape: "u64".into(),
    };
    let extension = |name: &str, mode, matcher| InspectorFieldExtension {
        id: id(name),
        owner: "mygame.tools".into(),
        mode,
        matcher,
        priority_override: None,
        compute: Arc::new(|_| {
            Some(InspectorControlSpec::PercentageBar {
                label: "Chance".into(),
                ratio: 0.5,
            })
        }),
    };
    let mut fields = vec![
        extension("a", Decorate, shape.clone()),
        extension("b", Decorate, attribute.clone()),
        extension("d", Decorate, exact.clone()),
        extension("c", Decorate, exact.clone()),
        extension("shape", Replace, shape),
        extension("attribute", Replace, attribute),
    ];
    let mut host = ExtensionHost::default();
    let install = |host: &mut ExtensionHost, fields: &[InspectorFieldExtension]| {
        let mut contribution = tools();
        contribution.inspector_fields = fields.to_vec();
        host.install(contribution)
    };
    install(&mut host, &fields).unwrap();
    let resolve = |host: &ExtensionHost| host.catalog().resolve_inspector(&context);
    let resolution = resolve(&host);
    assert_eq!(resolution.replacement.unwrap().0, id("attribute"));
    assert_eq!(
        resolution
            .decorations
            .into_iter()
            .map(|pair| pair.0)
            .collect::<Vec<_>>(),
        ["c", "d", "b", "a"].map(id)
    );
    fields.push(extension("first", Replace, exact.clone()));
    let previous = install(&mut host, &fields).unwrap();
    assert_eq!(resolve(&host).replacement.unwrap().0, id("first"));
    fields.push(extension("second", Replace, exact));
    install(&mut host, &fields).unwrap();
    assert!(!host.remove(&previous).unwrap());
    let tied = resolve(&host);
    assert!(tied.replacement.is_none());
    assert_eq!(tied.decorations.len(), 4);
    assert_eq!(tied.conflicts[0].candidates, [id("first"), id("second")]);
    fields.last_mut().unwrap().priority_override = Some(1);
    let current = install(&mut host, &fields).unwrap();
    assert_eq!(resolve(&host).replacement.unwrap().0, id("second"));
    let revision = host.catalog().inspector_revision();
    fields[0].id = id("run");
    assert!(install(&mut host, &fields).is_err());
    fields[0].id = id("a");
    fields[0].owner = "other".into();
    assert!(install(&mut host, &fields).is_err());
    assert_eq!(revision, host.catalog().inspector_revision());
    assert_eq!(resolve(&host).replacement.unwrap().0, id("second"));
    assert!(host.remove(&current).unwrap());
    assert_eq!(resolve(&host), Default::default());
}
