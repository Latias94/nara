use nara_ecs::{Component, World};
use nara_reflect::*;
use std::collections::BTreeMap;

fn slots_shape() -> ComponentValueShape {
    ComponentValueShape::keyed_list(
        ComponentValueShape::Record {
            members: vec![
                ComponentShapeMember::new(
                    "id",
                    ComponentValueShape::scalar(ComponentValueKind::String),
                )
                .with_id(ComponentFieldId::new("id")),
            ],
        },
        ComponentFieldId::new("id"),
    )
}

fn slots_schema() -> ComponentSchema {
    ComponentSchema::new(
        ComponentTypeId::new("game.Rack"),
        "Rack",
        ComponentSchemaVersion::ONE,
    )
    .with_fields([ComponentFieldSchema::required(
        ComponentFieldId::new("slots"),
        "Slots",
        "slots".parse().unwrap(),
        slots_shape(),
    )])
}

fn slot() -> ComponentValue {
    ComponentValue::map([("id", ComponentValue::String("A".into()))])
}

fn rack() -> ComponentValue {
    ComponentValue::map([("slots", ComponentValue::List(vec![slot()]))])
}

#[test]
fn record_keys_cannot_be_addressed_as_variants() {
    let schema = slots_schema();
    for selector in ["slots[0]", r#"slots[key="A"]"#] {
        let path = format!("{selector}#id").parse().unwrap();
        assert!(matches!(
            rack().replace_path_with_schema(&path, ComponentValue::Null, &schema),
            Err(ComponentFieldPathError::CannotMutateKeyMember { .. })
        ));
        assert!(matches!(
            rack().canonicalize_path_with_schema(&path, &schema),
            Err(ComponentFieldPathError::VariantMismatch(info)) if info.actual.is_none()
        ));
        assert!(
            rack()
                .get_path_mut_with_schema(&format!("{selector}.id").parse().unwrap(), &schema)
                .is_err()
        );
    }
}

#[test]
fn patch_checks_record_root_before_applying_removals() {
    for root in ["#id", "#other", "[0]"] {
        let mut patch = KeyedListPatch::default();
        patch
            .remove
            .insert(ComponentPropertyKey::String("absent".into()));
        patch.patch.insert(
            ComponentPropertyKey::String("A".into()),
            BTreeMap::from([(root.parse().unwrap(), ComponentValue::Null)]),
        );
        let err = patch
            .validate_and_apply(&ComponentValue::List(vec![slot()]), &slots_shape())
            .unwrap_err();
        if root == "#id" {
            assert!(matches!(
                err,
                KeyedListPatchError::CannotMutateKeyMember { .. }
            ));
        } else {
            assert!(matches!(err, KeyedListPatchError::Path { .. }));
        }
    }
}

#[test]
fn missing_key_reports_qualified_relative_path() {
    let p: FieldPath = r#"slots[key="missing"]"#.parse().unwrap();
    assert!(matches!(
        rack().resolve_path_with_schema(&p, &slots_schema()),
        Err(ComponentFieldPathError::KeyNotFound { path, .. }) if path == p
    ));
}

#[test]
fn bracket_roots_and_dynamic_selectors_obey_schema() {
    for suffix in ["[0]", r#"["a.b"]"#, r#"[key="x"]"#] {
        assert_eq!(
            FieldPath::parse_for(
                &ComponentTypeId::new("game.List"),
                &format!("game.List{suffix}")
            )
            .unwrap(),
            suffix.parse().unwrap()
        );
    }
    let path: FieldPath = r#"items[key="A"]"#.parse().unwrap();
    assert!(
        ComponentValueShape::dynamic_map()
            .path_kind(path.segments())
            .is_err()
    );
}

#[test]
fn list_keys_must_be_explicit() {
    let mut shape = slots_shape();
    let ComponentValueShape::KeyedList { item, .. } = &mut shape else {
        panic!()
    };
    let ComponentValueShape::Record { members } = item.as_mut() else {
        panic!()
    };
    members[0].default_value = Some(ComponentValue::String("A".into()));
    assert!(shape.validate().is_err());
}

#[test]
fn insert_anchor_cannot_name_inserted_key() {
    let patch = KeyedListPatch {
        insert: vec![KeyedListInsert {
            value: slot(),
            anchor: InsertAnchor::Before(ComponentPropertyKey::String("A".into())),
        }],
        ..Default::default()
    };
    assert!(matches!(
        patch.validate_and_apply(&ComponentValue::List(vec![]), &slots_shape()),
        Err(KeyedListPatchError::SelfReferencingAnchor { .. })
    ));
}

#[test]
fn duplicate_set_elements_do_not_compare_equal() {
    let list = |a: [u64; 3]| ComponentValue::List(a.into_iter().map(ComponentValue::U64).collect());
    assert!(!same_set_members(
        &ComponentValueShape::scalar(ComponentValueKind::U64),
        &list([1, 1, 2]),
        &list([1, 2, 2])
    ));
}

#[cfg(feature = "postcard")]
#[test]
fn binary_patch_has_four_positional_phases() {
    let mut patch = KeyedListPatch::default();
    assert_eq!(postcard::to_stdvec(&patch).unwrap(), [0; 4]);
    patch.insert.push(KeyedListInsert {
        value: slot(),
        anchor: InsertAnchor::End,
    });
    assert_eq!(
        postcard::from_bytes::<KeyedListPatch>(&postcard::to_stdvec(&patch).unwrap()).unwrap(),
        patch
    );
}

#[cfg(feature = "postcard")]
#[test]
fn binary_patch_charges_empty_groups_against_other_phases() {
    let mut patch = KeyedListPatch::default();
    patch
        .remove
        .extend((0..MAX_KEYED_LIST_PATCH_OPS as u64).map(ComponentPropertyKey::U64));
    patch
        .patch
        .insert(ComponentPropertyKey::U64(u64::MAX), BTreeMap::new());
    let data =
        postcard::to_stdvec(&(&patch.remove, &patch.insert, &patch.reorder, &patch.patch)).unwrap();
    assert!(postcard::from_bytes::<KeyedListPatch>(&data).is_err());
}

#[cfg(feature = "serde")]
#[test]
fn text_patch_is_sparse_strict_and_charges_duplicates() {
    assert_eq!(
        serde_json::to_string(&KeyedListPatch::default()).unwrap(),
        "{}"
    );
    assert!(serde_json::from_str::<KeyedListPatch>(r#"{"unknown":[]}"#).is_err());
    let data =
        serde_json::json!({"remove":vec![ComponentPropertyKey::U64(0);MAX_KEYED_LIST_PATCH_OPS+1]});
    assert!(serde_json::from_value::<KeyedListPatch>(data).is_err());
}

#[cfg(feature = "serde")]
#[test]
fn tagged_depth_is_bounded_even_without_schema() {
    let mut value = ComponentValue::Null;
    for _ in 0..64 {
        value = ComponentValue::List(vec![value]);
    }
    assert!(
        serde_json::from_value::<ComponentValue>(serde_json::to_value(value).unwrap()).is_err()
    );
}

#[cfg(feature = "serde")]
#[test]
fn schema_defaults_have_a_decode_budget() {
    let mut schema = slots_schema();
    let huge = ComponentValue::List(vec![ComponentValue::Null; 16384]);
    schema.authoring_initial_value = Some(huge.clone());
    assert!(
        serde_json::from_value::<ComponentSchema>(serde_json::to_value(schema).unwrap()).is_err()
    );
    let mut field = slots_schema().fields()[0].clone();
    field.default_value = Some(huge.clone());
    assert!(
        serde_json::from_value::<ComponentFieldSchema>(serde_json::to_value(field).unwrap())
            .is_err()
    );
    let mut member = ComponentShapeMember::new("slot", slots_shape());
    member.default_value = Some(huge);
    assert!(
        serde_json::from_value::<ComponentShapeMember>(serde_json::to_value(member).unwrap())
            .is_err()
    );
}

#[cfg(feature = "serde")]
#[test]
fn schema_defaults_keep_the_node_limit_for_standalone_primitive_lists() {
    let list = ComponentValue::List(vec![ComponentValue::U64(1); 16_384]);
    let wire = serde_json::to_value(&list).unwrap();
    assert_eq!(
        serde_json::from_value::<ComponentValue>(wire).unwrap(),
        list
    );
    let mut member = ComponentShapeMember::new(
        "data",
        ComponentValueShape::list(ComponentValueShape::scalar(ComponentValueKind::U64)),
    );
    member.default_value = Some(list);
    let error =
        serde_json::from_value::<ComponentShapeMember>(serde_json::to_value(member).unwrap())
            .unwrap_err();
    assert!(error.to_string().contains("NodeLimit"), "{error}");
}

#[derive(Component)]
pub(super) struct Rack(ComponentValue);
impl Schema for Rack {
    const COMPONENT_ID: &'static str = "game.Rack";
    fn type_schema() -> Result<TypeSchema, ComponentCodecError> {
        let mut schema = slots_schema().with_capabilities([ComponentCapability::Edit]);
        schema.fields[0]
            .capabilities
            .insert(ComponentCapability::Edit);
        let ComponentValueShape::KeyedList { item, .. } = &mut schema.fields[0].shape else {
            panic!()
        };
        let ComponentValueShape::Record { members } = item.as_mut() else {
            panic!()
        };
        members.push(
            ComponentShapeMember::new("damage", ComponentValueKind::U64)
                .with_id(ComponentFieldId::new("damage")),
        );
        Ok(schema)
    }
    fn encode_component(&self) -> Result<ComponentValue, ComponentCodecError> {
        Ok(self.0.clone())
    }
    fn decode_component(value: ComponentValueRef<'_>) -> Result<Self, ComponentCodecError> {
        Ok(Self(value.to_owned()))
    }
}

pub(super) fn loaded() -> Rack {
    Rack(ComponentValue::map([(
        "slots",
        ComponentValue::List(vec![ComponentValue::map([
            ("id", "A".into()),
            ("damage", 1u32.into()),
        ])]),
    )]))
}

#[test]
fn handwritten_writes_check_schema_and_editability_before_resolving_paths() {
    #[derive(Component)]
    struct ReadOnlyRack(ComponentValue);
    impl Schema for ReadOnlyRack {
        const COMPONENT_ID: &'static str = Rack::COMPONENT_ID;
        fn type_schema() -> Result<TypeSchema, ComponentCodecError> {
            Ok(slots_schema())
        }
        fn encode_component(&self) -> Result<ComponentValue, ComponentCodecError> {
            Ok(self.0.clone())
        }
        fn decode_component(value: ComponentValueRef<'_>) -> Result<Self, ComponentCodecError> {
            Ok(Self(value.to_owned()))
        }
    }

    let mut world = World::new();
    let entity = world.spawn(ReadOnlyRack(rack())).id();
    let ops = SchemaPropertyOps::of::<ReadOnlyRack>();
    for (name, expected) in [
        ("unknown", ComponentCodecError::missing_field("unknown")),
        // The index is absent, but the schema already forbids edits to this list.
        (
            "slots[1]",
            ComponentCodecError::ReadOnlyField {
                field: "slots[1]".into(),
            },
        ),
    ] {
        let path: FieldPath = name.parse().unwrap();
        let values = ops.values(&world, entity).unwrap();
        for deferred in [false, true] {
            let mut staged = None;
            assert_eq!(
                values
                    .stage_field(&path, slot(), &mut staged, deferred)
                    .unwrap_err(),
                expected
            );
            assert!(staged.is_none());
        }
        assert_eq!(values.validate_field(&path, slot()).unwrap_err(), expected);
        for result in [
            ops.write_field(&mut world, entity, &path, slot()),
            ops.write_fields(&mut world, entity, &[(path, slot())]),
        ] {
            let SchemaPropertyError::Codec(error) = result.unwrap_err() else {
                panic!("expected a codec error")
            };
            assert_eq!(error, expected);
        }
    }
}

#[test]
fn rejected_keyed_writes_preserve_the_staged_candidate() {
    let rack = loaded();
    let path = r#"slots[key="A"].damage"#.parse().unwrap();
    for deferred in [false, true] {
        let mut staged = None;
        assert!(
            rack.stage_field(&path, "bad".into(), &mut staged, deferred)
                .is_err()
        );
        assert!(staged.is_none());
        rack.stage_field(&path, 2u32.into(), &mut staged, deferred)
            .unwrap();
        let before = staged.clone();
        assert!(
            rack.stage_field(&path, "bad".into(), &mut staged, deferred)
                .is_err()
        );
        assert_eq!(staged, before);
        assert_eq!(
            staged
                .unwrap()
                .read_path(&"slots[0].damage".parse().unwrap())
                .unwrap(),
            2u32.into()
        );
    }
}

#[test]
fn schema_and_erased_ops_resolve_keys_and_protect_identity() {
    let mut rack = loaded();
    let p = r#"slots[key="A"].damage"#.parse().unwrap();
    let key = "slots[0].id".parse().unwrap();
    assert_eq!(rack.get_field(&p).unwrap(), 1u32.into());
    rack.set_field(&p, 2u32.into()).unwrap();
    assert!(rack.set_field(&key, "B".into()).is_err());
    let mut world = World::new();
    let entity = world.spawn(rack).id();
    let ops = SchemaPropertyOps::of::<Rack>();
    ops.write_field(&mut world, entity, &p, 3u32.into())
        .unwrap();
    assert!(
        ops.write_fields(&mut world, entity, &[(key, "B".into())])
            .is_err()
    );
    assert_eq!(
        ops.values(&world, entity).unwrap().read_field(&p).unwrap(),
        3u32.into()
    );
}

#[cfg(feature = "runtime")]
#[test]
fn runtime_keyed_edits_round_trip_through_undo() {
    let mut caps = RuntimeCapabilities::default();
    caps.register::<Rack>(RuntimeComponentPermissions::read_write())
        .unwrap();
    let mut world = World::new();
    let entity = world.spawn(loaded()).id();
    let id = ComponentTypeId::new(Rack::COMPONENT_ID);
    let p = r#"slots[key="A"].damage"#.parse().unwrap();
    caps.write_field(&mut world, entity, &id, &p, 2u32.into())
        .unwrap();
    let mut tx = caps.begin_transaction(&mut world);
    tx.write_field(entity, &id, &p, 3u32.into()).unwrap();
    let undo = tx.commit().unwrap();
    assert!(undo.matches_current(&caps, &world).unwrap());
    undo.replay(&caps, &mut world).unwrap();
    assert_eq!(
        caps.read_field(&world, entity, &id, &p).unwrap(),
        2u32.into()
    );
    let mut tx = caps.begin_transaction(&mut world);
    assert!(
        tx.write_field(entity, &id, &"slots[0].id".parse().unwrap(), "B".into())
            .is_err()
    );
}

#[test]
fn native_container_errors_identify_the_expected_shape() {
    let list = vec![1u32];
    let map = BTreeMap::from([("x".to_owned(), 1u32)]);
    assert!(matches!(
        list.read_path(&"x".parse().unwrap(), 0),
        Err(ComponentCodecError::FieldPath(
            ComponentFieldPathError::ExpectedList { .. }
        ))
    ));
    assert!(matches!(
        list.read_path(&"[key=1u]".parse().unwrap(), 0),
        Err(ComponentCodecError::FieldPath(
            ComponentFieldPathError::KeyRequiresSchema { .. }
        ))
    ));
    let p = "[0]".parse().unwrap();
    assert!(matches!(
        map.read_path(&p, 0),
        Err(ComponentCodecError::FieldPath(
            ComponentFieldPathError::ExpectedMap { .. }
        ))
    ));
    assert!(matches!(
        __macro_support::split_field_path(&p),
        Err(ComponentCodecError::FieldPath(
            ComponentFieldPathError::ExpectedMap { .. }
        ))
    ));
}

#[test]
fn member_choices_require_unique_nonblank_strings() {
    for (kind, choices) in [
        (ComponentValueKind::String, vec![" "]),
        (ComponentValueKind::String, vec!["a", "a"]),
        (ComponentValueKind::Bool, vec!["a"]),
    ] {
        let mut m = ComponentShapeMember::new("mode", kind);
        m.choices = choices.into_iter().map(String::from).collect();
        assert!(ComponentValueShape::record_members([m]).validate().is_err());
    }
}

#[test]
fn semantic_validator_receives_nested_defaults() {
    let mut m = ComponentShapeMember::new("mode", ComponentValueKind::String);
    m.default_value = Some("auto".into());
    let mut schema = slots_schema().with_value_validator(|_, v| {
        v.field("slots")?.field("mode")?;
        Ok(())
    });
    schema.fields[0].shape = ComponentValueShape::record_members([m]);
    let input = ComponentValue::map([("slots", ComponentValue::Map(BTreeMap::new()))]);
    assert!(schema.with_defaults(input).is_ok());
}

#[test]
fn canonical_alias_and_tombstone_order_is_ignored() {
    let mut a = slots_schema().with_aliases(["Other"]);
    a.fields[0].aliases.push("Other".into());
    a.field_tombstones = vec![
        ComponentFieldId::new("old"),
        ComponentFieldId::new("unused"),
    ];
    let mut b = a.clone();
    b.aliases.reverse();
    b.fields[0].aliases.reverse();
    b.field_tombstones.reverse();
    assert_eq!(a.schema_hash(), b.schema_hash());
    assert!(SchemaDiff::between_schemas(&[a], &[b]).changes().is_empty());
}

#[test]
fn enum_payload_registry_is_display_only() {
    let make = |registry| {
        let mut s = slots_schema();
        s.fields[0].shape = ComponentValueShape::enum_variants([ComponentEnumVariant {
            name: "Bits".into(),
            discriminant: 1,
            payload: Some(ComponentValueShape::bitmask_with_registry(8, registry)),
        }]);
        s
    };
    assert!(SchemaDiff::between_schemas(&[make("old")], &[make("new")]).display_only());
}

#[test]
fn bitmask_preserves_width_and_registry_only_for_absent_numeric_constraints() {
    let shape = ComponentValueShape::bitmask_with_registry(8, "flags");
    assert_eq!(shape.clone().with_numeric_domain(None), shape);
    assert_eq!(shape.clone().with_numeric_interval(None), shape);
    assert!(
        shape
            .clone()
            .with_numeric_domain(Some(ComponentNumericDomain::U8))
            .validate()
            .is_err()
    );
    assert!(
        shape
            .with_numeric_interval(Some(ComponentNumericInterval::U64 {
                min: None,
                max: Some(ComponentNumericBound::Included(255)),
            }))
            .validate()
            .is_err()
    );
}

#[test]
fn missing_channel_includes_parent_field() {
    let value = ComponentValue::map([
        ("other", 0u32.into()),
        ("g", 0u32.into()),
        ("b", 0u32.into()),
    ]);
    assert!(
        nara_core::LinearRgb::decode((&value).into(), "tint")
            .unwrap_err()
            .to_string()
            .contains("tint.r")
    );
}

#[cfg(feature = "postcard")]
#[test]
fn budget_errors_are_consumed_per_field() {
    use __macro_support::read_postcard_field_with_budget as read;
    let mut budget = PostcardElementBudget::with_limit(0);
    assert!(matches!(
        read::<Vec<u32>>(&mut &[1, 1][..], "a", &mut budget),
        Err(ComponentCodecError::ElementBudgetExceeded { .. })
    ));
    assert!(!matches!(
        read::<u32>(&mut &[][..], "b", &mut budget).unwrap_err(),
        ComponentCodecError::ElementBudgetExceeded { .. }
    ));
}

#[cfg(feature = "runtime")]
#[test]
fn runtime_action_rejects_oversized_value_before_dispatch() {
    let mut world = World::new();
    let mut registry = RuntimeActionRegistry::default();
    let id = RuntimeActionId::new("game.send").unwrap();
    registry
        .register(
            ActionDescriptor {
                id: id.clone(),
                doc: String::new(),
                side_effects: false,
                params: vec![ActionParamSchema {
                    name: "items".into(),
                    doc: String::new(),
                    kind: ComponentValueKind::List,
                    required: true,
                }],
            },
            |_, _| Ok(ComponentValue::Null),
        )
        .unwrap();
    world.insert_resource(registry);
    let args = BTreeMap::from([(
        "items".into(),
        ComponentValue::List(vec![ComponentValue::Null; 16384]),
    )]);
    assert!(RuntimeActionRegistry::invoke_action(&mut world, &id, args).is_err());
}

#[cfg(feature = "runtime")]
#[test]
fn scoped_read_errors_hide_codec_details() {
    let mut world = World::new();
    let entity = world.spawn(loaded()).id();
    let id = ComponentTypeId::new(Rack::COMPONENT_ID);
    let p: FieldPath = r#"slots[key="absent"].damage"#.parse().unwrap();
    let mut caps = RuntimeCapabilities::default();
    caps.register::<Rack>(RuntimeComponentPermissions::read_fields([p.clone()]))
        .unwrap();
    for result in [
        caps.read_component(&world, entity, &id),
        caps.read_field(&world, entity, &id, &p),
    ] {
        assert!(
            matches!(result, Err(RuntimeAccessError::Codec { message, .. })
                if message == "component details require full read access")
        );
    }
}

#[cfg(feature = "runtime")]
#[test]
fn ensure_checks_declared_identity_before_duplicate_conflict() {
    #[derive(Component)]
    struct Wrong;
    impl Schema for Wrong {
        const COMPONENT_ID: &'static str = Rack::COMPONENT_ID;
        fn type_schema() -> Result<TypeSchema, ComponentCodecError> {
            let mut schema = slots_schema();
            schema.id = ComponentTypeId::new("game.Wrong");
            Ok(schema)
        }
        fn encode_component(&self) -> Result<ComponentValue, ComponentCodecError> {
            unreachable!()
        }
        fn decode_component(_: ComponentValueRef<'_>) -> Result<Self, ComponentCodecError> {
            unreachable!()
        }
    }
    let mut app = nara_app::App::new();
    app.add_plugin(ComponentRegistryPlugin).unwrap();
    app.register_schema::<Rack>().unwrap();
    assert!(matches!(
        app.ensure_schema::<Wrong>(),
        Err(SchemaRegistrationError::ComponentIdMismatch { .. })
    ));
}

#[cfg(feature = "postcard")]
#[test]
fn dynamic_encoding_limits_match_native_limits() {
    let schema = slots_schema();
    let value = rack();
    assert!(matches!(
        schema.encode_postcard_value_with_limits(&value, PostcardLimits::new(0)),
        Err(ComponentCodecError::ElementBudgetExceeded { .. })
    ));
    assert_eq!(
        schema
            .encode_postcard_value_with_references_and_limits(
                &value,
                PostcardLimits::new(1),
                |_| panic!()
            )
            .unwrap(),
        schema.encode_postcard_value(&value).unwrap()
    );
}

#[cfg(feature = "serde")]
#[test]
fn catalog_encode_limit_is_inclusive() {
    let catalog = ComponentSchemaCatalog::from_components([slots_schema()]).unwrap();
    let text = catalog.to_json_string().unwrap();
    let limits = |size| {
        ComponentCatalogFileLimits::default()
            .with_encoded_bytes(nara_core::ByteLimit::new(size).unwrap())
    };
    assert!(
        catalog
            .to_json_string_with_limits(limits(text.len() - 1))
            .is_err()
    );
    assert_eq!(
        catalog
            .to_json_string_with_limits(limits(text.len()))
            .unwrap(),
        text
    );
}

#[test]
fn validated_component_does_not_construct_extra_skipped_defaults() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static BUILDS: AtomicUsize = AtomicUsize::new(0);
    fn count() -> u32 {
        BUILDS.fetch_add(1, Ordering::Relaxed);
        0
    }
    #[derive(Schema)]
    #[schema(id = "game.Checked", version = 1, validate = Self::check)]
    struct Checked {
        value: u32,
        #[schema(skip, default = count())]
        cache: u32,
    }
    impl Checked {
        fn check(&self) -> Result<(), ComponentCodecError> {
            if self.cache > 1 {
                return Err(ComponentCodecError::Message("cache".into()));
            }
            Ok(())
        }
    }
    let value = ComponentValue::map([("value", 1u32.into())]);
    let decoded = Checked::decode_component((&value).into()).unwrap();
    assert_eq!(BUILDS.load(Ordering::Relaxed), 1);
    assert_eq!(decoded.encode_component().unwrap(), value);
    assert_eq!(BUILDS.load(Ordering::Relaxed), 1);
    assert!(Checked { value: 1, cache: 2 }.encode_component().is_err());
}

#[test]
fn validated_record_shape_is_reused_across_codecs() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static BUILDS: AtomicUsize = AtomicUsize::new(0);
    fn count() -> u32 {
        BUILDS.fetch_add(1, Ordering::Relaxed);
        0
    }
    #[derive(SchemaValue)]
    struct Record {
        #[schema(default = count())]
        amount: u32,
    }
    let value = Record { amount: 1 }.encode().unwrap();
    assert_eq!(Record::decode((&value).into(), "record").unwrap().amount, 1);
    assert_eq!(BUILDS.load(Ordering::Relaxed), 1);
}

#[cfg(feature = "postcard")]
#[test]
fn nan_fails_range_before_custom_validation() {
    #[derive(Schema)]
    #[schema(id = "game.Range", version = 1, validate = Self::check)]
    struct Range {
        #[schema(range = 0.0..=1.0)]
        ratio: f32,
    }
    impl Range {
        fn check(&self) -> Result<(), ComponentCodecError> {
            panic!("range must run first")
        }
    }
    assert!(matches!(
        Range { ratio: f32::NAN }.encode_postcard(),
        Err(ComponentCodecError::InvalidField { field, .. }) if field == "ratio"
    ));
}

#[test]
fn bitmask_and_enum_fingerprints_are_stable() {
    let mut schema = slots_schema();
    schema.fields[0].shape = ComponentValueShape::enum_variants([
        ComponentEnumVariant {
            name: "Flags".into(),
            discriminant: 7,
            payload: Some(ComponentValueShape::bitmask_with_registry(8, "game.flags")),
        },
        ComponentEnumVariant {
            name: "None".into(),
            discriminant: 1,
            payload: None,
        },
    ]);
    let catalog = ComponentSchemaCatalog::from_components([schema.clone()]).unwrap();
    assert_eq!(
        [
            schema.postcard_schema_hash().to_hex(),
            schema.schema_hash().to_hex(),
            catalog.fingerprint().to_hex()
        ],
        [
            "0e6ae35aebad4553967f05981d02bd9dc00b1b958155689eab5ce639db4bf58a",
            "608b6662d3f02990306a462d9f26ae655fbbeb05e51dda1e25ac63e23755b6c8",
            "8c7267e1036e9acea80a31a4484cab0e8877927d7b7f39b63109b31f940769e1"
        ]
    );
}

mod hygiene {
    #![no_implicit_prelude]
    mod str {}
    mod bool {}
    mod u8 {}
    mod u16 {}
    mod u64 {}
    mod f64 {}
    mod usize {}
    macro_rules! unreachable {
        (probe) => {};
        ($($tokens:tt)*) => {
            ::core::compile_error!("unqualified unreachable")
        };
    }
    unreachable!(probe);
    #[derive(::nara_reflect::Schema)]
    #[schema(id = "game.Hygiene", version = 1)]
    struct Root {
        #[schema(step = 1)]
        amount: ::core::primitive::u32,
        state: State,
    }
    #[derive(::nara_reflect::SchemaValue)]
    enum State {
        #[schema(discriminant = 1)]
        Ready,
        #[schema(discriminant = 2)]
        Busy(Flags),
    }
    #[derive(::nara_reflect::SchemaValue)]
    #[schema(bitmask(bits = 8))]
    struct Flags(::core::primitive::u8);
    #[test]
    fn derives_work_without_caller_prelude() {
        let value = Root {
            amount: 2,
            state: State::Busy(Flags(1)),
        };
        ::core::assert!(::nara_reflect::Schema::encode_component(&value).is_ok());
    }
}

#[test]
fn fingerprint_and_capability_walks_stop_at_the_depth_limit() {
    let deep = |mut item| {
        for _ in 0..80 {
            item = ComponentValueShape::list(item);
        }
        let mut schema = slots_schema();
        schema.fields[0].shape = item;
        schema
    };
    let a = deep(ComponentValueShape::EntityRef);
    let b = deep(ComponentValueShape::scalar(ComponentValueKind::U64));
    assert!(a.fields[0].shape.validate().is_err());
    assert_eq!(a.schema_hash(), b.schema_hash());
    assert_eq!(a.postcard_schema_hash(), b.postcard_schema_hash());
    assert!(
        !a.fields[0]
            .clone()
            .with_reference_capabilities()
            .has_capability(ComponentCapability::EntityRef)
    );
}

#[cfg(feature = "serde")]
#[test]
fn oversized_member_path_is_rejected_before_invalid_tail() {
    let member = ComponentMemberPathSegment::Member(ComponentFieldId::new("id"));
    let mut entries = serde_json::to_value(vec![member; 41]).unwrap();
    entries
        .as_array_mut()
        .unwrap()
        .push(serde_json::Value::Null);
    let error = serde_json::from_value::<ComponentMemberPath>(entries).unwrap_err();
    assert!(error.to_string().contains("DepthLimit"));
}

#[cfg(feature = "serde")]
#[test]
fn sparse_text_patch_round_trips_named_fields() {
    let patch = KeyedListPatch {
        insert: vec![KeyedListInsert {
            anchor: InsertAnchor::End,
            value: slot(),
        }],
        ..Default::default()
    };
    let text = ron::to_string(&patch).unwrap();
    assert_eq!(ron::from_str::<KeyedListPatch>(&text).unwrap(), patch);
}

#[test]
fn enum_field_alias_cannot_hide_a_nested_keyed_list() {
    let shape = ComponentValueShape::enum_variants([ComponentEnumVariant {
        name: "Active".into(),
        discriminant: 1,
        payload: Some(slots_shape()),
    }]);
    let value = ComponentValue::map([("Active", ComponentValue::List(vec![slot()]))]);
    for path in ["Active[0].id", "#Active[0].id"] {
        assert!(
            value
                .resolve_set_path_with_shape(&path.parse().unwrap(), &shape)
                .is_err()
        );
    }
}

#[test]
fn native_keyed_field_delegates_concrete_indices() {
    struct Slots(ComponentValue);
    impl SchemaValue for Slots {
        fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
            Ok(Rack::type_schema()?.fields.remove(0).shape)
        }
        fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
            Ok(self.0.clone())
        }
        fn decode(value: ComponentValueRef<'_>, _: &str) -> Result<Self, ComponentCodecError> {
            Ok(Self(value.to_owned()))
        }
        fn prepare_update_path(
            value: &ComponentValue,
            path: &[ComponentFieldPathSegment],
            _: &str,
        ) -> Result<__macro_support::PreparedValueWrite<Self>, ComponentCodecError> {
            assert!(
                matches!(path,[ComponentFieldPathSegment::Index(0), ComponentFieldPathSegment::Field(name)] if name=="damage")
            );
            let candidate = value.clone();
            Ok(Box::new(move |target| target.0 = candidate))
        }
    }
    let field = &Rack::type_schema().unwrap().fields[0];
    let mut slots = Slots(loaded().0.field("slots").unwrap().clone());
    let path = r#"[key="A"].damage"#.parse().unwrap();
    assert_eq!(
        __macro_support::read_persistent_field(&slots, &path).unwrap(),
        1u32.into()
    );
    __macro_support::update_schema_field(&mut slots, &path, 4u32.into(), field).unwrap();
    let mut staged = None;
    Rack::prepare_native_field(&slots, &path, 5u32.into(), field, &mut staged)
        .unwrap()
        .unwrap()(&mut slots);
    assert_eq!(
        __macro_support::read_persistent_field(&slots, &path).unwrap(),
        5u32.into()
    );
    assert!(
        __macro_support::update_schema_field(
            &mut slots,
            &"[0].id".parse().unwrap(),
            "B".into(),
            field
        )
        .is_err()
    );
}

#[test]
fn validated_shape_cache_retries_after_invalid_default() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    fn retry() -> u32 {
        if CALLS.fetch_add(1, Ordering::Relaxed) == 0 {
            2
        } else {
            1
        }
    }
    #[derive(SchemaValue)]
    struct Retry {
        #[schema(default = retry(), range = 0..=1)]
        amount: u32,
    }
    let item = Retry { amount: 1 };
    assert!(item.encode().is_err());
    for _ in 0..2 {
        item.encode().unwrap();
    }
    assert_eq!(CALLS.load(Ordering::Relaxed), 2);
}

#[test]
fn handwritten_batch_decodes_once_and_elides_identical_writes() {
    use nara_ecs::bevy_ecs::change_detection::DetectChanges;
    use std::sync::atomic::{AtomicUsize, Ordering};
    static DECODES: AtomicUsize = AtomicUsize::new(0);
    #[derive(Component)]
    struct Counted(Rack);
    impl Schema for Counted {
        const COMPONENT_ID: &'static str = Rack::COMPONENT_ID;
        fn type_schema() -> Result<TypeSchema, ComponentCodecError> {
            Rack::type_schema()
        }
        fn encode_component(&self) -> Result<ComponentValue, ComponentCodecError> {
            self.0.encode_component()
        }
        fn decode_component(value: ComponentValueRef<'_>) -> Result<Self, ComponentCodecError> {
            DECODES.fetch_add(1, Ordering::Relaxed);
            Rack::decode_component(value).map(Self)
        }
    }
    let mut world = World::new();
    let entity = world.spawn(Counted(loaded())).id();
    let ops = SchemaPropertyOps::of::<Counted>();
    let path: FieldPath = "slots[0].damage".parse().unwrap();
    let edits = [(path.clone(), 2u32.into()), (path, 3u32.into())];
    ops.write_fields(&mut world, entity, &edits).unwrap();
    assert_eq!(DECODES.load(Ordering::Relaxed), 1);
    world.clear_trackers();
    ops.write_fields(&mut world, entity, &edits[1..]).unwrap();
    assert_eq!(DECODES.load(Ordering::Relaxed), 1);
    assert!(
        !world
            .entity(entity)
            .get_ref::<Counted>()
            .unwrap()
            .is_changed()
    );
}

#[cfg(feature = "postcard")]
#[test]
fn patch_fields_share_the_operation_budget_across_groups() {
    let mut patch = KeyedListPatch::default();
    patch
        .patch
        .insert(ComponentPropertyKey::U64(1), BTreeMap::new());
    let fields = (1..MAX_KEYED_LIST_PATCH_OPS)
        .map(|i| {
            (
                FieldPath::from_fields([format!("field{i}")]),
                ComponentValue::Null,
            )
        })
        .collect();
    patch.patch.insert(ComponentPropertyKey::U64(2), fields);
    let round_trip = |patch: &KeyedListPatch| {
        postcard::from_bytes::<KeyedListPatch>(&postcard::to_stdvec(patch).unwrap())
    };
    assert_eq!(round_trip(&patch).unwrap(), patch);
    patch
        .patch
        .get_mut(&ComponentPropertyKey::U64(2))
        .unwrap()
        .insert(FieldPath::from_fields(["extra"]), ComponentValue::Null);
    assert!(round_trip(&patch).is_err());
}

mod property_lifecycle {
    use super::*;
    use nara_ecs::{
        DetectChanges, Resource, bevy_ecs::world::DeferredWorld, lifecycle::HookContext,
    };

    #[derive(Resource, Default)]
    struct Hooks {
        discard: usize,
        insert: usize,
    }

    fn discard(mut world: DeferredWorld, _: HookContext) {
        world.resource_mut::<Hooks>().discard += 1;
    }

    fn insert(mut world: DeferredWorld, _: HookContext) {
        world.resource_mut::<Hooks>().insert += 1;
    }

    #[derive(Component, Schema)]
    #[component(on_discard = discard, on_insert = insert)]
    #[schema(id = "game.MutableStats", version = 1)]
    struct MutableStats {
        value: u32,
    }

    #[derive(Component, Schema)]
    #[component(immutable, on_discard = discard, on_insert = insert)]
    #[schema(id = "game.ImmutableStats", version = 1)]
    struct ImmutableStats {
        value: u32,
    }

    #[test]
    fn mutable_property_writes_change_in_place() {
        let mut world = World::new();
        world.init_resource::<Hooks>();
        let entity = world.spawn(MutableStats { value: 1 }).id();
        world.insert_resource(Hooks::default());
        let ops = SchemaPropertyOps::of::<MutableStats>();
        let path: FieldPath = "value".parse().unwrap();
        for (batch, value) in [(false, 2u32), (true, 4)] {
            world.clear_trackers();
            if batch {
                let edits = [(path.clone(), 3u32.into()), (path.clone(), value.into())];
                ops.write_fields(&mut world, entity, &edits).unwrap();
            } else {
                ops.write_field(&mut world, entity, &path, value.into())
                    .unwrap();
            }
            let stats = world.entity(entity).get_ref::<MutableStats>().unwrap();
            assert_eq!(stats.value, value);
            assert!(stats.is_changed());
            assert!(!stats.is_added());
            assert_eq!(world.resource::<Hooks>().discard, 0);
            assert_eq!(world.resource::<Hooks>().insert, 0);
        }
    }

    #[test]
    fn immutable_property_writes_run_replacement_hooks() {
        let mut world = World::new();
        world.init_resource::<Hooks>();
        let entity = world.spawn(ImmutableStats { value: 1 }).id();
        world.insert_resource(Hooks::default());
        world.clear_trackers();
        SchemaPropertyOps::of::<ImmutableStats>()
            .write_field(&mut world, entity, &"value".parse().unwrap(), 2u32.into())
            .unwrap();
        assert_eq!(world.get::<ImmutableStats>(entity).unwrap().value, 2);
        assert_eq!(world.resource::<Hooks>().discard, 1);
        assert_eq!(world.resource::<Hooks>().insert, 1);
    }
}
