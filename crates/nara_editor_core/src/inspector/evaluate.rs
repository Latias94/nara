use super::*;
use crate::value_draft;
use nara_reflect::{ComponentCapability, same_set_members};
use nara_scene::authoring::prefab::{ExpandedScene, PrefabOverridePath};

impl InspectorModel {
    pub(super) fn build(
        scene: &SceneDocument,
        requested: &[EntityUuid],
        registry: &EditorRegistry,
        expansion: Option<(&SceneDocument, &ExpandedScene)>,
        samples: &BTreeMap<InspectorFieldAddress, InspectorFieldSample>,
        sorted: bool,
    ) -> Self {
        // Sessions guarantee UUID order. Standalone documents can arrive in author order.
        let entity_index = (!sorted).then(|| {
            scene
                .entities
                .iter()
                .map(|row| (row.id, row))
                .collect::<std::collections::HashMap<_, _>>()
        });
        let lookup = |id| match &entity_index {
            Some(rows) => rows.get(&id).copied(),
            None => authored_row(scene, id),
        };
        let rows: Vec<_> = crate::models::unique_entities(requested.iter().copied())
            .filter_map(lookup)
            .collect();
        let mut mounts = BTreeMap::new();
        let variant_root = expansion.and_then(|(authored, expanded)| {
            authored.variant.as_ref()?;
            expanded
                .document
                .entities
                .iter()
                .find(|r| r.parent.is_none())
                .map(|r| r.id)
        });
        let variant_overrides =
            expansion.and_then(|(authored, _)| MountOverrides::from_variant(authored, registry));
        if let Some((authored, expanded)) = expansion {
            for row in &rows {
                if let Some(origin) = expanded.provenance.get(&row.id) {
                    mounts.entry(origin.instance).or_insert_with(|| {
                        MountOverrides::new(origin.instance, authored, expanded, registry)
                    });
                }
            }
        }
        let selected: Vec<_> = rows
            .into_iter()
            .map(|row| {
                let added_child = expansion.and_then(|(authored, _)| {
                    authored
                        .variant
                        .as_ref()?
                        .added_children
                        .iter()
                        .find(|r| r.id == row.id)
                });
                let authored = match expansion {
                    Some((authored, _)) => authored_row(authored, row.id).or(added_child),
                    None => Some(row),
                };
                let prefab = expansion.and_then(|(_, expanded)| {
                    if added_child.is_some_and(|child| child.prefab.is_none()) {
                        return None;
                    }
                    // An added mount takes precedence over inherited variant overrides.
                    if let Some(origin) = expanded.provenance.get(&row.id)
                        && let Some(Some(mount)) = mounts.get(&origin.instance)
                    {
                        return Some(mount.target(&origin.child_path));
                    }
                    let variant = variant_overrides.as_ref()?;
                    let path =
                        crate::document::variant_relative_path(expanded, variant_root?, row.id);
                    Some(variant.target(&path))
                });
                InspectorTarget {
                    row,
                    authored,
                    prefab,
                }
            })
            .collect();
        let mut model = Self {
            targets: selected.iter().map(|target| target.row.id).collect(),
            ..Self::default()
        };
        // Index records once in selection order. Counts classify the intersection even for
        // sparse selections. Only the component currently being inspected needs a dense row.
        let mut by_component = std::collections::HashMap::new();
        for (index, target) in selected.iter().enumerate() {
            model
                .cook_diagnostics
                .extend(CookDiagnostic::for_entity(target.row, registry, |id| {
                    lookup(*id).is_some()
                }));
            for (id, record) in &target.row.components {
                by_component
                    .entry(id)
                    .or_insert_with(Vec::new)
                    .push((index, record));
            }
        }
        if !samples.is_empty() {
            // Field addresses sort by entity first. Seek to each requested entity so
            // unrelated runtime samples never enter the intersection.
            for &entity in &model.targets {
                let start = InspectorFieldAddress {
                    entity,
                    component: ComponentTypeId::new(""),
                    path: Default::default(),
                };
                for (address, sample) in samples
                    .range(start..)
                    .take_while(|(a, _)| a.entity == entity)
                {
                    if matches!(sample.source, EffectiveValue::LiveRuntime { .. }) {
                        by_component.entry(&address.component).or_default();
                    }
                }
            }
        }
        let mut groups: Vec<_> = by_component.into_iter().collect();
        groups.sort_unstable_by_key(|(id, _)| *id);
        let mut records = vec![None; selected.len()];
        for (id, group) in groups {
            let common = group.len() == selected.len();
            if !common {
                records.fill(None);
            }
            for (index, record) in group {
                records[index] = Some(record);
            }
            let schema = registry
                .schema(id)
                .filter(|schema| schema.has_capability(ComponentCapability::Inspect));
            let Some(version) = records
                .iter()
                .flatten()
                .next()
                .map(|record| record.version())
                .or_else(|| schema.map(ComponentSchema::version))
            else {
                continue;
            };
            let component = inspect_component(id, version, &selected, &records, schema, samples);
            if common {
                model.components.push(component);
            } else {
                model.partial_components.push(component);
            }
        }
        model
    }
}

struct InspectorTarget<'a> {
    row: &'a SceneEntity,
    authored: Option<&'a SceneEntity>,
    prefab: Option<TargetPrefab<'a>>,
}

type ComponentOverrides = BTreeMap<ComponentTypeId, Vec<ComponentFieldPath>>;

struct TargetPrefab<'a> {
    asset: AssetId,
    overrides: Option<&'a ComponentOverrides>,
}

struct MountOverrides {
    asset: AssetId,
    paths: BTreeMap<Vec<EntityUuid>, ComponentOverrides>,
}

impl MountOverrides {
    fn target(&self, path: &[EntityUuid]) -> TargetPrefab<'_> {
        TargetPrefab {
            asset: self.asset,
            overrides: self.paths.get(path),
        }
    }

    fn new(
        mount: EntityUuid,
        authored: &SceneDocument,
        expanded: &ExpandedScene,
        registry: &EditorRegistry,
    ) -> Option<Self> {
        let instance = crate::document::authored_mount(authored, mount)?;
        Some(Self::index(
            instance.asset,
            instance
                .overrides
                .keys()
                .chain(instance.keyed_list_patches.keys()),
            |address| {
                expanded
                    .parse_override(mount, address, registry.catalog())
                    .ok()
            },
        ))
    }

    fn from_variant(authored: &SceneDocument, registry: &EditorRegistry) -> Option<Self> {
        let variant = authored.variant.as_ref()?;
        Some(Self::index(
            variant.base_prefab,
            variant
                .overrides
                .keys()
                .chain(variant.keyed_list_patches.keys()),
            |address| PrefabOverridePath::parse(address, registry.catalog()).ok(),
        ))
    }

    fn index<'a>(
        asset: AssetId,
        addresses: impl Iterator<Item = &'a String>,
        parse: impl Fn(&str) -> Option<PrefabOverridePath>,
    ) -> Self {
        let mut paths = BTreeMap::<_, ComponentOverrides>::new();
        for path in addresses.filter_map(|address| parse(address)) {
            paths
                .entry(path.child_path().to_vec())
                .or_default()
                .entry(path.component().clone())
                .or_default()
                .push(path.field().clone());
        }
        Self { asset, paths }
    }
}

impl TargetPrefab<'_> {
    fn overrides_field(&self, component: &ComponentTypeId, path: &ComponentFieldPath) -> bool {
        let segments = path.segments();
        self.overrides
            .and_then(|overrides| overrides.get(component))
            .is_some_and(|paths| {
                paths.iter().any(|path| {
                    let override_segments = path.segments();
                    segments.starts_with(override_segments)
                        || override_segments.starts_with(segments)
                })
            })
    }
}

pub(super) fn authored_row(scene: &SceneDocument, entity: EntityUuid) -> Option<&SceneEntity> {
    let index = scene
        .entities
        .binary_search_by_key(&entity, |row| row.id)
        .ok()?;
    scene.entities.get(index)
}

fn inspect_component(
    id: &ComponentTypeId,
    version: ComponentSchemaVersion,
    selected: &[InspectorTarget<'_>],
    records: &[Option<&SceneComponent>],
    schema: Option<&ComponentSchema>,
    samples: &BTreeMap<InspectorFieldAddress, InspectorFieldSample>,
) -> InspectorComponent {
    let opaque = schema.is_none_or(|schema| {
        records
            .iter()
            .flatten()
            .any(|record| record.version() != schema.version() || record.value().is_none())
    });
    let stored = opaque.then(|| {
        summarize_by(
            records.iter().map(|record| match record {
                Some(SceneComponent::Unknown(unknown)) => Some(unknown.raw.as_ron()),
                _ => None,
            }),
            |left, right| left == right,
            |raw| ComponentValue::String(raw.to_owned()),
        )
    });
    let fields = schema.map_or_else(Vec::new, |schema| {
        schema
            .fields()
            .iter()
            .filter(|field| field.has_capability(ComponentCapability::Inspect))
            .filter(|field| {
                opaque
                    || !crate::collider::is_collider(id)
                    || if crate::collider::mesh_slot(id, field.path()) {
                        crate::ColliderProduct::common(records.iter().flatten().map(|r| r.value()))
                            .is_some()
                    } else {
                        records
                            .iter()
                            .flatten()
                            .filter_map(|r| r.value())
                            .all(|value| crate::collider::applicable(id, value, field.path()))
                    }
            })
            .map(|field| inspect_field(schema, field, selected, records, samples))
            .collect()
    });
    let (fields, incompatible_fields) = if opaque {
        (Vec::new(), fields)
    } else {
        (fields, Vec::new())
    };
    InspectorComponent {
        id: id.clone(),
        version,
        fields,
        opaque: stored,
        incompatible_fields,
    }
}

fn inspect_field(
    schema: &ComponentSchema,
    field: &ComponentFieldSchema,
    selected: &[InspectorTarget<'_>],
    records: &[Option<&SceneComponent>],
    samples: &BTreeMap<InspectorFieldAddress, InspectorFieldSample>,
) -> InspectorField {
    let draft_supported = value_draft::supported(field.shape());
    let schema_access = if !schema.has_capability(ComponentCapability::Edit) {
        Some(InspectorAccessReason::ComponentNotEditable)
    } else if !field.has_capability(ComponentCapability::Edit) {
        Some(InspectorAccessReason::FieldNotEditable)
    } else if !draft_supported && PatchShape::of(field.shape()).is_none() {
        Some(InspectorAccessReason::UnsupportedDraft)
    } else {
        None
    };
    let mut incompatible = false;
    let targets: Vec<_> = selected
        .iter()
        .zip(records)
        .map(|(target, record)| {
            let sample = if samples.is_empty() {
                None
            } else {
                samples.get(&InspectorFieldAddress {
                    entity: target.row.id,
                    component: schema.id().clone(),
                    path: field.path().clone(),
                })
            };
            let (state, type_mismatch) =
                target.field(schema, field, *record, sample, schema_access);
            incompatible |= type_mismatch;
            state
        })
        .collect();
    let aggregate = if incompatible {
        AggregateState::IncompatibleType
    } else if targets
        .iter()
        .any(|target| target.displayed_value().is_none())
    {
        AggregateState::MissingOnSome
    } else if targets.windows(2).any(|pair| {
        !same_field_value(
            field.shape(),
            pair[0].displayed_value(),
            pair[1].displayed_value(),
        )
    }) {
        AggregateState::Mixed
    } else {
        AggregateState::Uniform
    };
    InspectorField {
        schema: field.clone(),
        value: summarize_by(
            targets
                .iter()
                .map(|target| target.persistent_value.as_ref()),
            |left, right| same_field_value(field.shape(), left, right),
            ComponentValue::clone,
        ),
        editable: draft_supported
            && targets
                .iter()
                .all(|target| target.access == AccessState::Editable),
        state: InspectorFieldState { targets, aggregate },
    }
}

impl InspectorTarget<'_> {
    fn persistent_source(
        &self,
        component: &ComponentTypeId,
        field: &ComponentFieldSchema,
        value: Option<&ComponentValue>,
    ) -> Option<PersistentSource> {
        let value = value?;
        let path = field.path();
        if let Some(prefab) = &self.prefab
            && prefab.overrides_field(component, path)
        {
            return Some(PersistentSource::PrefabOverride {
                prefab_id: prefab.asset,
            });
        }
        let local = self.authored.and_then(|row| {
            row.components
                .get(component)
                .or_else(|| row.prefab.as_ref()?.added_components.get(component))
        });
        if let Some(local) = local {
            local.value()?;
            return Some(
                if field
                    .default_value()
                    .is_some_and(|default| same_schema_value(field.shape(), default, value))
                {
                    PersistentSource::Default
                } else {
                    PersistentSource::Authored
                },
            );
        }
        self.prefab
            .as_ref()
            .map(|prefab| PersistentSource::InheritedFromPrefab {
                prefab_id: prefab.asset,
            })
    }

    fn field(
        &self,
        schema: &ComponentSchema,
        field: &ComponentFieldSchema,
        record: Option<&SceneComponent>,
        sample: Option<&InspectorFieldSample>,
        schema_access: Option<InspectorAccessReason>,
    ) -> (InspectorTargetState, bool) {
        let (persistent_value, record_access) = match read_field(record, schema, field.path()) {
            Ok(stored) => (stored.or_else(|| field.default_value().cloned()), None),
            Err(reason) => (None, Some(reason)),
        };
        let persistent_source =
            self.persistent_source(schema.id(), field, persistent_value.as_ref());
        let sample = sample.filter(|sample| !matches!(sample.source, EffectiveValue::AuthoredOnly));
        let effective = sample.map_or(EffectiveValue::AuthoredOnly, |sample| sample.source);
        let effective_value = sample.and_then(|sample| sample.value.as_ref());
        let baseline = sample
            .and_then(|sample| sample.baseline.as_ref())
            .or(persistent_value.as_ref());
        let persistent_mismatch = record_access == Some(InspectorAccessReason::IncompatibleType)
            || persistent_value
                .as_ref()
                .is_some_and(|value| !field.shape().accepts_value(value));
        let effective_mismatch =
            effective_value.is_some_and(|value| !field.shape().accepts_value(value));
        let baseline_diff = match (effective_value, baseline) {
            (Some(value), Some(baseline))
                if !effective_mismatch && field.shape().accepts_value(baseline) =>
            {
                if same_field_value(field.shape(), Some(value), Some(baseline)) {
                    BaselineDiff::Unchanged
                } else {
                    BaselineDiff::Changed
                }
            }
            _ => BaselineDiff::Unavailable,
        };
        let persistent_restriction = if persistent_mismatch {
            Some(InspectorAccessReason::IncompatibleType)
        } else {
            record_access.or(schema_access)
        };
        let access = if matches!(effective, EffectiveValue::LiveRuntime { .. }) {
            AccessState::LiveReadOnly {
                reason: InspectorAccessReason::LiveSample,
            }
        } else if let Some(reason) = persistent_restriction {
            AccessState::ReadOnly { reason }
        } else {
            AccessState::Editable
        };
        (
            InspectorTargetState {
                entity: self.row.id,
                persistent_source,
                persistent_value,
                effective,
                effective_value: effective_value.cloned(),
                baseline_diff,
                access,
                persistent_restriction,
            },
            persistent_mismatch || effective_mismatch,
        )
    }
}

fn same_schema_value(
    shape: &ComponentValueShape,
    left: &ComponentValue,
    right: &ComponentValue,
) -> bool {
    use ComponentValue as Value;
    use ComponentValueShape as Shape;
    left == right
        || match (shape, left, right) {
            (Shape::Optional { value }, _, _) => same_schema_value(value, left, right),
            (Shape::Set { item }, _, _) => same_set_members(item, left, right),
            (
                Shape::Scalar {
                    numeric_domain: Some(ComponentNumericDomain::F32),
                    ..
                },
                Value::F64(left),
                Value::F64(right),
            ) => left.get() as f32 == right.get() as f32,
            (Shape::Enum { variants }, Value::Map(left), Value::Map(right))
                if left.len() == 1 && right.len() == 1 =>
            {
                let (name, payload) = left.first_key_value().unwrap();
                variants
                    .iter()
                    .find(|variant| &variant.name == name)
                    .and_then(|variant| variant.payload.as_ref())
                    .zip(right.get(name))
                    .is_some_and(|(shape, other)| same_schema_value(shape, payload, other))
            }
            (Shape::Record { members }, Value::Map(left), Value::Map(right)) => {
                left.len() == right.len()
                    && members.iter().all(|member| {
                        match (left.get(&member.name), right.get(&member.name)) {
                            (Some(left), Some(right)) => {
                                same_schema_value(&member.shape, left, right)
                            }
                            (None, None) => true,
                            _ => false,
                        }
                    })
            }
            (Shape::Map { value }, Value::Map(left), Value::Map(right)) => {
                left.len() == right.len()
                    && left.iter().all(|(key, left)| {
                        right
                            .get(key)
                            .is_some_and(|right| same_schema_value(value, left, right))
                    })
            }
            (
                Shape::List { item } | Shape::KeyedList { item, .. },
                Value::List(left),
                Value::List(right),
            ) => {
                left.len() == right.len()
                    && left
                        .iter()
                        .zip(right)
                        .all(|(left, right)| same_schema_value(item, left, right))
            }
            _ => false,
        }
}

fn read_field(
    record: Option<&SceneComponent>,
    schema: &ComponentSchema,
    path: &ComponentFieldPath,
) -> Result<Option<ComponentValue>, InspectorAccessReason> {
    let record = record.ok_or(InspectorAccessReason::MissingComponent)?;
    let value = record
        .value()
        .filter(|_| record.version() == schema.version())
        .ok_or(InspectorAccessReason::IncompatibleType)?;
    match value.read_path_with_schema(path, schema) {
        Ok(value) => Ok(Some(value)),
        Err(
            ComponentFieldPathError::MissingField { .. }
            | ComponentFieldPathError::IndexOutOfBounds { .. }
            | ComponentFieldPathError::KeyNotFound { .. },
        ) => Ok(None),
        Err(_) => Err(InspectorAccessReason::IncompatibleType),
    }
}

fn same_field_value(
    shape: &ComponentValueShape,
    left: Option<&ComponentValue>,
    right: Option<&ComponentValue>,
) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => same_schema_value(shape, left, right),
        (None, None) => true,
        _ => false,
    }
}

fn summarize_by<'a, T: ?Sized + 'a>(
    mut values: impl Iterator<Item = Option<&'a T>>,
    same: impl Fn(Option<&'a T>, Option<&'a T>) -> bool,
    to_value: impl FnOnce(&'a T) -> ComponentValue,
) -> InspectorValue {
    let first = values.next().flatten();
    if values.any(|value| !same(value, first)) {
        InspectorValue::Mixed
    } else if let Some(value) = first {
        InspectorValue::Shared(to_value(value))
    } else {
        InspectorValue::Missing
    }
}

#[test]
fn reordered_set_matches_both_default_and_sample_baseline() {
    let shape = ComponentValueShape::Set {
        item: Box::new(ComponentValueShape::scalar(
            nara_reflect::ComponentValueKind::I64,
        )),
    };
    let left = ComponentValue::List(vec![ComponentValue::I64(1), ComponentValue::I64(2)]);
    let right = ComponentValue::List(vec![ComponentValue::I64(2), ComponentValue::I64(1)]);
    assert!(same_schema_value(&shape, &left, &right));
    assert!(same_field_value(&shape, Some(&left), Some(&right)));
    let optional = ComponentValueShape::optional(shape.clone());
    assert!(same_field_value(&optional, Some(&left), Some(&right)));
    let tagged = ComponentValueShape::Enum {
        variants: vec![nara_reflect::ComponentEnumVariant {
            name: "Members".into(),
            discriminant: 0,
            payload: Some(shape),
        }],
    };
    let wrap = |value| ComponentValue::map([("Members", value)]);
    assert!(same_field_value(
        &tagged,
        Some(&wrap(left.clone())),
        Some(&wrap(right.clone()))
    ));
    let ordered = ComponentValueShape::list(nara_reflect::ComponentValueKind::I64.into());
    assert!(!same_field_value(&ordered, Some(&left), Some(&right)));
}
