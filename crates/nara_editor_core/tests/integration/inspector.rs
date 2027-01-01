use nara_core::{AssetId, DocumentId, EntityUuid, vfs::VfsPath};
use nara_editor_core::{
    AccessState, AggregateState, BaselineDiff, EditorDocument, EditorRegistry, EditorSession,
    EffectiveValue, InspectorAccessReason, InspectorField, InspectorFieldAddress,
    InspectorFieldSample, InspectorModel, InspectorPatch, InspectorValue, PersistentSource,
};
use nara_reflect::{
    ComponentCapability, ComponentFieldId, ComponentFieldPath, ComponentFieldSchema,
    ComponentSchema, ComponentSchemaCatalog, ComponentSchemaVersion, ComponentTypeId,
    ComponentValue, ComponentValueKind, SetPatch,
};
use nara_scene::authoring::{
    PrefabInstance, RawRon, SceneAssetRecord, SceneComponent, SceneDocument, SceneEntity,
    UnknownComponent,
};

fn entity(number: u64) -> EntityUuid {
    format!("4b155926-2e80-4a44-934a-{number:012x}")
        .parse()
        .unwrap()
}

fn component_id() -> ComponentTypeId {
    ComponentTypeId::new("test.Vitals")
}

fn health_path() -> ComponentFieldPath {
    ComponentFieldPath::from_fields(["health"])
}

fn address(number: u64) -> InspectorFieldAddress {
    InspectorFieldAddress {
        entity: entity(number),
        component: component_id(),
        path: health_path(),
    }
}

fn document(number: u64) -> SceneDocument {
    SceneDocument::new(DocumentId::try_from_uuid(entity(number).as_uuid()).unwrap())
}

fn registry() -> EditorRegistry {
    let schema = ComponentSchema::new(component_id(), "Vitals", ComponentSchemaVersion::ONE)
        .with_capabilities(ComponentCapability::SCENE_AUTHORING)
        .with_fields([
            ComponentFieldSchema::optional_with_default(
                ComponentFieldId::new("health"),
                "Health",
                health_path(),
                ComponentValueKind::U64,
                ComponentValue::U64(7),
            )
            .with_capabilities(ComponentCapability::SCENE_AUTHORING),
            ComponentFieldSchema::optional(
                ComponentFieldId::new("shield"),
                "Shield",
                ComponentFieldPath::from_fields(["shield"]),
                ComponentValueKind::U64,
            )
            .with_capabilities([ComponentCapability::Scene, ComponentCapability::Inspect]),
        ]);
    EditorRegistry::new([schema], ComponentSchemaCatalog::default()).unwrap()
}

fn actor(number: u64, health: Option<u64>) -> SceneEntity {
    let mut row = SceneEntity::new(entity(number), format!("Actor {number}"));
    row.components.insert(
        component_id(),
        SceneComponent::known(
            ComponentSchemaVersion::ONE,
            ComponentValue::map(health.map(|value| ("health", ComponentValue::U64(value)))),
        ),
    );
    row
}

fn health(model: &InspectorModel) -> &InspectorField {
    model
        .all_components()
        .find(|component| component.id == component_id())
        .unwrap()
        .property_fields()
        .find(|field| field.schema.path() == &health_path())
        .unwrap()
}

#[test]
fn inherited_tags_are_patchable_without_opening_a_draft_or_writing_noop_overrides() {
    use nara_reflect::Schema;
    use nara_scene::Tags;

    let id = ComponentTypeId::new(Tags::COMPONENT_ID);
    let path = ComponentFieldPath::empty();
    let registry = EditorRegistry::new([Tags::type_schema().unwrap()], Default::default()).unwrap();
    let prefab_id = AssetId::try_from_uuid(entity(64).as_uuid()).unwrap();
    let prefab = SceneDocument::parse_with(
        &format!(
            r#"Prefab(version: 1, id: "{}", entities: [
                (id: "{}", name: "Template", components: {{"nara.Tags": ["z", "a"]}}),
            ])"#,
            document(32).id,
            entity(11),
        ),
        registry.catalog().components(),
    )
    .unwrap();
    let mut scene = document(31);
    scene.assets.insert(
        "tagged".into(),
        SceneAssetRecord {
            id: prefab_id,
            hint: VfsPath::new("tagged.prefab.ron").unwrap(),
        },
    );
    let mut inherited = SceneEntity::new(entity(1), "Inherited");
    inherited.prefab = Some(PrefabInstance::new(prefab_id));
    let mut same = SceneEntity::new(entity(2), "Same tags in another order");
    same.set(&Tags::single("a").with_tag("z")).unwrap();
    let mut different = SceneEntity::new(entity(3), "Additional tag");
    different
        .set(&Tags::single("a").with_tag("another"))
        .unwrap();
    scene.entities = vec![inherited, same, different];
    let temp = tempfile::tempdir().unwrap();
    let path_on_disk = temp.path().join("tags.scene.ron");
    let schemas = registry.catalog().components();
    scene.write_with(&path_on_disk, schemas).unwrap();
    let authored = EditorDocument::open_with(&path_on_disk, schemas).unwrap();
    let mut session = EditorSession::new(authored, registry);
    session.set_prefabs([(prefab_id, prefab)].into()).unwrap();
    assert!(!session.is_dirty());
    session.selection_mut().replace([entity(1), entity(2)]);
    let model = InspectorModel::for_session(&session);
    let field = &model
        .components
        .iter()
        .find(|component| component.id == id)
        .unwrap()
        .fields[0];
    assert!(!field.editable);
    assert!(field.patchable());
    assert_eq!(field.state.aggregate, AggregateState::Uniform);
    assert!(matches!(field.value, InspectorValue::Shared(_)));
    assert_eq!(
        field.state.targets[0].persistent_source,
        Some(PersistentSource::InheritedFromPrefab { prefab_id })
    );

    session
        .selection_mut()
        .replace([entity(1), entity(2), entity(3)]);
    let model = InspectorModel::for_session(&session);
    let field = &model
        .components
        .iter()
        .find(|component| component.id == id)
        .unwrap()
        .fields[0];
    assert_eq!(field.state.aggregate, AggregateState::Mixed);
    assert_eq!(field.value, InspectorValue::Mixed);
    for patch in [
        SetPatch::default(),
        SetPatch {
            add: vec![ComponentValue::String("a".into())],
            remove: Vec::new(),
        },
    ] {
        let command = model
            .patch_field(&id, &path, InspectorPatch::Set(patch))
            .unwrap();
        assert!(!session.apply(command).unwrap());
        assert_eq!(session.document().scene(), &scene);
        assert!(!session.is_dirty());
        assert!(!session.can_undo());
    }
}

#[test]
fn mixed_inspection_keeps_source_sample_access_and_value_agreement_independent() {
    let prefab_id = AssetId::try_from_uuid(entity(64).as_uuid()).unwrap();
    let mut prefab = document(32);
    prefab.entities.push(actor(11, Some(7)));
    let mut scene = document(31);
    scene.assets.insert(
        "vitals".into(),
        SceneAssetRecord {
            id: prefab_id,
            hint: VfsPath::new("vitals.prefab.ron").unwrap(),
        },
    );
    let mut overridden = SceneEntity::new(entity(1), "Overridden");
    let mut mount = PrefabInstance::new(prefab_id);
    mount
        .overrides
        .insert("test.Vitals.health".into(), RawRon::from_ron("7").unwrap());
    overridden.prefab = Some(mount);
    let mut inherited = SceneEntity::new(entity(2), "Inherited");
    inherited.prefab = Some(PrefabInstance::new(prefab_id));
    scene.entities = vec![overridden, inherited, actor(3, Some(8)), actor(4, None)];
    let mut session = EditorSession::new(EditorDocument::new(scene).unwrap(), registry());
    session.set_prefabs([(prefab_id, prefab)].into()).unwrap();
    session.selection_mut().replace((1..=4).map(entity));

    let live = EffectiveValue::LiveRuntime {
        session_epoch: 1,
        control_gen: 2,
        fixed_tick: 3,
        sample_phase_tag: 4,
    };
    let animated = EffectiveValue::Animated {
        clip: prefab_id,
        time_secs: 0.5,
    };
    let samples = [
        (
            address(1),
            InspectorFieldSample {
                source: live,
                value: Some(ComponentValue::U64(9)),
                baseline: Some(ComponentValue::U64(9)),
            },
        ),
        (
            address(2),
            InspectorFieldSample {
                source: animated,
                value: Some(ComponentValue::U64(8)),
                baseline: None,
            },
        ),
    ]
    .into();
    let model = InspectorModel::for_session_with_samples(&session, &samples);
    let field = health(&model);
    assert_eq!(field.state.aggregate, AggregateState::Mixed);
    assert_eq!(field.value, InspectorValue::Mixed);
    assert!(!field.editable);
    let targets = &field.state.targets;
    assert_eq!(
        targets
            .iter()
            .map(|target| target.persistent_source)
            .collect::<Vec<_>>(),
        [
            Some(PersistentSource::PrefabOverride { prefab_id }),
            Some(PersistentSource::InheritedFromPrefab { prefab_id }),
            Some(PersistentSource::Authored),
            Some(PersistentSource::Default),
        ]
    );
    assert_eq!(targets[0].effective, live);
    assert_eq!(targets[0].displayed_value(), Some(&ComponentValue::U64(9)));
    assert_eq!(targets[0].baseline_diff, BaselineDiff::Unchanged);
    assert_eq!(
        targets[0].access,
        AccessState::LiveReadOnly {
            reason: InspectorAccessReason::LiveSample,
        }
    );
    assert_eq!(targets[1].effective, animated);
    assert_eq!(targets[1].baseline_diff, BaselineDiff::Changed);
    assert_eq!(targets[1].access, AccessState::Editable);
    assert_eq!(targets[2].effective, EffectiveValue::AuthoredOnly);
    assert_eq!(targets[3].persistent_value, Some(ComponentValue::U64(7)));

    let authored = InspectorModel::for_session(&session);
    assert_eq!(health(&authored).state.aggregate, AggregateState::Mixed);
    assert!(health(&authored).editable);
}

#[test]
fn partial_components_do_not_supply_defaults_to_targets_missing_the_component() {
    let mut scene = document(31);
    scene.entities = vec![actor(2, None), SceneEntity::new(entity(1), "No vitals")];
    let model = InspectorModel::new(&scene, &[entity(1), entity(2)], &registry());
    assert!(model.components.is_empty());
    assert_eq!(model.partial_components.len(), 1);
    let field = health(&model);
    assert_eq!(field.state.aggregate, AggregateState::MissingOnSome);
    assert!(!field.editable);
    assert_eq!(field.state.targets[0].persistent_source, None);
    assert_eq!(field.state.targets[0].displayed_value(), None);
    assert_eq!(
        field.state.targets[0].access,
        AccessState::ReadOnly {
            reason: InspectorAccessReason::MissingComponent,
        }
    );
    assert_eq!(
        field.state.targets[1].persistent_source,
        Some(PersistentSource::Default)
    );
    assert_eq!(
        field.state.targets[1].displayed_value(),
        Some(&ComponentValue::U64(7))
    );
}

#[test]
fn incompatible_record_is_opaque_in_the_legacy_view_and_keeps_target_diagnostics() {
    let mut future = SceneEntity::new(entity(2), "Future version");
    future.components.insert(
        component_id(),
        SceneComponent::Unknown(UnknownComponent {
            type_id: component_id(),
            version: ComponentSchemaVersion(2),
            raw: RawRon::from_ron("(health: true)").unwrap(),
        }),
    );
    let mut scene = document(31);
    scene.entities = vec![actor(1, Some(7)), future];
    let model = InspectorModel::new(&scene, &[entity(1), entity(2)], &registry());
    assert!(model.components[0].fields.is_empty());
    assert!(model.components[0].opaque.is_some());
    let field = health(&model);
    assert_eq!(field.state.aggregate, AggregateState::IncompatibleType);
    assert!(!field.editable);
    assert_eq!(field.state.targets[0].access, AccessState::Editable);
    assert_eq!(
        field.state.targets[1].access,
        AccessState::ReadOnly {
            reason: InspectorAccessReason::IncompatibleType,
        }
    );
}

#[test]
fn missing_and_wrong_shaped_live_samples_never_fall_back_to_authored_values() {
    let mut scene = document(31);
    scene.entities = vec![actor(1, Some(9))];
    let source = EffectiveValue::LiveRuntime {
        session_epoch: 1,
        control_gen: 2,
        fixed_tick: 3,
        sample_phase_tag: 4,
    };
    for (value, aggregate) in [
        (None, AggregateState::MissingOnSome),
        (
            Some(ComponentValue::Bool(true)),
            AggregateState::IncompatibleType,
        ),
    ] {
        let samples = [(
            address(1),
            InspectorFieldSample {
                source,
                value: value.clone(),
                baseline: None,
            },
        )]
        .into();
        let model = InspectorModel::with_samples(&scene, &[entity(1)], &registry(), &samples);
        let field = health(&model);
        let target = &field.state.targets[0];
        assert_eq!(field.state.aggregate, aggregate);
        assert_eq!(target.displayed_value(), value.as_ref());
        assert_eq!(target.persistent_value, Some(ComponentValue::U64(9)));
        assert_eq!(target.baseline_diff, BaselineDiff::Unavailable);
        assert_eq!(target.persistent_restriction, None);
        assert_eq!(
            target.access,
            AccessState::LiveReadOnly {
                reason: InspectorAccessReason::LiveSample,
            }
        );
        let shield = model.components[0]
            .property_fields()
            .find(|field| field.schema.path().top_level_field() == Some("shield"))
            .unwrap();
        assert_eq!(
            shield.state.targets[0].access,
            AccessState::ReadOnly {
                reason: InspectorAccessReason::FieldNotEditable,
            }
        );
    }
}

#[test]
fn live_only_components_and_read_only_persistent_fields_keep_distinct_access() {
    let mut scene = document(31);
    scene.entities = vec![SceneEntity::new(entity(1), "Live only"), actor(2, None)];
    let source = EffectiveValue::LiveRuntime {
        session_epoch: 1,
        control_gen: 2,
        fixed_tick: 3,
        sample_phase_tag: 4,
    };
    let samples = [
        address(1),
        InspectorFieldAddress {
            path: "shield".parse().unwrap(),
            ..address(2)
        },
    ]
    .map(|address| {
        (
            address,
            InspectorFieldSample {
                source,
                value: Some(ComponentValue::U64(42)),
                baseline: None,
            },
        )
    })
    .into();
    let model = InspectorModel::with_samples(&scene, &[entity(1)], &registry(), &samples);
    let field = health(&model);
    assert_eq!(field.state.aggregate, AggregateState::Uniform);
    let target = &field.state.targets[0];
    assert_eq!(target.persistent_source, None);
    assert_eq!(target.persistent_value, None);
    assert_eq!(target.displayed_value(), Some(&ComponentValue::U64(42)));
    assert_eq!(
        target.access,
        AccessState::LiveReadOnly {
            reason: InspectorAccessReason::LiveSample
        }
    );
    assert_eq!(
        target.persistent_restriction,
        Some(InspectorAccessReason::MissingComponent)
    );
    let model = InspectorModel::with_samples(&scene, &[entity(2)], &registry(), &samples);
    let target = &model.components[0]
        .property_fields()
        .find(|field| field.schema.path().top_level_field() == Some("shield"))
        .unwrap()
        .state
        .targets[0];
    assert_eq!(target.persistent_source, None);
    assert_eq!(target.persistent_value, None);
    assert_eq!(
        target.access,
        AccessState::LiveReadOnly {
            reason: InspectorAccessReason::LiveSample
        }
    );
    assert_eq!(
        target.persistent_restriction,
        Some(InspectorAccessReason::FieldNotEditable)
    );
}

#[cfg(any(unix, windows))]
#[test]
fn compact_round_trip_keeps_default_authored_and_absent_optional_distinct() {
    let mut scene = document(31);
    scene.entities = vec![actor(1, None), actor(2, Some(7)), actor(3, Some(8))];
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("defaults.scene.ron");
    let registry = registry();
    let mut session = EditorSession::new(EditorDocument::new(scene).unwrap(), registry.clone());
    session.save_as(&file).unwrap();
    let reopened = EditorDocument::open_with(&file, registry.catalog().components()).unwrap();
    for scene in [session.document().scene(), reopened.scene()] {
        let model = InspectorModel::new(scene, &[entity(1), entity(2), entity(3)], &registry);
        let sources: Vec<_> = health(&model)
            .state
            .targets
            .iter()
            .map(|target| target.persistent_source)
            .collect();
        assert_eq!(
            sources,
            [
                Some(PersistentSource::Default),
                Some(PersistentSource::Default),
                Some(PersistentSource::Authored)
            ]
        );
        let shield = model.components[0]
            .property_fields()
            .find(|field| field.schema.path().top_level_field() == Some("shield"))
            .unwrap();
        assert!(
            shield
                .state
                .targets
                .iter()
                .all(|target| target.persistent_source.is_none()
                    && target.persistent_value.is_none())
        );
    }
}

#[test]
fn collider_geometry_is_the_intersection_of_applicable_fields() {
    use nara_reflect::Schema;
    use nara_scene::components::Collider3dSource;
    let registry = EditorRegistry::new(
        [Collider3dSource::type_schema().unwrap()],
        Default::default(),
    )
    .unwrap();
    let mut scene = document(33);
    let cases: &[(&str, &[&str])] = &[
        ("cuboid", &["half_extents"]),
        ("sphere", &["radius"]),
        ("capsule_y", &["radius", "half_height"]),
        ("cylinder_y", &["radius", "half_height"]),
        (
            "heightfield",
            &[
                "heightfield_scale",
                "heightfield_rows",
                "heightfield_columns",
                "heights",
            ],
        ),
        ("trimesh", &["vertices", "indices"]),
        ("convex_hull", &["vertices"]),
        ("mesh_bounds", &["mesh"]),
        ("mesh_trimesh", &["mesh"]),
        ("convex_hull_set", &["mesh"]),
    ];
    for (index, &(shape, fields)) in cases.iter().enumerate() {
        let id = entity(index as u64 + 1);
        let mut row = SceneEntity::new(id, shape);
        // Incomplete geometry can be present in an authored record before cook.
        let schema = Collider3dSource::type_schema().unwrap();
        let mut value = Collider3dSource::default().encode_component().unwrap();
        value
            .set_path(
                &"shape".parse().unwrap(),
                ComponentValue::String(shape.into()),
            )
            .unwrap();
        row.components.insert(
            schema.id().clone(),
            SceneComponent::known(schema.version(), value),
        );
        scene.entities.push(row);
        let model = InspectorModel::new(&scene, &[id], &registry);
        let visible: Vec<_> = model.components[0]
            .fields
            .iter()
            .map(|field| field.schema.path().to_string())
            .collect();
        assert_eq!(visible.len(), fields.len() + 1, "{shape} {visible:?}");
        for field in fields.iter().copied().chain(["shape"]) {
            assert!(visible.iter().any(|f| f == field), "{shape} {visible:?}");
        }
        assert_eq!(model.cook_diagnostics.is_empty(), index < 4, "{shape}");
    }
    let model = InspectorModel::new(&scene, &[entity(1), entity(8)], &registry);
    assert_eq!(model.components[0].fields.len(), 1);
    assert_eq!(model.cook_diagnostics[0].entity, entity(8));
    for (other, visible) in [(9, true), (10, false)] {
        let model = InspectorModel::new(&scene, &[entity(8), entity(other)], &registry);
        assert_eq!(
            model.components[0]
                .fields
                .iter()
                .any(|f| f.schema.path().top_level_field() == Some("mesh")),
            visible
        );
    }
    let mut session = EditorSession::new(EditorDocument::new(scene).unwrap(), registry);
    let before = session.document().scene().clone();
    let id = AssetId::try_from_uuid(entity(50).as_uuid()).unwrap();
    assert!(
        session
            .apply(nara_editor_core::EditorCommand::SetField {
                entities: vec![entity(8), entity(1)],
                component: ComponentTypeId::new(Collider3dSource::COMPONENT_ID),
                path: ComponentFieldPath::from_fields(["mesh"]),
                value: ComponentValue::AssetReference(id),
            })
            .is_err()
    );
    assert!(
        session
            .apply(nara_editor_core::EditorCommand::SetField {
                entities: vec![entity(8), entity(10)],
                component: ComponentTypeId::new(Collider3dSource::COMPONENT_ID),
                path: ComponentFieldPath::from_fields(["mesh"]),
                value: ComponentValue::AssetReference(id)
            })
            .is_err()
    );
    assert_eq!(*session.document().scene(), before);
    assert!(!session.can_undo());
}

#[test]
fn pending_mesh_is_a_field_draft_only_and_can_be_cancelled() {
    use nara_editor_core::EditorCommand;
    use nara_reflect::Schema;
    use nara_scene::components::Collider3dSource;

    let schema = Collider3dSource::type_schema().unwrap();
    let component = schema.id().clone();
    let registry = EditorRegistry::new([schema], Default::default()).unwrap();
    let mut scene = document(34);
    let mut row = SceneEntity::new(entity(1), "Collider");
    row.set(&Collider3dSource::default()).unwrap();
    scene.entities.push(row);
    let mut session = EditorSession::new(EditorDocument::new(scene.clone()).unwrap(), registry);
    let shape = |name: &str| EditorCommand::SetField {
        component: component.clone(),
        entities: vec![entity(1)],
        path: ComponentFieldPath::from_fields(["shape"]),
        value: ComponentValue::String(name.into()),
    };
    assert!(session.apply(shape("mesh_bounds")).unwrap());
    let draft = session.preview_scene().entities[0].components[&component].clone();
    assert!(
        session
            .apply(EditorCommand::SetComponent {
                component: component.clone(),
                entities: vec![entity(1)],
                value: draft,
            })
            .is_err()
    );
    assert!(session.apply(shape("cuboid")).unwrap());
    assert_eq!(*session.document().scene(), scene);
}

#[test]
fn schema_refresh_preserves_live_undo_and_redo_collider_drafts() {
    use nara_editor_core::EditorCommand;
    use nara_reflect::Schema;
    use nara_scene::components::Collider3dSource;
    let component = ComponentTypeId::new(Collider3dSource::COMPONENT_ID);
    let mut scene = document(37);
    let mut row = SceneEntity::new(entity(1), "Body");
    row.set(&Collider3dSource::default()).unwrap();
    scene.entities.push(row);
    let shape = |shape: &str| EditorCommand::SetField {
        entities: vec![entity(1)],
        component: component.clone(),
        path: "shape".parse().unwrap(),
        value: ComponentValue::from(shape),
    };
    let refreshed =
        |project| EditorRegistry::new([Collider3dSource::type_schema().unwrap()], project).unwrap();
    let mut tab = EditorSession::new(
        EditorDocument::new(scene.clone()).unwrap(),
        refreshed(Default::default()),
    );
    assert!(tab.apply(shape("mesh_bounds")).unwrap());
    let draft = tab.document().scene().clone();
    let project = ComponentSchemaCatalog::from_components([registry()
        .schema(&component_id())
        .unwrap()
        .clone()])
    .unwrap();
    assert!(
        tab.set_registry(refreshed(project.clone()))
            .unwrap()
            .is_empty()
    );
    assert_eq!(tab.document().scene(), &draft);
    assert!(tab.apply(shape("sphere")).unwrap());
    assert!(
        tab.set_registry(refreshed(Default::default()))
            .unwrap()
            .is_empty()
    );
    assert!(tab.undo().unwrap());
    assert_eq!(tab.document().scene(), &draft);
    assert!(tab.undo().unwrap());
    assert_eq!(tab.document().scene(), &scene);
    assert!(tab.set_registry(refreshed(project)).unwrap().is_empty());
    assert!(tab.redo().unwrap());
    assert_eq!(tab.document().scene(), &draft);
    assert!(tab.redo().unwrap());
    assert_eq!(
        tab.document().scene().entities[0]
            .typed::<Collider3dSource>()
            .unwrap()
            .unwrap()
            .shape,
        "sphere"
    );
}

#[test]
fn inherited_collider_drafts_save_with_cook_diagnostics_and_round_trip() {
    use nara_editor_core::{DocumentWorkspace, EditorCommand, InspectorModel};
    use nara_reflect::Schema;
    use nara_scene::{authoring::prefab::PrefabVariant, components::Collider3dSource};
    let registry = EditorRegistry::new(
        [Collider3dSource::type_schema().unwrap()],
        Default::default(),
    )
    .unwrap();
    let base = AssetId::try_from_uuid(entity(42).as_uuid()).unwrap();
    let wrapper = AssetId::try_from_uuid(entity(43).as_uuid()).unwrap();
    let component = ComponentTypeId::new(Collider3dSource::COMPONENT_ID);
    for kind in ["ordinary", "nested", "variant"] {
        let temp = tempfile::tempdir().unwrap();
        let variant = kind == "variant";
        let path = temp.path().join(if variant {
            "test.prefab.ron"
        } else {
            "test.scene.ron"
        });
        let mut template = document(32);
        let mut root = SceneEntity::new(entity(11), "Collider");
        root.set(&Collider3dSource::default()).unwrap();
        template.entities.push(root);
        let mut library = std::collections::BTreeMap::from([(base, template)]);
        let mut scene = document(31);
        if variant {
            scene.variant = Some(PrefabVariant::new(base));
        } else {
            let mut mount = SceneEntity::new(entity(1), "Mount");
            let asset = if kind == "nested" {
                let mut nested = document(33);
                nested.entities.push(SceneEntity::new(entity(12), "Parent"));
                let mut child = SceneEntity::new(entity(13), "Nested");
                child.parent = Some(entity(12));
                child.prefab = Some(PrefabInstance::new(base));
                nested.entities.push(child);
                library.insert(wrapper, nested);
                wrapper
            } else {
                base
            };
            mount.prefab = Some(PrefabInstance::new(asset));
            scene.entities.push(mount);
        }
        let mut tab = EditorSession::new(EditorDocument::new(scene).unwrap(), registry.clone());
        tab.set_prefabs(library).unwrap();
        tab.save_as(&path).unwrap();
        let target = tab
            .preview_scene()
            .entities
            .iter()
            .find(|row| row.components.contains_key(&component))
            .unwrap()
            .id;
        let edit = EditorCommand::SetField {
            entities: vec![target],
            component: component.clone(),
            path: "shape".parse().unwrap(),
            value: ComponentValue::from("mesh_bounds"),
        };
        assert!(tab.apply(edit).unwrap());
        let diagnostics = InspectorModel::for_session_targets(&tab, &[target]).cook_diagnostics;
        assert_eq!(diagnostics.len(), 1, "{kind}: {diagnostics:?}");
        assert!(diagnostics[0].message.contains("mesh_bounds"), "{kind}");
        tab.save().unwrap();
        let draft = tab.document().scene().clone();
        let draft_bytes = std::fs::read(&path).unwrap();
        let mut ws = DocumentWorkspace::new();
        let id = if variant {
            ws.open_prefab(wrapper, tab)
        } else {
            ws.open_scene(tab)
        }
        .unwrap();
        let provenance = ws
            .query_prefab_provenance(&nara_dev_protocol::editor_ipc::QueryPrefabProvenanceWire {
                document_id: id,
                entity: Some(target),
                component: Some(component.to_string()),
                include_field_provenance: true,
                cursor: 0,
                limit: Some(16),
                max_bytes: None,
            })
            .unwrap();
        assert!(
            provenance.entities[0].field_provenance[component.as_str()].fields["shape"]
                .iter()
                .any(|layer| layer.overridden),
            "{kind}"
        );
        ws.save(id).unwrap();
        assert!(ws.undo(id).unwrap());
        ws.save(id).unwrap();
        std::fs::write(&path, &draft_bytes).unwrap();
        ws.accept_disk_version(id).unwrap();
        assert_eq!(ws.session(id).unwrap().document().scene(), &draft, "{kind}");
    }
}

#[test]
fn inherited_invalid_non_draft_overrides_cannot_be_adopted_as_disk_baselines() {
    use nara_editor_core::{DocumentWorkspace, EditorCommand};
    use nara_reflect::Schema;
    use nara_scene::{
        authoring::{RawRon, prefab::PrefabVariant},
        components::SpotLight,
    };
    let registry = EditorRegistry::new(
        nara_scene::authoring::builtin_component_schemas().unwrap(),
        Default::default(),
    )
    .unwrap();
    let base = AssetId::try_from_uuid(entity(44).as_uuid()).unwrap();
    let wrapper = AssetId::try_from_uuid(entity(45).as_uuid()).unwrap();
    let component = ComponentTypeId::new(SpotLight::COMPONENT_ID);
    for kind in ["ordinary", "nested", "variant"] {
        let temp = tempfile::tempdir().unwrap();
        let variant = kind == "variant";
        let path = temp.path().join(if variant {
            "spot.prefab.ron"
        } else {
            "spot.scene.ron"
        });
        let mut template = document(34);
        let mut root = SceneEntity::new(entity(14), "Spot");
        root.set(&SpotLight {
            inner_angle: 0.2,
            outer_angle: 0.5,
            ..SpotLight::default()
        })
        .unwrap();
        template.entities.push(root);
        let mut library = std::collections::BTreeMap::from([(base, template)]);
        let mut scene = document(35);
        if variant {
            scene.variant = Some(PrefabVariant::new(base));
        } else {
            let mut mount = SceneEntity::new(entity(2), "Mount");
            let asset = if kind == "nested" {
                let mut nested = document(36);
                nested.entities.push(SceneEntity::new(entity(15), "Parent"));
                let mut child = SceneEntity::new(entity(16), "Nested");
                child.parent = Some(entity(15));
                child.prefab = Some(PrefabInstance::new(base));
                nested.entities.push(child);
                library.insert(wrapper, nested);
                wrapper
            } else {
                base
            };
            mount.prefab = Some(PrefabInstance::new(asset));
            scene.entities.push(mount);
        }
        let mut tab = EditorSession::new(EditorDocument::new(scene).unwrap(), registry.clone());
        tab.set_prefabs(library).unwrap();
        tab.save_as(&path).unwrap();
        let target = tab
            .preview_scene()
            .entities
            .iter()
            .find(|row| row.components.contains_key(&component))
            .unwrap()
            .id;
        assert!(
            tab.apply(EditorCommand::SetField {
                entities: vec![target],
                component: component.clone(),
                path: "inner_angle".parse().unwrap(),
                value: ComponentValue::f64(0.3).unwrap(),
            })
            .unwrap()
        );
        let mut corrupt = tab.document().scene().clone();
        let overrides = if let Some(var) = corrupt.variant.as_mut() {
            &mut var.overrides
        } else {
            &mut corrupt.entities[0].prefab.as_mut().unwrap().overrides
        };
        assert_eq!(overrides.len(), 1, "{kind}");
        *overrides.values_mut().next().unwrap() = RawRon::from_ron("0.9").unwrap();
        assert!(tab.undo().unwrap());
        let mut ws = DocumentWorkspace::new();
        let id = if variant {
            ws.open_prefab(wrapper, tab)
        } else {
            ws.open_scene(tab)
        }
        .unwrap();
        corrupt.write(&path).unwrap();
        assert!(ws.accept_disk_version(id).is_err(), "{kind}");
        assert_ne!(ws.session(id).unwrap().document().scene(), &corrupt);
    }
}

#[test]
fn set_component_replaces_a_mount_owned_collider_as_one_value() {
    use nara_editor_core::EditorCommand;
    use nara_reflect::Schema;
    use nara_scene::components::Collider3dSource;
    let registry = EditorRegistry::new(
        [Collider3dSource::type_schema().unwrap()],
        Default::default(),
    )
    .unwrap();
    let asset = AssetId::try_from_uuid(entity(42).as_uuid()).unwrap();
    let mesh = AssetId::try_from_uuid(entity(43).as_uuid()).unwrap();
    let mut prefab = document(32);
    prefab.entities.push(SceneEntity::new(entity(11), "Root"));
    let mut scene = document(31);
    scene.assets.insert(
        "mesh".into(),
        SceneAssetRecord {
            id: mesh,
            hint: VfsPath::new("mesh.glb").unwrap(),
        },
    );
    let mut mount = SceneEntity::new(entity(1), "Mount");
    let mut instance = PrefabInstance::new(asset);
    let component = ComponentTypeId::new(Collider3dSource::COMPONENT_ID);
    let record = |source: Collider3dSource| {
        SceneComponent::known(
            ComponentSchemaVersion::ONE,
            source.encode_component().unwrap(),
        )
    };
    instance.added_components.insert(
        component.clone(),
        record(Collider3dSource {
            shape: "mesh_bounds".into(),
            mesh: Some(nara_asset::AssetProductRef::primary(mesh)),
            ..Default::default()
        }),
    );
    mount.prefab = Some(instance);
    scene.entities.push(mount);
    let mut tab = EditorSession::new(EditorDocument::new(scene).unwrap(), registry);
    tab.set_prefabs([(asset, prefab)].into()).unwrap();
    let cuboid = record(Collider3dSource::default());
    assert!(
        tab.apply(EditorCommand::SetComponent {
            entities: vec![entity(1)],
            component: component.clone(),
            value: cuboid.clone()
        })
        .unwrap()
    );
    assert_eq!(
        tab.document().scene().entities[0]
            .prefab
            .as_ref()
            .unwrap()
            .added_components[&component],
        cuboid
    );
    assert!(tab.undo().unwrap());
}

#[test]
fn collider_shape_and_geometry_are_one_transaction_even_on_a_prefab() {
    use nara_editor_core::EditorCommand;
    use nara_reflect::Schema;
    use nara_scene::components::Collider3dSource;
    let registry = EditorRegistry::new(
        [Collider3dSource::type_schema().unwrap()],
        Default::default(),
    )
    .unwrap();
    let prefab_id = AssetId::try_from_uuid(entity(42).as_uuid()).unwrap();
    let mut prefab = document(32);
    let mut template = SceneEntity::new(entity(11), "Template");
    template.set(&Collider3dSource::default()).unwrap();
    prefab.entities.push(template);
    let mut scene = document(31);
    scene.assets.insert(
        "template".into(),
        SceneAssetRecord {
            id: prefab_id,
            hint: VfsPath::new("template.prefab.ron").unwrap(),
        },
    );
    let mut inherited = SceneEntity::new(entity(1), "Inherited");
    inherited.prefab = Some(PrefabInstance::new(prefab_id));
    scene.entities.push(inherited);
    let mut session = EditorSession::new(EditorDocument::new(scene).unwrap(), registry);
    session.set_prefabs([(prefab_id, prefab)].into()).unwrap();
    let set = |field: &str, value| EditorCommand::SetField {
        component: ComponentTypeId::new(Collider3dSource::COMPONENT_ID),
        entities: vec![entity(1)],
        path: ComponentFieldPath::from_fields([field]),
        value,
    };
    let shape = |name: &str| set("shape", ComponentValue::String(name.into()));
    let mesh = AssetId::try_from_uuid(entity(51).as_uuid()).unwrap();
    let before = session.document().scene().clone();
    assert!(
        session
            .apply(EditorCommand::Batch(vec![
                EditorCommand::DeclareAsset(SceneAssetRecord {
                    id: mesh,
                    hint: VfsPath::new("mesh.glb").unwrap()
                }),
                shape("mesh_bounds"),
                set("mesh", ComponentValue::AssetReference(mesh)),
            ]))
            .unwrap()
    );
    let collider = |session: &EditorSession| {
        session.preview_scene().entities[0]
            .typed::<Collider3dSource>()
            .unwrap()
            .unwrap()
    };
    let paired = collider(&session);
    paired.validate().unwrap();
    assert_eq!(paired.mesh.unwrap().source_id(), mesh);
    assert!(session.undo().unwrap());
    assert_eq!(*session.document().scene(), before);
    assert!(session.redo().unwrap());
    assert!(session.apply(shape("cuboid")).unwrap());
    assert_eq!(collider(&session), Collider3dSource::default());
    assert!(session.undo().unwrap());
    assert_eq!(collider(&session), paired);
    assert!(session.redo().unwrap());
    assert_eq!(collider(&session), Collider3dSource::default());
}

#[test]
fn collider_inheritance_revert_and_paired_apply_round_trip_through_disk() {
    use nara_editor_core::{DocumentWorkspace, EditorCommand};
    use nara_reflect::Schema;
    use nara_scene::components::Collider3dSource;
    let registry = EditorRegistry::new(
        [Collider3dSource::type_schema().unwrap()],
        Default::default(),
    )
    .unwrap();
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("test.scene.ron");
    let template = temp.path().join("base.prefab.ron");
    let prefab_id = AssetId::try_from_uuid(entity(42).as_uuid()).unwrap();
    let mesh = AssetId::try_from_uuid(entity(43).as_uuid()).unwrap();
    let mut prefab = document(32);
    let mut root = SceneEntity::new(entity(11), "Root");
    root.set(&Collider3dSource {
        shape: "mesh_bounds".into(),
        mesh: Some(nara_asset::AssetProductRef::primary(mesh)),
        ..Default::default()
    })
    .unwrap();
    prefab.entities.push(root);
    let alias = SceneAssetRecord {
        id: mesh,
        hint: VfsPath::new("mesh.glb").unwrap(),
    };
    prefab.assets.insert("mesh".into(), alias.clone());
    let mut scene = document(31);
    scene.assets.insert(
        "base".into(),
        SceneAssetRecord {
            id: prefab_id,
            hint: VfsPath::new("base.prefab.ron").unwrap(),
        },
    );
    for id in [1, 2] {
        let mut mount = SceneEntity::new(entity(id), "Mount");
        mount.prefab = Some(PrefabInstance::new(prefab_id));
        scene.entities.push(mount);
    }
    let mut session = EditorSession::new(EditorDocument::new(scene).unwrap(), registry.clone());
    session
        .set_prefabs([(prefab_id, prefab.clone())].into())
        .unwrap();
    session.save_as(&file).unwrap();
    let mut source = EditorSession::new(EditorDocument::new(prefab).unwrap(), registry);
    source.save_as(&template).unwrap();
    let mut ws = DocumentWorkspace::new();
    let source = ws.open_prefab(prefab_id, source).unwrap();
    let scene = ws.open_scene(session).unwrap();
    let set = |field: &str, value| EditorCommand::SetField {
        component: ComponentTypeId::new(Collider3dSource::COMPONENT_ID),
        entities: vec![entity(1)],
        path: ComponentFieldPath::from_fields([field]),
        value,
    };
    let shape = |name: &str| set("shape", ComponentValue::String(name.into()));
    let edit = |ws: &DocumentWorkspace, field: &str| {
        ws.session(scene)
            .unwrap()
            .prefab_overrides(entity(1))
            .into_iter()
            .find(|e| e.path().field().top_level_field() == Some(field))
            .unwrap()
    };
    let cook = || {
        let scene = EditorDocument::open(&file).unwrap();
        nara_scene::cook::cook_scene(scene.scene(), &Default::default(), |_| {
            EditorDocument::open(&template).map(|d| d.scene().clone())
        })
        .unwrap();
    };
    ws.apply(scene, shape("cuboid")).unwrap();
    ws.save(scene).unwrap();
    ws.apply(
        scene,
        EditorCommand::RevertPrefabOverride(edit(&ws, "shape")),
    )
    .unwrap();
    assert!(
        ws.session(scene)
            .unwrap()
            .prefab_overrides(entity(1))
            .is_empty()
    );
    ws.save(scene).unwrap();
    cook();
    assert!(ws.undo(scene).unwrap());
    assert_eq!(
        ws.session(scene).unwrap().prefab_overrides(entity(1)).len(),
        2
    );
    assert!(ws.redo(scene).unwrap());
    for name in ["cuboid", "mesh_bounds"] {
        ws.apply(scene, shape(name)).unwrap();
        if name == "mesh_bounds" {
            assert!(ws.prepare_prefab_apply(scene, &edit(&ws, "shape")).is_err());
            ws.apply(
                scene,
                EditorCommand::Batch(vec![
                    EditorCommand::DeclareAsset(alias.clone()),
                    set("mesh", ComponentValue::AssetReference(mesh)),
                ]),
            )
            .unwrap();
        }
        assert!(ws.prepare_prefab_apply(scene, &edit(&ws, "mesh")).is_err());
        ws.save(scene).unwrap();
        let plan = ws.prepare_prefab_apply(scene, &edit(&ws, "shape")).unwrap();
        ws.confirm_prefab_apply(plan).unwrap();
        let verify = |ws: &DocumentWorkspace| {
            assert!(
                ws.session(scene)
                    .unwrap()
                    .prefab_overrides(entity(1))
                    .is_empty()
            );
            for id in [source, scene] {
                for row in &ws.session(id).unwrap().preview_scene().entities {
                    let c = row.typed::<Collider3dSource>().unwrap().unwrap();
                    c.validate().unwrap();
                    assert_eq!(c.shape, name);
                }
            }
        };
        verify(&ws);
        assert!(ws.undo(source).unwrap());
        assert_eq!(
            ws.session(scene).unwrap().prefab_overrides(entity(1)).len(),
            2
        );
        assert!(ws.redo(scene).unwrap());
        verify(&ws);
        assert_eq!(ws.save_prerequisites(scene).unwrap(), [source]);
        for id in ws.prepare_save_all().unwrap().order {
            ws.save(id).unwrap();
        }
        cook();
    }
}

#[test]
fn degenerate_colliders_are_diagnosed_before_cook() {
    use nara_core::{Vec2, Vec3};
    use nara_reflect::Schema;
    use nara_scene::components::{Collider3dSource, ColliderSource};
    let registry = EditorRegistry::new(
        [
            ColliderSource::type_schema().unwrap(),
            Collider3dSource::type_schema().unwrap(),
        ],
        Default::default(),
    )
    .unwrap();
    let mut scene = document(39);
    for (i, radius) in [Some(0.), None].into_iter().enumerate() {
        let mut row = SceneEntity::new(entity(i as u64 + 1), "Invalid");
        use nara_reflect::SchemaValue;
        let schema = ColliderSource::type_schema().unwrap();
        let mut value = ColliderSource::default().encode_component().unwrap();
        value
            .set_path(&"radius".parse().unwrap(), radius.encode().unwrap())
            .unwrap();
        value
            .set_path(
                &"half_extents".parse().unwrap(),
                Vec2::ZERO.encode().unwrap(),
            )
            .unwrap();
        row.components.insert(
            schema.id().clone(),
            SceneComponent::known(schema.version(), value),
        );
        assert!(row.typed::<ColliderSource>().is_err());
        let schema3d = Collider3dSource::type_schema().unwrap();
        let mut value3d = Collider3dSource::default().encode_component().unwrap();
        value3d
            .set_path(
                &"shape".parse().unwrap(),
                String::from(if i == 0 { "convex_hull" } else { "trimesh" })
                    .encode()
                    .unwrap(),
            )
            .unwrap();
        value3d
            .set_path(
                &"vertices".parse().unwrap(),
                vec![Vec3::ZERO; 4].encode().unwrap(),
            )
            .unwrap();
        value3d
            .set_path(
                &"indices".parse().unwrap(),
                nara_reflect::PackedU32(vec![0, 0, 0]).encode().unwrap(),
            )
            .unwrap();
        row.components.insert(
            schema3d.id().clone(),
            SceneComponent::known(schema3d.version(), value3d),
        );
        if i == 0 {
            assert!(row.typed::<Collider3dSource>().is_err());
        }
        scene.entities.push(row);
    }
    let model = InspectorModel::new(&scene, &[entity(1), entity(2)], &registry);
    assert_eq!(model.cook_diagnostics.len(), 4);
    assert!(
        model
            .cook_diagnostics
            .iter()
            .any(|d| d.message.contains("non-coplanar vertices for convex_hull"))
    );
    assert!(model.cook_diagnostics.iter().any(|d| {
        d.message
            .contains("non-degenerate triangle indices for trimesh")
    }));
}

#[test]
fn keyed_list_inspector_edits_use_canonical_key_path_and_survive_upstream_reorder() {
    use nara_reflect::{
        ComponentPropertyKey, ComponentShapeMember, ComponentValueShape, InsertAnchor,
        KeyedListInsert, KeyedListPatch,
    };

    let loadout_id = ComponentTypeId::new("test.Loadout");
    let slot_shape = ComponentValueShape::record_members([
        ComponentShapeMember::new("slot_id", ComponentValueKind::String)
            .with_id(ComponentFieldId::new("slot_id")),
        ComponentShapeMember::new("name", ComponentValueKind::String)
            .with_id(ComponentFieldId::new("name")),
        ComponentShapeMember::new("damage", ComponentValueKind::U64)
            .with_id(ComponentFieldId::new("damage")),
    ]);
    let schema = ComponentSchema::new(loadout_id.clone(), "Loadout", ComponentSchemaVersion::ONE)
        .with_capabilities(ComponentCapability::SCENE_AUTHORING)
        .with_fields([ComponentFieldSchema::required(
            ComponentFieldId::new("slots"),
            "Slots",
            ComponentFieldPath::from_fields(["slots"]),
            ComponentValueShape::keyed_list(slot_shape, ComponentFieldId::new("slot_id")),
        )
        .with_capabilities(ComponentCapability::SCENE_AUTHORING)]);
    let registry = EditorRegistry::new([schema], ComponentSchemaCatalog::default()).unwrap();

    let slot = |slot_id: &str, name: &str, damage: u64| {
        ComponentValue::map([
            ("slot_id", ComponentValue::String(slot_id.into())),
            ("name", ComponentValue::String(name.into())),
            ("damage", ComponentValue::U64(damage)),
        ])
    };

    let prefab_id = AssetId::try_from_uuid(entity(701).as_uuid()).unwrap();
    let mut prefab = document(702);
    let mut base_row = SceneEntity::new(entity(11), "BaseLoadout");
    base_row.components.insert(
        loadout_id.clone(),
        SceneComponent::known(
            ComponentSchemaVersion::ONE,
            ComponentValue::map([(
                "slots",
                ComponentValue::List(vec![
                    slot("main_hand", "Iron Sword", 10),
                    slot("off_hand", "Wooden Shield", 2),
                ]),
            )]),
        ),
    );
    prefab.entities.push(base_row);

    let mut scene = document(703);
    let mut mount = SceneEntity::new(entity(1), "Hero");
    mount.prefab = Some(PrefabInstance::new(prefab_id));
    scene.entities.push(mount);

    let mut session = EditorSession::new(EditorDocument::new(scene).unwrap(), registry);
    session
        .set_prefabs([(prefab_id, prefab.clone())].into())
        .unwrap();
    session.selection_mut().replace([entity(1)]);

    let model = InspectorModel::for_session(&session);
    let list_path = ComponentFieldPath::from_fields(["slots"]);
    let cmd = model
        .edit_keyed_list_item_field(
            &loadout_id,
            &list_path,
            ComponentPropertyKey::String("main_hand".into()),
            &ComponentFieldPath::from_fields(["damage"]),
            ComponentValue::U64(42),
        )
        .unwrap();
    assert!(session.apply(cmd).unwrap());

    // Stored override MUST use canonical `[key="main_hand"]`, NEVER `[0]`.
    let overrides = &session.document().scene().entities[0]
        .prefab
        .as_ref()
        .unwrap()
        .overrides;
    assert!(
        overrides
            .keys()
            .any(|k| k.contains(r#"slots[key="main_hand"].damage"#)),
        "expected canonical key path in overrides, got: {overrides:?}"
    );
    assert!(
        !overrides.keys().any(|k| k.contains("slots[0]")),
        "must not store fragile index path: {overrides:?}"
    );

    // Upstream inserts a new "head" slot at index 0 -> reload prefabs -> main_hand.damage stays 42!
    let mut updated_prefab = prefab.clone();
    updated_prefab.entities[0].components.insert(
        loadout_id.clone(),
        SceneComponent::known(
            ComponentSchemaVersion::ONE,
            ComponentValue::map([(
                "slots",
                ComponentValue::List(vec![
                    slot("head", "Iron Helm", 0),
                    slot("main_hand", "Mythril Sword", 10),
                    slot("off_hand", "Wooden Shield", 2),
                ]),
            )]),
        ),
    );
    session
        .set_prefabs([(prefab_id, updated_prefab)].into())
        .unwrap();
    let slots_after = session.preview_scene().entities[0].components[&loadout_id]
        .value()
        .unwrap()
        .get("slots")
        .unwrap();
    assert_eq!(
        slots_after,
        &ComponentValue::List(vec![
            slot("head", "Iron Helm", 0),
            slot("main_hand", "Mythril Sword", 42),
            slot("off_hand", "Wooden Shield", 2),
        ])
    );

    // Missing key edit fails cleanly without mutating the document.
    let before_missing = session.document().scene().clone();
    let bad_cmd = model
        .edit_keyed_list_item_field(
            &loadout_id,
            &list_path,
            ComponentPropertyKey::String("missing_slot".into()),
            &ComponentFieldPath::from_fields(["damage"]),
            ComponentValue::U64(99),
        )
        .unwrap();
    assert!(session.apply(bad_cmd).is_err());
    assert_eq!(session.document().scene(), &before_missing);

    // InspectorPatch::KeyedList inserts a new keyed item on a non-prefab entity cleanly.
    let mut local_scene = document(704);
    let mut local_row = SceneEntity::new(entity(2), "LocalHero");
    local_row.components.insert(
        loadout_id.clone(),
        SceneComponent::known(
            ComponentSchemaVersion::ONE,
            ComponentValue::map([(
                "slots",
                ComponentValue::List(vec![slot("main_hand", "Dagger", 5)]),
            )]),
        ),
    );
    local_scene.entities.push(local_row);
    let mut local_session = EditorSession::new(
        EditorDocument::new(local_scene).unwrap(),
        session.registry().clone(),
    );
    local_session.selection_mut().replace([entity(2)]);
    let local_model = InspectorModel::for_session(&local_session);
    let mut patch = KeyedListPatch::default();
    patch.insert.push(KeyedListInsert {
        anchor: InsertAnchor::After(ComponentPropertyKey::String("main_hand".into())),
        value: slot("ring", "Signet", 1),
    });
    let patch_cmd = local_model
        .patch_field(&loadout_id, &list_path, InspectorPatch::KeyedList(patch))
        .unwrap();
    assert!(local_session.apply(patch_cmd).unwrap());
    let local_slots = local_session.preview_scene().entities[0].components[&loadout_id]
        .value()
        .unwrap()
        .get("slots")
        .unwrap();
    assert_eq!(
        local_slots,
        &ComponentValue::List(vec![
            slot("main_hand", "Dagger", 5),
            slot("ring", "Signet", 1),
        ])
    );
}
