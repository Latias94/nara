use nara_reflect::{
    ComponentEnumVariant, ComponentFieldId, ComponentFieldPath, ComponentFieldSchema,
    ComponentSchema, ComponentSchemaCatalog, ComponentSchemaVersion, ComponentShapeMember,
    ComponentTypeId, ComponentValue, ComponentValueKind as Kind, ComponentValueShape as Shape,
    SchemaChangeKind as Change, SchemaDiff,
};

fn field(name: &str, shape: impl Into<Shape>) -> ComponentFieldSchema {
    ComponentFieldSchema::required(
        ComponentFieldId::new(name),
        name,
        ComponentFieldPath::from_fields([name]),
        shape,
    )
}

fn health(default: u64) -> ComponentSchema {
    ComponentSchema::new(
        ComponentTypeId::new("probe.Health"),
        "Health",
        ComponentSchemaVersion::ONE,
    )
    .with_fields([field("hp", Kind::U64).with_default_value(ComponentValue::U64(default))])
    .with_postcard_codec()
}

fn diff(old: ComponentSchema, new: ComponentSchema) -> SchemaDiff {
    SchemaDiff::between(
        &ComponentSchemaCatalog::from_components([old]).unwrap(),
        &ComponentSchemaCatalog::from_components([new]).unwrap(),
    )
}

#[test]
fn default_drift_and_version_changes_have_distinct_diagnostics() {
    let drift = diff(health(25), health(80));
    assert!(drift.has_breaking_changes());
    assert!(drift.has_same_version_default_drift());
    assert!(drift.requires_binary_recook());
    assert!(matches!(
        drift.changes(),
        [Change::SameVersionDefaultDrift {
            version: 1,
            field_path,
            old_default: Some(ComponentValue::U64(25)),
            new_default: Some(ComponentValue::U64(80)),
            postcard_hash_changed: true,
            ..
        }] if field_path == "hp"
    ));
    assert!(drift.to_string().contains("probe.Health"));
    let mut bumped = health(80);
    bumped.version = ComponentSchemaVersion(2);
    let bump = diff(health(25), bumped);
    assert!(bump.requires_source_migration());
    assert!(bump.requires_binary_recook());
    assert!(matches!(
        bump.changes(),
        [Change::VersionChanged { from: 1, to: 2, .. }]
    ));
}

#[test]
fn creation_template_changes_and_nested_defaults_keep_their_hash_semantics() {
    let initial = ComponentValue::map([("hp", ComponentValue::U64(12))]);
    let template = diff(health(25), health(25).with_authoring_initial_value(initial));
    assert!(template.has_same_version_default_drift());
    assert!(!template.requires_binary_recook());

    let nested = |value| {
        let mut member = ComponentShapeMember::new("max_hp", Kind::U64);
        member.default_value = Some(ComponentValue::U64(value));
        health(25).with_fields([field("stats", Shape::record_members([member]))])
    };
    assert!(matches!(
        diff(nested(25), nested(80)).changes(),
        [Change::SameVersionDefaultDrift { field_path, postcard_hash_changed: true, .. }]
            if field_path == "stats.max_hp"
    ));
}

#[test]
fn stable_order_and_field_changes_are_visible() {
    let old = health(25).with_fields([field("name", Kind::String), field("alive", Kind::Bool)]);
    let new = health(25).with_fields([field("name", Kind::Bool), field("armor", Kind::U64)]);
    let fields = diff(old, new);
    assert!(matches!(
        fields.changes(),
        [
            Change::FieldRemoved { field_path: removed, .. },
            Change::FieldAdded { field_path: added, .. },
            Change::FieldShapeChanged { field_path: changed, .. },
        ] if removed == "alive" && added == "armor" && changed == "name"
    ));
    let mut other = health(25);
    other.id = ComponentTypeId::new("probe.Armor");
    let mut schemas = [health(25), other];
    let added = SchemaDiff::between_schemas(&[], &schemas);
    schemas.reverse();
    assert_eq!(added, SchemaDiff::between_schemas(&[], &schemas));
    assert!(!added.has_breaking_changes());
    assert!(SchemaDiff::between_schemas(&schemas, &[]).has_breaking_changes());
    assert!(SchemaDiff::between_schemas(&schemas, &schemas).is_empty());
}

#[test]
fn enum_diff_uses_explicit_discriminants_and_descends_through_lists() {
    let variant = |name: &str, discriminant, payload| ComponentEnumVariant {
        name: name.to_owned(),
        discriminant,
        payload,
    };
    let schema = |variants| {
        health(25).with_fields([field("states", Shape::list(Shape::enum_variants(variants)))])
    };
    let old = schema([
        variant("Idle", 4, None),
        variant("Active", 8, Some(Shape::scalar(Kind::U64))),
    ]);
    let new = schema([variant("Active", 90, None), variant("Sleeping", 10, None)]);
    let changes = diff(old, new);
    assert!(matches!(
        changes.changes(),
        [
            Change::EnumVariantDiscriminantChanged { path, variant, old_index: 8, new_index: 90, .. },
            Change::EnumVariantShapeChanged { .. },
            Change::EnumVariantRemoved { .. },
            Change::EnumVariantAdded { .. },
        ] if path == "states[]" && variant == "Active"
    ));
}

#[test]
fn inspector_metadata_needs_neither_source_migration_nor_recook() {
    let mut new = health(25)
        .with_attribute("label", "Life".into())
        .with_group("Gameplay");
    new.fields[0]
        .attributes
        .insert("doc".into(), "Hit points".into());
    new.fields[0].tooltip = Some("Current health".into());
    let display = diff(health(25), new);
    assert!(display.display_only());
    assert!(!display.has_breaking_changes());
    assert!(!display.requires_source_migration());
    assert!(!display.requires_binary_recook());
    assert!(!display.has_same_version_default_drift());
}

#[test]
fn constraints_and_wire_order_are_not_display_edits() {
    let mut constrained = health(25);
    constrained.fields[0].required = false;
    assert!(matches!(
        diff(health(25), constrained).changes(),
        [Change::FieldConstraintChanged { .. }]
    ));
    let old = health(25).with_fields([field("mana", Kind::U64)]);
    let mut new = old.clone();
    new.fields.reverse();
    let changed = diff(old, new);
    assert!(!changed.display_only());
    assert!(changed.requires_binary_recook());
    assert!(changed.has_same_version_default_drift());
}

#[test]
fn enum_payload_signed_zero_drift_survives_a_simultaneous_constraint_change() {
    let schema = |zero, required| {
        let mut member = ComponentShapeMember::new("amount", Kind::F64);
        member.default_value = Some(ComponentValue::f64(zero).unwrap());
        let shape = Shape::enum_variants([ComponentEnumVariant {
            name: "Active".into(),
            discriminant: 0,
            payload: Some(Shape::record_members([member])),
        }]);
        let mut state = field("state", shape);
        state.required = required;
        health(25).with_fields([state])
    };
    let changes = diff(schema(0.0, true), schema(-0.0, false));
    assert!(changes.same_version_default_drifts().any(|change| matches!(
        change,
        Change::SameVersionDefaultDrift { field_path, postcard_hash_changed: true, .. }
            if field_path == "state#Active.amount"
    )));
}
