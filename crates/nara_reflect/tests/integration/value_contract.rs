use std::collections::BTreeSet;

#[cfg(feature = "postcard")]
use nara_core::RenderLayerMask;
#[cfg(feature = "postcard")]
use nara_core::source::AssetRef;
use nara_core::{AssetId, EntityUuid};
use nara_ecs::Component;
#[cfg(feature = "postcard")]
use nara_reflect::PostcardReference;
use nara_reflect::{
    BitmaskPatch, ComponentCodecError, ComponentFieldId, ComponentFieldPath,
    ComponentFieldPathError, ComponentRecordSchema, ComponentSchemaCatalog,
    ComponentShapeErrorKind, ComponentValue, ComponentValueKind, ComponentValueShape, Schema,
    SchemaValue, SetPatch,
};

fn entity_id(text: &str) -> EntityUuid {
    text.parse().expect("valid entity uuid")
}

#[test]
fn nested_paths_report_the_failed_segment_for_shared_and_mutable_access() {
    let mut value = ComponentValue::map([(
        "items",
        ComponentValue::List(vec![ComponentValue::map([(
            "Active",
            ComponentValue::map([("hp", 5_u32.into())]),
        )])]),
    )]);
    let hp: ComponentFieldPath = "items[0]#Active.hp".parse().unwrap();
    *value.get_path_mut(&hp).unwrap() = ComponentValue::from(8_u64);
    assert_eq!(value.get_path(&hp).unwrap().as_u64(), Some(8));

    let missing = "items[0]#Active.missing";
    let out_of_bounds = "items[1]";
    for (path, expected) in [
        (
            "items[0]#Active.missing.tail",
            ComponentFieldPathError::MissingField {
                path: missing.parse().unwrap(),
                field: "missing".into(),
            },
        ),
        (
            "items[1]#Active.hp",
            ComponentFieldPathError::IndexOutOfBounds {
                path: out_of_bounds.parse().unwrap(),
                index: 1,
                len: 1,
            },
        ),
        (
            "items[0]#Active.hp.tail",
            ComponentFieldPathError::ExpectedMap { path: hp.clone() },
        ),
    ] {
        let path = path.parse().unwrap();
        assert_eq!(value.get_path(&path), Err(expected.clone()));
        assert_eq!(value.get_path_mut(&path), Err(expected));
    }
}

#[test]
fn component_value_conversions_preserve_kinds_and_reject_nonfinite_numbers() {
    let asset: AssetId = "0193f100-2222-7000-8000-000000000011".parse().unwrap();
    let entity = entity_id("0193f100-2222-7000-8000-000000000012");
    assert!(ComponentValue::default().is_null());
    assert_eq!(ComponentValue::from(true), ComponentValue::Bool(true));
    assert_eq!(ComponentValue::from(-1_i32), ComponentValue::from(-1_i64));
    assert_eq!(ComponentValue::from(1_u32), ComponentValue::U64(1));
    assert_eq!(
        ComponentValue::from(asset).as_asset_reference(),
        Some(&asset)
    );
    assert_eq!(
        ComponentValue::from(entity).as_entity_reference(),
        Some(&entity)
    );
    assert_eq!(
        ComponentValue::from("value"),
        ComponentValue::from(String::from("value"))
    );
    assert_eq!(
        ComponentValue::try_from(1.25_f32),
        ComponentValue::try_from(1.25_f64)
    );
    assert!(ComponentValue::try_from(f32::NAN).is_err());
    assert!(ComponentValue::try_from(f64::INFINITY).is_err());
    let value = ComponentValue::List(vec![ComponentValue::Bytes(vec![1, 2])]);
    assert_eq!(
        value.as_list().unwrap()[0].as_bytes(),
        Some([1, 2].as_slice())
    );
    assert!(value.as_map().is_none());
}

#[cfg(feature = "postcard")]
fn asset_id(text: &str) -> AssetId {
    text.parse().expect("valid asset id")
}

#[derive(Debug, Clone, PartialEq, SchemaValue)]
#[schema(bitmask(bits = 8, registry = "collision_groups"))]
struct GroupFlags(u8);

#[derive(Debug, Clone, PartialEq, SchemaValue)]
struct TableRowRecord {
    key: String,
    #[schema(range = 0.0..=100.0)]
    weight: f32,
    tags: BTreeSet<String>,
    flags: GroupFlags,
}

#[derive(SchemaValue)]
struct RangedRecord {
    #[schema(id = "hp", range = 1..=10)]
    health: u32,
    #[schema(skip)]
    runtime: bool,
}

#[test]
fn record_decoder_rejects_mismatched_members_before_reading_cells() {
    let ComponentValueShape::Record { members } = RangedRecord::value_shape().unwrap() else {
        unreachable!()
    };
    let mut wrong_id = members[0].clone();
    wrong_id.id = Some(ComponentFieldId::new("other"));
    let mut wrong_name = members[0].clone();
    wrong_name.name = "other".into();
    let mut extra = wrong_id.clone();
    extra.name = "other".into();
    for layout in [
        vec![],
        vec![wrong_id],
        vec![wrong_name],
        vec![members[0].clone(), extra],
    ] {
        let schema = ComponentRecordSchema::new(layout);
        let result =
            RangedRecord::decode_record(&schema, |_| panic!("unexpected cell read"), "row");
        assert!(matches!(
            result,
            Err(ComponentCodecError::InvalidField { .. })
        ));
    }
}

#[test]
fn record_decoder_decodes_the_same_cell_it_range_checked() {
    let ComponentValueShape::Record { members } = RangedRecord::value_shape().unwrap() else {
        unreachable!()
    };
    let schema = ComponentRecordSchema::new(members);
    let valid = ComponentValue::U64(7);
    let invalid = ComponentValue::U64(11);
    let reads = std::cell::Cell::new(0);
    let cell = |index| {
        assert_eq!(index, 0);
        reads.set(reads.get() + 1);
        Some(if reads.get() == 1 { &valid } else { &invalid }.into())
    };
    let record = RangedRecord::decode_record(&schema, cell, "row").unwrap();
    assert_eq!(reads.get(), 1);
    assert_eq!(record.health, 7);
    assert!(!record.runtime);
    assert!(RangedRecord::decode_record(&schema, |_| Some((&invalid).into()), "row").is_err());
}

#[cfg(feature = "postcard")]
#[derive(Debug, Clone, PartialEq, SchemaValue)]
enum ShapeValueOrderA {
    #[schema(discriminant = 10)]
    Idle,
    #[schema(discriminant = 500)]
    Radius(f32),
    #[schema(discriminant = 42)]
    Link {
        target: EntityUuid,
        asset: AssetRef,
        #[schema(range = 1..=64)]
        count: u32,
    },
}

#[cfg(feature = "postcard")]
#[derive(Debug, Clone, PartialEq, SchemaValue)]
enum ShapeValueOrderB {
    #[schema(discriminant = 42)]
    Edge {
        target: EntityUuid,
        asset: AssetRef,
        #[schema(range = 1..=64)]
        count: u32,
    },
    #[schema(discriminant = 10)]
    Resting,
    #[schema(discriminant = 500)]
    Sphere(f32),
}

#[cfg(feature = "postcard")]
#[derive(Component, Debug, Clone, PartialEq, Schema)]
#[schema(id = "nara.test.EnumHost", version = 1, group = "Gameplay")]
struct EnumHostA {
    shape: ShapeValueOrderA,
    tags: BTreeSet<String>,
    layers: RenderLayerMask,
}

#[cfg(feature = "postcard")]
#[derive(Component, Debug, Clone, PartialEq, Schema)]
#[schema(
    id = "nara.test.EnumHost",
    version = 1,
    alias = "Renamed Host",
    group = "RenamedGroup"
)]
struct EnumHostB {
    #[schema(
        alias = "AltShape",
        tooltip = "Moved variant order and renamed variants"
    )]
    shape: ShapeValueOrderB,
    #[schema(tooltip = "Tag set")]
    tags: BTreeSet<String>,
    #[schema(unit = "bits")]
    layers: RenderLayerMask,
}

#[derive(Component, Debug, Clone, PartialEq, Schema)]
#[schema(id = "nara.test.TopLevelEnum", version = 1, group = "Gameplay")]
enum TopLevelEnum {
    #[schema(discriminant = 7)]
    Sleeping,
    #[schema(discriminant = 300)]
    Active {
        hp: u32,
        target: EntityUuid,
        #[schema(skip)]
        cache: u32,
    },
}

#[cfg(feature = "postcard")]
#[derive(Component, Debug, Clone, PartialEq, Schema)]
#[schema(id = "nara.test.MetaBaseline", version = 1, group = "Alpha")]
struct MetaBaseline {
    #[schema(
        range = 0.0..=10.0,
        step = 0.5,
        unit = "m/s",
        tooltip = "Original tooltip"
    )]
    speed: f32,
    #[schema(choices("fast", "slow"))]
    mode: String,
    flags: GroupFlags,
}

#[cfg(feature = "postcard")]
#[derive(Component, Debug, Clone, PartialEq, Schema)]
#[schema(
    id = "nara.test.MetaBaseline",
    version = 1,
    alias = "Alias One",
    alias = "Alias Two",
    group = "Beta"
)]
struct MetaPresentationEdited {
    #[schema(
        alias = "Velocity",
        range = 0.0..=10.0,
        step = 0.25,
        unit = "px/s",
        tooltip = "Updated tooltip"
    )]
    speed: f32,
    #[schema(choices("fast", "slow"), tooltip = "Mode choice")]
    mode: String,
    flags: GroupFlags,
}

#[cfg(feature = "postcard")]
#[derive(Component, Debug, Clone, PartialEq, Schema)]
#[schema(id = "nara.test.MetaBaseline", version = 1, group = "Alpha")]
struct MetaConstraintEdited {
    #[schema(
        range = 0.0..=20.0,
        step = 0.5,
        unit = "m/s",
        tooltip = "Original tooltip"
    )]
    speed: f32,
    #[schema(choices("fast", "slow"))]
    mode: String,
    flags: GroupFlags,
}

#[test]
fn variant_paths_round_trip_and_guard_the_active_payload() {
    for source in [
        "shape#Box.half_extents.x",
        "items[0]#Active.hp",
        "#Active.target",
        "[0]#Active.hp",
    ] {
        let path: ComponentFieldPath = source.parse().unwrap();
        assert_eq!(path.to_string(), source);
    }
    let mut value = ComponentValue::map([(
        "Active",
        ComponentValue::map([("hp", ComponentValue::U64(5))]),
    )]);
    let active = "#Active.hp".parse().unwrap();
    assert_eq!(value.get_path(&active).unwrap(), &ComponentValue::U64(5));
    value.replace_path(&active, ComponentValue::U64(9)).unwrap();
    let inactive = "#Idle".parse().unwrap();
    let original = value.clone();
    assert!(matches!(
        value.set_path(&inactive, ComponentValue::Null),
        Err(ComponentFieldPathError::VariantMismatch(mismatch))
            if mismatch.expected == "Idle" && mismatch.actual.as_deref() == Some("Active")
    ));
    assert_eq!(value, original);
    assert!(std::mem::size_of::<ComponentFieldPathError>() <= 56);
    assert!(std::mem::size_of::<nara_reflect::ComponentCodecError>() <= 64);
}

#[test]
fn non_ecs_schema_value_round_trips_without_component() {
    let row = TableRowRecord {
        key: "potion.small".into(),
        weight: 12.5,
        tags: BTreeSet::from(["consumable".into(), "heal".into()]),
        flags: GroupFlags(0b0010_0101),
    };
    let encoded = row.encode().unwrap();
    let decoded = TableRowRecord::decode((&encoded).into(), "row").unwrap();
    assert_eq!(decoded, row);

    #[cfg(feature = "postcard")]
    {
        let bytes = row.encode_value_postcard().unwrap();
        let round_trip = TableRowRecord::decode_value_postcard(&bytes).unwrap();
        assert_eq!(round_trip, row);
    }
}

#[test]
fn top_level_enum_component_supports_variant_field_access() {
    let target = entity_id("0193f100-1111-7000-8000-000000000001");
    let mut component = TopLevelEnum::Active {
        hp: 25,
        target,
        cache: 99,
    };
    let schema = TopLevelEnum::type_schema().unwrap();
    ComponentSchemaCatalog::from_components([schema.clone()]).unwrap();

    let hp_path: ComponentFieldPath = "#Active.hp".parse().unwrap();
    assert_eq!(
        component.get_field(&hp_path).unwrap(),
        ComponentValue::U64(25)
    );
    component
        .set_field(&hp_path, ComponentValue::U64(40))
        .unwrap();
    assert_eq!(
        component,
        TopLevelEnum::Active {
            hp: 40,
            target,
            cache: 99
        }
    );
    let invalid = "Active.hp".parse().unwrap();
    assert!(component.get_field(&invalid).is_err());
    assert!(
        component
            .set_field(&invalid, ComponentValue::U64(41))
            .is_err()
    );
    assert!(
        component
            .prepare_field_write(&invalid, ComponentValue::U64(41), &schema, &mut None)
            .is_err()
    );

    let apply = component
        .prepare_field_write(&hp_path, ComponentValue::U64(42), &schema, &mut None)
        .unwrap()
        .unwrap();
    apply(&mut component);
    assert_eq!(
        component,
        TopLevelEnum::Active {
            hp: 42,
            target,
            cache: 99
        }
    );

    let wrong_path: ComponentFieldPath = "#Sleeping".parse().unwrap();
    assert!(component.get_field(&wrong_path).is_err());
    assert!(
        component
            .set_field(&wrong_path, ComponentValue::Null)
            .is_err()
    );
}

#[cfg(feature = "postcard")]
#[test]
fn sparse_enum_discriminants_produce_identical_postcard_bytes_and_wire_hashes_across_reorder_and_rename()
 {
    let schema_a = EnumHostA::type_schema().unwrap();
    let schema_b = EnumHostB::type_schema().unwrap();
    assert_ne!(schema_a.schema_hash(), schema_b.schema_hash());
    assert_eq!(
        schema_a.postcard_schema_hash(),
        schema_b.postcard_schema_hash()
    );

    let target = entity_id("0193f100-aaaa-7000-8000-000000000002");
    let asset = asset_id("0193f100-bbbb-7000-8000-000000000003");
    let tags = BTreeSet::from(["zeta".into(), "alpha".into(), "mid".into()]);
    let layers = RenderLayerMask::layer(0).with(7).with(63);

    let cases = [
        (
            EnumHostA {
                shape: ShapeValueOrderA::Idle,
                tags: tags.clone(),
                layers,
            },
            EnumHostB {
                shape: ShapeValueOrderB::Resting,
                tags: tags.clone(),
                layers,
            },
            vec![],
        ),
        (
            EnumHostA {
                shape: ShapeValueOrderA::Radius(3.5),
                tags: tags.clone(),
                layers,
            },
            EnumHostB {
                shape: ShapeValueOrderB::Sphere(3.5),
                tags: tags.clone(),
                layers,
            },
            vec![],
        ),
        (
            EnumHostA {
                shape: ShapeValueOrderA::Link {
                    target,
                    asset: AssetRef::StableId(asset),
                    count: 17,
                },
                tags: tags.clone(),
                layers,
            },
            EnumHostB {
                shape: ShapeValueOrderB::Edge {
                    target,
                    asset: AssetRef::StableId(asset),
                    count: 17,
                },
                tags,
                layers,
            },
            vec![
                PostcardReference::Entity(target),
                PostcardReference::immediate_asset(nara_core::source::AssetProductRef::primary(
                    asset,
                )),
            ],
        ),
    ];

    for (host_a, host_b, expected_refs) in cases {
        let native_a = host_a.encode_postcard().unwrap();
        let native_b = host_b.encode_postcard().unwrap();
        assert_eq!(native_a, native_b);

        let value_a = host_a.encode_component().unwrap();
        let value_b = host_b.encode_component().unwrap();
        let mut dyn_refs_a = Vec::new();
        let dynamic_a = schema_a
            .encode_postcard_value_with_references(&value_a, |r| dyn_refs_a.push(r))
            .unwrap();
        let mut dyn_refs_b = Vec::new();
        let dynamic_b = schema_b
            .encode_postcard_value_with_references(&value_b, |r| dyn_refs_b.push(r))
            .unwrap();
        assert_eq!(native_a, dynamic_a);
        assert_eq!(native_b, dynamic_b);

        let mut native_refs = Vec::new();
        host_a
            .visit_postcard_references(&mut |r| native_refs.push(r))
            .unwrap();
        assert_eq!(native_refs, expected_refs);
        assert_eq!(dyn_refs_a, expected_refs);
        assert_eq!(dyn_refs_b, expected_refs);

        assert_eq!(EnumHostA::decode_postcard(&native_b).unwrap(), host_a);
        assert_eq!(EnumHostB::decode_postcard(&native_a).unwrap(), host_b);
    }
}

#[cfg(feature = "postcard")]
#[test]
fn postcard_schema_hash_ignores_presentation_metadata_and_tracks_wire_constraints() {
    let baseline = MetaBaseline::type_schema().unwrap();
    let edited_meta = MetaPresentationEdited::type_schema().unwrap();
    let edited_constraint = MetaConstraintEdited::type_schema().unwrap();

    assert_ne!(baseline.schema_hash(), edited_meta.schema_hash());
    assert_eq!(
        baseline.postcard_schema_hash(),
        edited_meta.postcard_schema_hash()
    );

    assert_ne!(
        baseline.postcard_schema_hash(),
        edited_constraint.postcard_schema_hash()
    );

    let mut registry_renamed = baseline.clone();
    registry_renamed.fields[2].shape =
        ComponentValueShape::bitmask_with_registry(8, "renamed_groups");
    assert_ne!(baseline.schema_hash(), registry_renamed.schema_hash());
    assert_eq!(
        baseline.postcard_schema_hash(),
        registry_renamed.postcard_schema_hash()
    );

    let mut width_changed = baseline.clone();
    width_changed.fields[2].shape =
        ComponentValueShape::bitmask_with_registry(16, "collision_groups");
    assert_ne!(
        baseline.postcard_schema_hash(),
        width_changed.postcard_schema_hash()
    );
}

#[cfg(feature = "postcard")]
#[test]
fn read_only_permissions_preserve_the_postcard_schema_hash() {
    #[derive(Component, Schema)]
    #[schema(id = "nara.test.Permissions", version = 1, alias = "Permissions")]
    struct Editable {
        amount: u32,
    }

    #[derive(Component, Schema)]
    #[schema(id = "nara.test.Permissions", version = 1, alias = "Permissions")]
    struct ReadOnly {
        #[schema(read_only)]
        amount: u32,
    }

    let editable = Editable::type_schema().unwrap();
    let read_only = ReadOnly::type_schema().unwrap();
    assert!(!editable.fields()[0].is_read_only());
    assert!(read_only.fields()[0].is_read_only());
    assert_ne!(editable.schema_hash(), read_only.schema_hash());
    assert_eq!(
        editable.postcard_schema_hash(),
        read_only.postcard_schema_hash()
    );

    let bytes = Editable { amount: 17 }.encode_postcard().unwrap();
    assert_eq!(ReadOnly::decode_postcard(&bytes).unwrap().amount, 17);
}

#[test]
fn set_and_bitmask_validation_and_patches_are_deterministic() {
    let set_shape =
        ComponentValueShape::set(ComponentValueShape::scalar(ComponentValueKind::String));
    let duplicate = ComponentValue::List(vec![
        ComponentValue::String("a".into()),
        ComponentValue::String("a".into()),
    ]);
    assert_eq!(
        set_shape.validate_value(&duplicate).unwrap_err().kind,
        ComponentShapeErrorKind::DuplicateSetItem
    );

    let current = ComponentValue::List(vec![
        ComponentValue::String("beta".into()),
        ComponentValue::String("alpha".into()),
    ]);
    let patch = SetPatch {
        add: vec![
            ComponentValue::String("gamma".into()),
            ComponentValue::String("overlap".into()),
        ],
        remove: vec![
            ComponentValue::String("alpha".into()),
            ComponentValue::String("overlap".into()),
        ],
    };
    assert_eq!(
        patch.apply(&current, &set_shape).unwrap(),
        ComponentValue::List(vec![
            ComponentValue::String("beta".into()),
            ComponentValue::String("gamma".into()),
        ])
    );

    let bitmask_shape = ComponentValueShape::bitmask(8);
    assert!(
        bitmask_shape
            .validate_value(&ComponentValue::U64(0xFF))
            .is_ok()
    );
    assert_eq!(
        bitmask_shape
            .validate_value(&ComponentValue::U64(0x100))
            .unwrap_err()
            .kind,
        ComponentShapeErrorKind::BitmaskOutOfRange {
            bits: 8,
            value: 0x100
        }
    );

    let mask_patch = BitmaskPatch {
        set: 0b0000_1110,
        clear: 0b0000_0101,
    };
    assert_eq!(mask_patch.apply(0b0000_0001, 8).unwrap(), 0b0000_1010);
    assert!(
        BitmaskPatch {
            set: 1 << 8,
            clear: 0
        }
        .apply(0, 8)
        .is_err()
    );
}

#[derive(Debug, PartialEq, SchemaValue)]
struct NestedStats {
    x: u32,
    #[schema(skip)]
    cache: u32,
}

#[derive(Debug, PartialEq, SchemaValue)]
enum NestedState {
    #[schema(discriminant = 0)]
    Idle,
    #[schema(discriminant = 1)]
    Active {
        hp: u32,
        #[schema(skip)]
        cache: u32,
    },
}

#[derive(Component, Schema)]
#[schema(id = "nara.test.NestedRuntimeState", version = 1)]
struct NestedRuntimeState {
    nested: NestedStats,
    states: Vec<Option<NestedState>>,
}

#[test]
fn member_writes_keep_native_runtime_state_through_staged_updates() {
    let mut component = NestedRuntimeState {
        nested: NestedStats { x: 1, cache: 11 },
        states: vec![Some(NestedState::Active { hp: 5, cache: 22 })],
    };
    let x = "nested.x".parse().unwrap();
    let hp = "states[0]#Active.hp".parse().unwrap();
    component.set_field(&x, ComponentValue::U64(2)).unwrap();
    component.set_field(&hp, ComponentValue::U64(6)).unwrap();
    let schema = NestedRuntimeState::type_schema().unwrap();
    let mut staged = None;
    let writes: Vec<_> = [(&x, 3), (&hp, 7), (&hp, 8)]
        .into_iter()
        .map(|(path, value)| {
            component
                .prepare_field_write(path, ComponentValue::U64(value), &schema, &mut staged)
                .unwrap()
                .unwrap()
        })
        .collect();
    for write in writes {
        write(&mut component);
    }
    assert_eq!(component.nested, NestedStats { x: 3, cache: 11 });
    assert_eq!(
        component.states,
        [Some(NestedState::Active { hp: 8, cache: 22 })]
    );

    let state = "states[0]".parse().unwrap();
    let mut staged = None;
    let idle = component
        .prepare_field_write(
            &state,
            NestedState::Idle.encode().unwrap(),
            &schema,
            &mut staged,
        )
        .unwrap()
        .unwrap();
    let active = component
        .prepare_field_write(
            &state,
            NestedState::Active { hp: 10, cache: 999 }.encode().unwrap(),
            &schema,
            &mut staged,
        )
        .unwrap()
        .unwrap();
    let hp = component
        .prepare_field_write(&hp, ComponentValue::U64(12), &schema, &mut staged)
        .unwrap()
        .unwrap();
    for write in [idle, active, hp] {
        write(&mut component);
    }
    assert_eq!(
        component.states,
        [Some(NestedState::Active { hp: 12, cache: 0 })]
    );
}

#[test]
fn erased_writes_support_immutable_components_and_report_missing_values() {
    use nara_ecs::World;
    use nara_reflect::{SchemaPropertyError, SchemaPropertyOps};

    #[derive(Component, Schema)]
    #[component(storage = "SparseSet", immutable)]
    #[schema(id = "nara.test.FixedValue", version = 1)]
    struct FixedValue {
        amount: u32,
    }

    let mut world = World::new();
    let ops = SchemaPropertyOps::of::<FixedValue>();
    let entity = world.spawn(FixedValue { amount: 1 }).id();
    let path = "amount".parse().unwrap();
    ops.write_field(&mut world, entity, &path, 2_u32.into())
        .unwrap();
    assert_eq!(world.get::<FixedValue>(entity).unwrap().amount, 2);
    world.entity_mut(entity).remove::<FixedValue>();
    assert!(matches!(
        ops.write_field(&mut world, entity, &path, 3_u32.into()),
        Err(SchemaPropertyError::MissingComponent(
            "nara.test.FixedValue"
        ))
    ));
}

#[cfg(feature = "postcard")]
#[test]
fn postcard_field_only_advances_the_input_after_success() {
    use nara_reflect::__macro_support::read_postcard_field;
    let mut bytes = &[7, 0x80][..];
    assert_eq!(read_postcard_field::<u32>(&mut bytes, "first").unwrap(), 7);
    assert_eq!(bytes, &[0x80]);
    let error = read_postcard_field::<u32>(&mut bytes, "second").unwrap_err();
    assert!(error.to_string().contains("second"));
    assert_eq!(bytes, &[0x80]);
}

#[test]
fn erased_writes_validate_the_complete_candidate_before_mutating_the_world() {
    use nara_ecs::World;
    use nara_reflect::SchemaPropertyOps;

    #[derive(Component, Schema)]
    #[schema(id = "nara.test.Interval", version = 1, validate = Self::validate)]
    struct Interval {
        low: u32,
        high: u32,
        #[schema(skip)]
        cache: u32,
    }

    impl Interval {
        fn validate(&self) -> Result<(), ComponentCodecError> {
            if self.low > self.high {
                return Err(ComponentCodecError::Message("inverted interval".into()));
            }
            Ok(())
        }
    }

    const OPS: SchemaPropertyOps = SchemaPropertyOps::of::<Interval>();
    let mut world = World::new();
    let entity = world
        .spawn(Interval {
            low: 1,
            high: 2,
            cache: 42,
        })
        .id();
    let low: ComponentFieldPath = "low".parse().unwrap();
    let high: ComponentFieldPath = "high".parse().unwrap();
    let before = OPS.capture_restore(&world, entity).unwrap();
    assert!(
        OPS.write_field(&mut world, entity, &low, ComponentValue::U64(3))
            .is_err()
    );
    let mut edits = [
        (low.clone(), ComponentValue::U64(3)),
        (high, ComponentValue::U64(4)),
    ];
    OPS.write_fields(&mut world, entity, &edits).unwrap();
    edits[0].1 = ComponentValue::U64(6);
    edits[1].1 = ComponentValue::U64(5);
    assert!(OPS.write_fields(&mut world, entity, &edits).is_err());
    let current = world.get::<Interval>(entity).unwrap();
    assert_eq!((current.low, current.high, current.cache), (3, 4, 42));
    world.entity_mut(entity).remove::<Interval>();
    before(&mut world);
    let restored = world.get::<Interval>(entity).unwrap();
    assert_eq!((restored.low, restored.high, restored.cache), (1, 2, 0));
}

#[derive(SchemaValue)]
enum RangedPayload {
    #[schema(discriminant = 1)]
    Radius(#[schema(range = 0.0..=1.0)] f32),
    #[schema(discriminant = 2)]
    Bounds {
        #[schema(range = -1.0..=1.0)]
        extent: f64,
    },
}

#[test]
fn float_ranges_use_the_tuple_and_named_payload_types() {
    assert!(RangedPayload::Radius(0.5).encode().is_ok());
    assert!(RangedPayload::Radius(2.0).encode().is_err());
    assert!(RangedPayload::Bounds { extent: -0.5 }.encode().is_ok());
    assert!(RangedPayload::Bounds { extent: -2.0 }.encode().is_err());
}

#[cfg(feature = "postcard")]
#[test]
fn postcard_value_visitors_resolve_self_in_struct_and_enum_field_types() {
    trait ScalarType {
        type Scalar;
    }

    #[derive(Debug, PartialEq, SchemaValue)]
    struct ScalarRecord {
        #[schema(range = 1..=15)]
        scalar: <Self as ScalarType>::Scalar,
    }

    impl ScalarType for ScalarRecord {
        type Scalar = u32;
    }

    #[derive(Debug, PartialEq, SchemaValue)]
    enum ScalarPayload {
        #[schema(discriminant = 1)]
        Tuple(Option<<Self as ScalarType>::Scalar>),
        #[schema(discriminant = 2)]
        Named {
            scalar: <Self as ScalarType>::Scalar,
        },
    }

    impl ScalarType for ScalarPayload {
        type Scalar = i32;
    }

    let record = ScalarRecord { scalar: 12 };
    let bytes = record.encode_value_postcard().unwrap();
    assert_eq!(ScalarRecord::decode_value_postcard(&bytes).unwrap(), record);
    for payload in [
        ScalarPayload::Tuple(Some(-13)),
        ScalarPayload::Named { scalar: 14 },
    ] {
        let bytes = payload.encode_value_postcard().unwrap();
        assert_eq!(
            ScalarPayload::decode_value_postcard(&bytes).unwrap(),
            payload
        );
    }
}

#[cfg(feature = "postcard")]
#[test]
fn transparent_postcard_limits_are_local_to_one_call() {
    #[derive(Debug, PartialEq, Schema)]
    #[schema(id = "nara.test.TransparentList", version = 1, transparent)]
    struct Items(Vec<u32>);
    let items = Items(vec![1, 2]);
    let strict = nara_reflect::PostcardLimits::new(1);
    assert!(items.encode_postcard_with_limits(strict).is_err());
    let bytes = items.encode_postcard().unwrap();
    assert!(Items::decode_postcard_with_limits(&bytes, strict).is_err());
    assert_eq!(Items::decode_postcard(&bytes).unwrap(), items);
}

#[cfg(feature = "postcard")]
#[test]
fn zero_byte_collection_elements_consume_a_shared_budget() {
    use std::sync::atomic::{AtomicU32, Ordering};
    static DECODED: AtomicU32 = AtomicU32::new(0);

    fn count_decoded() {
        DECODED.fetch_add(1, Ordering::Relaxed);
    }

    #[derive(SchemaValue)]
    struct Empty {
        #[schema(skip, default = count_decoded())]
        _cache: (),
    }

    #[derive(Component, Schema)]
    #[schema(id = "nara.test.EmptyCollection", version = 1)]
    struct EmptyCollection {
        first: Vec<Empty>,
        second: Vec<Empty>,
    }

    let large = postcard::to_allocvec(&1_000_000_u32).unwrap();
    let error = Vec::<Empty>::decode_value_postcard(&large).err().unwrap();
    assert!(
        error
            .to_string()
            .contains("collection element budget exceeded")
    );
    assert_eq!(DECODED.load(Ordering::Relaxed), 0);

    let mut combined = postcard::to_allocvec(&40_000_u32).unwrap();
    combined.extend(postcard::to_allocvec(&40_000_u32).unwrap());
    let error = EmptyCollection::decode_postcard(&combined).err().unwrap();
    assert!(
        error
            .to_string()
            .contains("collection element budget exceeded")
    );
    assert_eq!(DECODED.load(Ordering::Relaxed), 40_000);
    let limits = nara_reflect::PostcardLimits::new(80_000);
    let decoded = EmptyCollection::decode_postcard_with_limits(&combined, limits).unwrap();
    assert_eq!(
        decoded.encode_postcard_with_limits(limits).unwrap(),
        combined
    );
    assert!(decoded.encode_postcard().is_err());
    assert!(EmptyCollection::decode_postcard(&combined).is_err());
}

#[cfg(feature = "postcard")]
#[test]
fn postcard_encoding_shares_the_element_budget_across_fields_and_nested_lists() {
    use std::collections::BTreeMap;

    #[derive(Component, Debug, PartialEq, Schema)]
    #[schema(id = "nara.test.TwoLists", version = 1)]
    struct TwoLists {
        first: Vec<u32>,
        second: Vec<u32>,
    }

    #[derive(Debug, PartialEq, SchemaValue)]
    enum NestedLists {
        #[schema(discriminant = 1)]
        Active { items: Vec<Vec<u8>> },
    }

    #[derive(Component, Debug, PartialEq, Schema)]
    #[schema(id = "nara.test.NestedLists", version = 1)]
    struct Nested {
        state: Option<NestedLists>,
    }

    #[derive(Component, Debug, PartialEq, Schema)]
    #[schema(id = "nara.test.MapAndSet", version = 1)]
    struct MapAndSet {
        list: Vec<u8>,
        set: BTreeSet<u32>,
        map: BTreeMap<String, u32>,
    }

    fn check<T: Schema + std::fmt::Debug + PartialEq>(component: T, fits: bool) {
        let schema = T::type_schema().unwrap();
        let value = component.encode_component().unwrap();
        let native = component.encode_postcard();
        let dynamic = schema.encode_postcard_value(&value);
        if fits {
            let native = native.unwrap();
            let dynamic = dynamic.unwrap();
            assert_eq!(native, dynamic);
            assert_eq!(T::decode_postcard(&dynamic).unwrap(), component);
        } else {
            for result in [native, dynamic] {
                let Err(error) = result else {
                    panic!("encoded more than 65,536 elements")
                };
                assert!(
                    error
                        .to_string()
                        .contains("collection element budget exceeded")
                );
            }
        }
    }

    for extra in [0, 1] {
        check(
            TwoLists {
                first: vec![0; 40_000],
                second: vec![0; 25_536 + extra],
            },
            extra == 0,
        );
        check(
            Nested {
                state: Some(NestedLists::Active {
                    items: vec![vec![0; 40_000], vec![0; 25_534 + extra]],
                }),
            },
            extra == 0,
        );
        check(
            MapAndSet {
                list: vec![0; 65_531 + extra],
                set: BTreeSet::from([1, 2, 3]),
                map: BTreeMap::from([("a".into(), 4), ("b".into(), 5)]),
            },
            extra == 0,
        );
    }
}

#[cfg(feature = "postcard")]
#[test]
fn asset_product_sets_use_the_same_canonical_order_in_both_postcard_encoders() {
    use nara_core::source::AssetProductRef;

    #[derive(Component, Debug, PartialEq, Schema)]
    #[schema(id = "nara.test.ProductSet", version = 1)]
    struct ProductSet {
        products: BTreeSet<AssetProductRef>,
    }

    let first = asset_id("0193f100-bbbb-7000-8000-000000000003");
    let second = asset_id("0193f100-bbbb-7000-8000-000000000004");
    let expected = ProductSet {
        products: BTreeSet::from([
            AssetProductRef::named(second, "tangent").unwrap(),
            AssetProductRef::named(first, "mesh").unwrap(),
            AssetProductRef::primary(second),
            AssetProductRef::named(first, "material").unwrap(),
            AssetProductRef::primary(first),
        ]),
    };
    let encoded = expected.encode_component().unwrap();
    let mut authored = encoded.clone();
    let ComponentValue::Map(fields) = &mut authored else {
        unreachable!()
    };
    let ComponentValue::List(products) = fields.get_mut("products").unwrap() else {
        unreachable!()
    };
    products.reverse();

    #[cfg(feature = "serde")]
    let authored: ComponentValue = ron::from_str(&ron::to_string(&authored).unwrap()).unwrap();
    let decoded = ProductSet::decode_component((&authored).into()).unwrap();
    assert_eq!(decoded, expected);
    assert_eq!(decoded.encode_component().unwrap(), encoded);

    let native = expected.encode_postcard().unwrap();
    let mut references = Vec::new();
    let dynamic = ProductSet::type_schema()
        .unwrap()
        .encode_postcard_value_with_references(&authored, |reference| references.push(reference))
        .unwrap();
    assert_eq!(native, dynamic);
    assert_eq!(ProductSet::decode_postcard(&dynamic).unwrap(), expected);
    assert!(
        references.into_iter().eq(expected
            .products
            .iter()
            .copied()
            .map(PostcardReference::immediate_asset))
    );
}

#[cfg(feature = "postcard")]
#[test]
fn asset_product_postcard_canonicalizes_explicit_primary_but_asset_ref_preserves_it() {
    use nara_core::source::AssetProductRef;
    use nara_reflect::encode_asset_reference_value;

    #[derive(Component, Schema)]
    #[schema(id = "nara.test.ProductSelection", version = 1)]
    enum ProductSelection {
        #[schema(discriminant = 4)]
        Product(AssetProductRef),
        #[schema(discriminant = 5)]
        Locator(AssetRef),
    }

    let id = asset_id("0193f100-bbbb-7000-8000-000000000003");
    let schema = ProductSelection::type_schema().unwrap();
    for product in [
        AssetProductRef::primary(id),
        AssetProductRef::named(id, "auxiliary").unwrap(),
    ] {
        let explicit = AssetRef::Product(product);
        let value = encode_asset_reference_value(&explicit).unwrap();
        let authored = ComponentValue::map([("Product", value.clone())]);
        let native = ProductSelection::Product(product)
            .encode_postcard()
            .unwrap();
        assert_eq!(schema.encode_postcard_value(&authored).unwrap(), native);
        assert_eq!(
            ProductSelection::decode_postcard(&native)
                .unwrap()
                .encode_postcard()
                .unwrap(),
            native
        );
        let authored = ComponentValue::map([("Locator", value)]);
        let locator = ProductSelection::Locator(explicit)
            .encode_postcard()
            .unwrap();
        assert_eq!(schema.encode_postcard_value(&authored).unwrap(), locator);
        assert!(
            matches!(ProductSelection::decode_postcard(&locator).unwrap(), ProductSelection::Locator(AssetRef::Product(found)) if found == product)
        );
    }
}

#[test]
fn dynamic_map_member_default_uses_its_absolute_depth_once() {
    use nara_reflect::ComponentShapeMember;
    let mut member = ComponentShapeMember::new("leaf", ComponentValueShape::dynamic_map());
    member.default_value = Some(ComponentValue::Map(Default::default()));
    let mut shape = ComponentValueShape::record_members([member]);
    for _ in 0..20 {
        shape = ComponentValueShape::record_members([ComponentShapeMember::new("parent", shape)]);
    }
    shape.validate().unwrap();
}

#[test]
fn field_path_parser_rejects_segment_65_at_its_start() {
    use nara_reflect::{ComponentFieldPathParseError, MAX_COMPONENT_FIELD_PATH_SEGMENTS};
    let prefix = format!(
        "root{}",
        ".child".repeat(MAX_COMPONENT_FIELD_PATH_SEGMENTS - 1)
    );
    assert!(prefix.parse::<ComponentFieldPath>().is_ok());
    assert_eq!(
        format!("{prefix}#Extra").parse::<ComponentFieldPath>(),
        Err(ComponentFieldPathParseError::Syntax {
            offset: prefix.len()
        })
    );
}

#[cfg(feature = "postcard")]
#[test]
fn postcard_path_rejects_invalid_variant_names() {
    use nara_reflect::ComponentFieldPathSegment;
    let valid = ComponentFieldPathSegment::variant("Active");
    let bytes = postcard::to_allocvec(&valid).unwrap();
    assert_eq!(
        postcard::from_bytes::<ComponentFieldPathSegment>(&bytes).unwrap(),
        valid
    );
    let invalid = ComponentFieldPathSegment::variant("Bad-Tag");
    let bytes = postcard::to_allocvec(&invalid).unwrap();
    assert!(postcard::from_bytes::<ComponentFieldPathSegment>(&bytes).is_err());
}

fn root_schema(shape: ComponentValueShape) -> nara_reflect::TypeSchema {
    use nara_reflect::{
        ComponentFieldId, ComponentFieldSchema, ComponentSchemaVersion, ComponentTypeId,
    };
    nara_reflect::TypeSchema::new(
        ComponentTypeId::new("game.Fingerprint"),
        "Fingerprint",
        ComponentSchemaVersion::ONE,
    )
    .with_fields([ComponentFieldSchema::required(
        ComponentFieldId::new("value"),
        "value",
        ComponentFieldPath::empty(),
        shape,
    )])
}

#[test]
fn declared_field_paths_cannot_contain_variants() {
    let mut schema = root_schema(ComponentValueKind::U64.into());
    schema.fields[0].path = "#Active.hp".parse().unwrap();
    assert!(matches!(
        schema.validate(),
        Err(nara_reflect::ComponentRegistryError::VariantInComponentFieldPath { .. })
    ));
}

#[test]
fn signed_zero_defaults_change_schema_fingerprints() {
    for (positive, negative) in [
        (
            ComponentValue::f64(0.0).unwrap(),
            ComponentValue::f64(-0.0).unwrap(),
        ),
        (
            ComponentValue::PackedF32(vec![0.0]),
            ComponentValue::PackedF32(vec![-0.0]),
        ),
    ] {
        let mut schema = root_schema(positive.kind().into());
        schema.fields[0].default_value = Some(positive);
        let mut edited = schema.clone();
        edited.fields[0].default_value = Some(negative);
        assert_ne!(schema.schema_hash(), edited.schema_hash());
        #[cfg(feature = "postcard")]
        assert_ne!(schema.postcard_schema_hash(), edited.postcard_schema_hash());
    }
}

#[cfg(feature = "postcard")]
#[test]
fn wire_fingerprints_canonicalize_choices_sets_and_sparse_defaults() {
    use nara_reflect::ComponentShapeMember;
    let mut field_choices = root_schema(ComponentValueKind::String.into());
    field_choices.fields[0].choices = vec!["b".into(), "a".into()];
    let mut reversed = field_choices.clone();
    reversed.fields[0].choices.reverse();
    assert_eq!(
        field_choices.postcard_schema_hash(),
        reversed.postcard_schema_hash()
    );
    assert_ne!(field_choices.schema_hash(), reversed.schema_hash());

    let mut y = ComponentShapeMember::new("y", ComponentValueKind::F64);
    let y_default = ComponentValue::f64(1.0).unwrap();
    y.default_value = Some(y_default.clone());
    let mut mode = ComponentShapeMember::new("mode", ComponentValueKind::String);
    mode.choices = vec!["b".into(), "a".into()];
    mode.default_value = Some(ComponentValue::String("a".into()));
    let mut sparse = root_schema(ComponentValueShape::record_members([y, mode]));
    sparse.fields[0].default_value = Some(ComponentValue::Map(Default::default()));
    let mut full = sparse.clone();
    full.fields[0].default_value = Some(ComponentValue::map([("y", y_default)]));
    assert_eq!(sparse.postcard_schema_hash(), full.postcard_schema_hash());
    let ComponentValueShape::Record { members } = &mut full.fields[0].shape else {
        unreachable!()
    };
    members[1].choices.reverse();
    assert_eq!(sparse.postcard_schema_hash(), full.postcard_schema_hash());
    assert_ne!(sparse.schema_hash(), full.schema_hash());

    let mut set = root_schema(ComponentValueShape::set(ComponentValueKind::String.into()));
    let values = ["b", "a"].map(|value| ComponentValue::String(value.into()));
    set.fields[0].default_value = Some(ComponentValue::List(values.to_vec()));
    let mut ordered = set.clone();
    ordered.fields[0].default_value =
        Some(ComponentValue::List(values.into_iter().rev().collect()));
    assert_eq!(set.postcard_schema_hash(), ordered.postcard_schema_hash());
    assert_ne!(set.schema_hash(), ordered.schema_hash());
}

#[cfg(feature = "postcard")]
#[test]
fn wire_fingerprint_resolves_active_tombstone_variants_by_discriminant() {
    use nara_reflect::{
        ComponentEnumVariant, ComponentFieldId, ComponentMemberPath, ComponentMemberPathSegment,
    };
    let schema = |name: &str, discriminant| {
        let mut schema = root_schema(ComponentValueShape::list(ComponentValueShape::optional(
            ComponentValueShape::enum_variants([
                ComponentEnumVariant {
                    name: name.into(),
                    discriminant,
                    payload: Some(ComponentValueShape::record_members([])),
                },
                ComponentEnumVariant {
                    name: "Middle".into(),
                    discriminant: 10,
                    payload: Some(ComponentValueShape::record_members([])),
                },
            ]),
        )));
        schema.fields[0].member_tombstones = [name, "Middle"]
            .map(|name| {
                ComponentMemberPath::new([
                    ComponentMemberPathSegment::ListItem,
                    ComponentMemberPathSegment::Variant(ComponentFieldId::new(name)),
                    ComponentMemberPathSegment::Member(ComponentFieldId::new("deleted")),
                ])
            })
            .to_vec();
        schema.validate().unwrap();
        schema
    };
    let original = schema("Alpha", 12);
    let renamed = schema("Zulu", 12);
    assert_eq!(
        original.postcard_schema_hash(),
        renamed.postcard_schema_hash()
    );
    assert_ne!(original.schema_hash(), renamed.schema_hash());
    assert_ne!(
        original.postcard_schema_hash(),
        schema("Alpha", 13).postcard_schema_hash()
    );
}

#[cfg(feature = "postcard")]
#[test]
fn many_choice_fields_compile_and_validate_with_default_recursion_limit() {
    #[derive(Debug, PartialEq, Schema)]
    #[schema(id = "test.ManyChoices", version = 1)]
    struct ManyChoices {
        #[schema(choices("fast", "slow"))]
        mode0: String,
        #[schema(choices("fast", "slow"))]
        mode1: String,
        #[schema(choices("fast", "slow"))]
        mode2: String,
        #[schema(choices("fast", "slow"))]
        mode3: String,
        #[schema(choices("fast", "slow"))]
        mode4: String,
        #[schema(choices("fast", "slow"))]
        mode5: String,
        #[schema(choices("fast", "slow"))]
        mode6: String,
        #[schema(choices("fast", "slow"))]
        mode7: String,
        #[schema(choices("fast", "slow"))]
        mode8: String,
        #[schema(choices("fast", "slow"))]
        mode9: String,
        #[schema(choices("fast", "slow"))]
        mode10: String,
        #[schema(choices("fast", "slow"))]
        mode11: String,
        #[schema(choices("fast", "slow"))]
        mode12: String,
        #[schema(choices("fast", "slow"))]
        mode13: String,
        #[schema(choices("fast", "slow"))]
        mode14: String,
        #[schema(choices("fast", "slow"))]
        mode15: String,
    }
    let mut value = ManyChoices {
        mode0: "fast".into(),
        mode1: "fast".into(),
        mode2: "fast".into(),
        mode3: "fast".into(),
        mode4: "fast".into(),
        mode5: "fast".into(),
        mode6: "fast".into(),
        mode7: "fast".into(),
        mode8: "fast".into(),
        mode9: "fast".into(),
        mode10: "fast".into(),
        mode11: "fast".into(),
        mode12: "fast".into(),
        mode13: "fast".into(),
        mode14: "fast".into(),
        mode15: "fast".into(),
    };
    let mut bytes = value.encode_postcard().unwrap();
    assert_eq!(ManyChoices::decode_postcard(&bytes).unwrap(), value);
    value.mode15 = "nope".into();
    assert!(value.encode_postcard().is_err());
    *bytes.last_mut().unwrap() = b'x';
    assert!(ManyChoices::decode_postcard(&bytes).is_err());
}
