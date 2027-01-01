use super::*;

pub(super) fn ordered_entity(ws: &mut Workspace, center: nara_core::Vec2) -> EntityUuid {
    use nara_scene::{authoring::SceneEntity, spatial::RenderOrder2d};
    let entity = ws.create(center, None, None).unwrap();
    let mut row = SceneEntity::new(entity, "Ordered");
    row.set(&RenderOrder2d::default()).unwrap();
    assert!(
        ws.apply(EditorCommand::SetComponent {
            entities: vec![entity],
            component: ComponentTypeId::new(RenderOrder2d::COMPONENT_ID),
            value: row
                .components
                .remove(&ComponentTypeId::new(RenderOrder2d::COMPONENT_ID))
                .unwrap(),
        })
    );
    entity
}

#[test]
fn property_filter_keeps_matching_sections_and_draft_bindings() {
    use nara_core::Vec2;

    let (_copy, mut ws) = crate::workspace::fixture();
    let entity = ordered_entity(&mut ws, Vec2::ZERO);
    ws.select([entity]);
    let mut store = DataStore::new();
    let mut panel = InspectorPanel::default();
    InspectorPanel::seed(&mut store);
    panel.sync(&mut store, &ws, false, false);

    let (row_id, bound, field_query) = panel
        .fields
        .iter()
        .find(|(_, field)| {
            field.target.key.component.as_str() == "nara.RenderOrder2d"
                && field.target.key.path.to_string() == "sub_order"
        })
        .map(|(row, field)| {
            (
                row.clone(),
                field.clone(),
                field.target.key.path.to_string(),
            )
        })
        .unwrap();
    panel.record_text(&mut store, Some(&bound), Some("12.5"));
    set_str(&mut store, "nara.inspector.property_search", &field_query);
    panel.sync(&mut store, &ws, false, false);

    let rows = store
        .get(store.find_path("nara.inspector.rows").unwrap())
        .unwrap()
        .as_list()
        .unwrap();
    assert!(rows.iter().any(|row| {
        row.as_object().is_some_and(|object| {
            object.get("role").and_then(UiValue::as_str) == Some("section")
                && object.get("id").and_then(UiValue::as_str) == Some("nara.RenderOrder2d")
        })
    }));
    let filtered_field = rows
        .iter()
        .filter_map(UiValue::as_object)
        .find(|object| object.get("id").and_then(UiValue::as_str) == Some(row_id.as_str()))
        .unwrap();
    assert_eq!(
        filtered_field.get("value_text").and_then(UiValue::as_str),
        Some("12.5")
    );
    assert!(panel.fields.contains_key(&row_id));
    let before = ws.session().preview_scene().clone();
    assert!(panel.submit_field(&mut store, &mut ws, &row_id));
    assert_ne!(ws.session().preview_scene(), &before);
    assert!(ws.undo());
    assert_eq!(ws.session().preview_scene(), &before);
    set_str(
        &mut store,
        "nara.inspector.property_search",
        "rEnDeRoRdEr2D",
    );
    panel.sync(&mut store, &ws, false, false);
    let rows = store
        .get(store.find_path("nara.inspector.rows").unwrap())
        .unwrap()
        .as_list()
        .unwrap();
    let component_fields = panel
        .fields
        .keys()
        .filter(|id| id.starts_with("nara.RenderOrder2d::"))
        .count();
    assert_eq!(rows.len(), component_fields + 1);
    set_str(
        &mut store,
        "nara.inspector.property_search",
        "no-such-property",
    );
    panel.sync(&mut store, &ws, false, false);
    assert!(
        store
            .get(store.find_path("nara.inspector.rows").unwrap())
            .unwrap()
            .as_list()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn drafts_are_scoped_and_stale_values_cannot_be_committed() {
    use nara_core::{Vec2, vfs::VfsPath};
    let (_copy, mut ws) = crate::workspace::fixture();
    let mut store = DataStore::new();
    let mut panel = InspectorPanel::default();
    InspectorPanel::seed(&mut store);
    let doc = ws.active_tab().id;
    let b = ordered_entity(&mut ws, Vec2::ONE);
    let a = ordered_entity(&mut ws, Vec2::ZERO);
    panel.sync(&mut store, &ws, false, false);
    let (row, bound) = panel
        .fields
        .iter()
        .find(|(_, field)| field.target.key.path.to_string() == "sub_order")
        .map(|(row, bound)| (row.clone(), bound.clone()))
        .unwrap();
    panel.record_text(&mut store, Some(&bound), Some("not-a-number"));
    assert!(!panel.submit_field(&mut store, &mut ws, &row));
    let shows_invalid = |store: &DataStore| {
        store
            .get(store.find_path("nara.inspector.rows").unwrap())
            .unwrap()
            .as_list()
            .unwrap()
            .iter()
            .any(|row| {
                row.as_object()
                    .unwrap()
                    .get("value_text")
                    .and_then(UiValue::as_str)
                    == Some("not-a-number")
            })
    };
    ws.select([b]);
    panel.sync(&mut store, &ws, false, false);
    assert!(!shows_invalid(&store));
    assert_eq!(
        crate::panels::get_str(&store, "nara.inspector.notice"),
        Some("")
    );
    assert!(!panel.cancel_drafts(&mut store, false));
    assert!(ws.open_asset(&VfsPath::new("sector-2.scene.ron").unwrap()));
    let entity = ws
        .documents
        .session(doc)
        .unwrap()
        .document()
        .scene()
        .entities
        .iter()
        .find(|row| row.id == a)
        .unwrap()
        .clone();
    assert!(ws.apply(EditorCommand::Create(entity)));
    ws.select([a]);
    panel.sync(&mut store, &ws, false, false);
    assert!(!shows_invalid(&store));
    panel.review_drafts(&mut ws);
    assert_eq!(ws.active_tab().id, doc);
    assert_eq!(ws.session().selection().entities(), &[a]);
    panel.sync(&mut store, &ws, false, false);
    assert!(shows_invalid(&store));
    assert!(ws.apply(EditorCommand::Rename {
        entity: a,
        name: "Changed".into()
    }));
    panel.record_text(&mut store, Some(&bound), Some("1.5"));
    assert!(!panel.submit_field(&mut store, &mut ws, &row));
    assert_eq!(panel.draft_count(), 1);
}

#[test]
fn inspector_preserves_uniform_tag_sets_in_different_orders() {
    use nara_reflect::ComponentSchemaVersion;
    use nara_scene::authoring::SceneEntity;
    let (_copy, mut ws) = crate::workspace::fixture();
    let ids = [["z", "a"], ["a", "z"]].map(|tags| {
        let id = EntityUuid::try_from_uuid(uuid::Uuid::new_v4()).unwrap();
        let mut row = SceneEntity::new(id, "Tagged");
        row.components.insert(
            ComponentTypeId::new("nara.Tags"),
            nara_scene::authoring::SceneComponent::known(
                ComponentSchemaVersion::ONE,
                ComponentValue::List(
                    tags.into_iter()
                        .map(|tag| ComponentValue::String(tag.into()))
                        .collect(),
                ),
            ),
        );
        assert!(ws.apply(EditorCommand::Create(row)));
        id
    });
    ws.select(ids);
    let mut store = DataStore::new();
    let mut panel = InspectorPanel::default();
    InspectorPanel::seed(&mut store);
    panel.sync(&mut store, &ws, false, true);
    let rows = store
        .get(store.find_path("nara.inspector.rows").unwrap())
        .unwrap()
        .as_list()
        .unwrap();
    let tags = rows
        .iter()
        .filter_map(UiValue::as_object)
        .find(|row| {
            row.get("id")
                .and_then(UiValue::as_str)
                .is_some_and(|id| id.starts_with("nara.Tags::"))
        })
        .unwrap();
    assert_eq!(tags.get("mixed"), Some(&UiValue::Bool(false)));
    assert_eq!(
        tags.get("value_text").and_then(UiValue::as_str),
        Some(r#"["a", "z"]"#)
    );
}

#[test]
fn leaf_actions_never_match_parent_overrides_or_live_deltas() {
    let copy = crate::workspace::copy_vault_project();
    let ws = Workspace::open(
        copy.path(),
        nara_project::workflow::ProjectTrust::Untrusted,
        None,
    )
    .unwrap();
    let entity = ws
        .session()
        .preview_scene()
        .entities
        .iter()
        .find(|e| e.name == "Relay work light")
        .unwrap()
        .id;
    let overrides = ws.session().prefab_overrides(entity);
    let parent = FieldKey {
        component: ComponentTypeId::new("nara.Transform"),
        path: ComponentFieldPath::from_fields(["translation"]),
        member: ComponentFieldPath::from_fields([] as [&str; 0]),
    };
    assert!(overrides.iter().any(|edit| parent.matches_override(edit)));
    let child = FieldKey {
        member: ComponentFieldPath::from_fields(["x"]),
        ..parent.clone()
    };
    assert!(!overrides.iter().any(|edit| child.matches_override(edit)));
    assert_ne!(parent.live_key(entity), child.live_key(entity));
    assert_eq!(child.live_key(entity).2.to_string(), "translation.x");
}

#[test]
fn nested_enum_editability_matches_live_commands_and_respects_access() {
    use nara_editor_core::{AccessState, EditorRegistry, InspectorAccessReason};
    use nara_reflect::{
        ComponentCapability, ComponentEnumVariant, ComponentFieldId, ComponentFieldSchema,
        ComponentSchema, ComponentSchemaCatalog, ComponentSchemaVersion,
    };
    use nara_scene::authoring::{SceneComponent, builtin_component_schemas};
    let (_copy, mut ws) = crate::workspace::fixture();
    let entity = ws.create(nara_core::Vec2::ZERO, None, None).unwrap();
    let component = ComponentTypeId::new("test.Controller");
    let leaf = ComponentValueShape::enum_variants(["Idle", "Active"].into_iter().enumerate().map(
        |(i, name)| ComponentEnumVariant {
            name: name.into(),
            discriminant: i as u16,
            payload: None,
        },
    ));
    let root = ComponentValueShape::record([("mode".into(), leaf.clone())]);
    assert!(target::editable(
        &root,
        &leaf,
        &AccessState::ReadOnly {
            reason: InspectorAccessReason::UnsupportedDraft
        }
    ));
    assert!(!target::editable(
        &root,
        &leaf,
        &AccessState::ReadOnly {
            reason: InspectorAccessReason::FieldNotEditable
        }
    ));
    let schema = ComponentSchema::new(component.clone(), "Controller", ComponentSchemaVersion::ONE)
        .with_capabilities(ComponentCapability::SCENE_AUTHORING)
        .with_fields([ComponentFieldSchema::required(
            ComponentFieldId::new("settings"),
            "Settings",
            ComponentFieldPath::from_fields(["settings"]),
            root,
        )
        .with_capabilities(ComponentCapability::SCENE_AUTHORING)]);
    let registry = EditorRegistry::new(
        builtin_component_schemas().unwrap(),
        ComponentSchemaCatalog::from_components([schema]).unwrap(),
    )
    .unwrap();
    ws.documents.set_registry_all(registry).unwrap();
    let settings = ComponentValue::map([("mode", parse_field_text(&leaf, "Idle").unwrap())]);
    assert!(ws.apply(EditorCommand::SetComponent {
        entities: vec![entity],
        component: component.clone(),
        value: SceneComponent::known(
            ComponentSchemaVersion::ONE,
            ComponentValue::map([("settings", settings)])
        )
    }));
    ws.select([entity]);
    let mut store = DataStore::new();
    let mut panel = InspectorPanel::default();
    InspectorPanel::seed(&mut store);
    panel.sync(&mut store, &ws, false, true);
    let rows = store
        .get(store.find_path("nara.inspector.rows").unwrap())
        .unwrap()
        .as_list()
        .unwrap();
    let index = rows
        .iter()
        .position(|r| {
            r.as_object().unwrap()["id"].as_str() == Some("test.Controller::settings.mode")
        })
        .unwrap();
    let row = rows[index].as_object().unwrap();
    assert_eq!(row["read_only"], UiValue::Bool(false));
    assert_eq!(row["choice"].as_str(), Some("Idle"));
    let edit = fret_core::EditMode::Absolute("Active".into());
    assert_eq!(
        panel.commit_control(&mut store, &mut ws, index, &[("choice", &edit)]),
        ControlResult::Accepted {
            canonical: vec!["Active".into()]
        }
    );
    assert!(ws.undo());
}

#[test]
fn upscaler_payloads_switch_edit_save_reload_and_undo() {
    use nara_reflect::Schema;
    use nara_render_3d::TemporalUpscaler;
    let root = crate::workspace::copy_vault_project();
    let mut ws = Workspace::open(
        root.path(),
        nara_project::workflow::ProjectTrust::Untrusted,
        None,
    )
    .unwrap();
    let id = ws.create(nara_core::Vec2::ZERO, None, None).unwrap();
    let key = ComponentTypeId::new(TemporalUpscaler::COMPONENT_ID);
    let mut row = nara_scene::authoring::SceneEntity::new(id, "Camera");
    row.set(&TemporalUpscaler::default()).unwrap();
    assert!(ws.apply(EditorCommand::SetComponent {
        entities: vec![id],
        component: key.clone(),
        value: row.components.remove(&key).unwrap()
    }));
    ws.select([id]);
    let file = ws.session().document().path().unwrap().to_owned();
    let mut panel = InspectorPanel::default();
    let mut store = DataStore::new();
    InspectorPanel::seed(&mut store);
    for (field, switch, default, edit) in [
        ("scale", "Fixed", "Fixed(0.75)", "Fixed(0.625)"),
        (
            "scale",
            "Dynamic",
            "Dynamic(0.5, 1)",
            "Dynamic(0.375, 0.875)",
        ),
        (
            "backend",
            "External",
            "External(0)",
            "External(18446744073709551615)",
        ),
    ] {
        let row = format!("nara.TemporalUpscaler::{field}");
        let initial = ws.session().preview_scene().clone();
        let mut before = initial.clone();
        for text in [switch, edit] {
            panel.sync(&mut store, &ws, false, true);
            let bound = panel.fields[&row].clone();
            if text == edit {
                assert_eq!(bound.initial_text, default);
                before = ws.session().preview_scene().clone();
            }
            panel.record_text(&mut store, Some(&bound), Some(text));
            assert!(panel.submit_field(&mut store, &mut ws, &row));
        }
        let saved = ws.save(0);
        assert!(saved.failures.is_empty(), "{saved:?}");
        let opened = nara_editor_core::EditorDocument::open_with(
            &file,
            ws.session().registry().catalog().components(),
        )
        .unwrap();
        let value = opened
            .scene()
            .entities
            .iter()
            .find(|e| e.id == id)
            .unwrap()
            .components[&key]
            .value()
            .unwrap();
        let actual = TemporalUpscaler::decode_component(value.into()).unwrap();
        assert_eq!(
            actual.encode_component().unwrap().get(field),
            Some(&parse_field_text(&panel.fields[&row].target.shape, edit).unwrap())
        );
        assert!(ws.undo());
        assert_eq!(ws.session().preview_scene(), &before);
        assert!(ws.undo());
        assert_eq!(ws.session().preview_scene(), &initial);
    }
}
