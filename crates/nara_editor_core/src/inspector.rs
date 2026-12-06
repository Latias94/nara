use std::collections::{BTreeMap, BTreeSet};

use nara_core::{AssetId, EntityUuid};
use nara_reflect::{
    BitmaskPatch, ComponentCapability, ComponentCodecError, ComponentFieldPath,
    ComponentFieldPathError, ComponentFieldSchema, ComponentNumericDomain, ComponentRegistryError,
    ComponentSchema, ComponentSchemaCatalog, ComponentSchemaVersion, ComponentTypeId,
    ComponentValue, ComponentValueShape, SetPatch, same_set_members,
};
use nara_scene::authoring::{SceneComponent, SceneDocument, SceneEntity, prefab::ExpandedScene};

use crate::{EditorCommand, EditorError, EditorSession, value_draft};

/// An incremental edit evaluated against each target's current authored value.
#[derive(Debug, Clone)]
pub enum InspectorPatch {
    Bitmask(BitmaskPatch),
    Set(SetPatch),
}

impl InspectorPatch {
    fn supported(shape: &ComponentValueShape) -> bool {
        matches!(
            shape,
            ComponentValueShape::Bitmask { .. } | ComponentValueShape::Set { .. }
        )
    }

    fn accepts(&self, shape: &ComponentValueShape) -> bool {
        matches!(
            (self, shape),
            (Self::Bitmask(_), ComponentValueShape::Bitmask { .. })
                | (Self::Set(_), ComponentValueShape::Set { .. })
        )
    }

    pub(crate) fn apply(
        &self,
        current: &ComponentValue,
        field: &ComponentFieldSchema,
    ) -> Result<ComponentValue, ComponentCodecError> {
        match (self, field.shape(), current) {
            (
                Self::Bitmask(patch),
                ComponentValueShape::Bitmask { bits, .. },
                ComponentValue::U64(mask),
            ) => patch.apply(*mask, *bits).map(ComponentValue::U64),
            (Self::Set(patch), ComponentValueShape::Set { .. }, _) => {
                patch.apply(current, field.shape())
            }
            _ => Err(ComponentCodecError::invalid_field(
                field.path().to_string(),
                "a value matching the patch shape",
            )),
        }
    }
}

/// Owns the engine and last successfully discovered project schemas.
#[derive(Clone, Default)]
pub struct EditorRegistry {
    catalog: ComponentSchemaCatalog,
}

impl EditorRegistry {
    pub fn new(
        engine: impl IntoIterator<Item = ComponentSchema>,
        project: ComponentSchemaCatalog,
    ) -> Result<Self, EditorRegistryError> {
        let engine = ComponentSchemaCatalog::from_components(engine)?;
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        let subsystem = nara_project::workflow::builtin_subsystem_schemas()?;
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        let subsystem = nara_render_data::builtin_render_data_schemas()?;
        let subsystem = ComponentSchemaCatalog::from_components(subsystem)?;
        let mut schemas: BTreeMap<_, _> = subsystem
            .components()
            .iter()
            .map(|schema| (schema.id().clone(), schema.clone()))
            .collect();
        for schema in engine.components().iter().chain(project.components()) {
            match schemas.get(schema.id()) {
                Some(built_in) => {
                    let compatible = built_in == schema
                        || (schema.authoring_initial_value().is_none()
                            && built_in.authoring_initial_value().is_some_and(|initial| {
                                &schema.clone().with_authoring_initial_value(initial.clone())
                                    == built_in
                            }));
                    if !compatible {
                        return Err(ComponentRegistryError::DuplicateComponentId(
                            schema.id().clone(),
                        )
                        .into());
                    }
                }
                None => {
                    schemas.insert(schema.id().clone(), schema.clone());
                }
            }
        }
        Ok(Self {
            catalog: ComponentSchemaCatalog::from_components(schemas.into_values())?,
        })
    }

    pub fn schema(&self, id: &ComponentTypeId) -> Option<&ComponentSchema> {
        find(&self.catalog, id)
    }

    pub fn schemas(&self) -> impl Iterator<Item = &ComponentSchema> {
        self.catalog.components().iter()
    }

    pub fn catalog(&self) -> &ComponentSchemaCatalog {
        &self.catalog
    }

    pub(crate) fn editable(&self, id: &ComponentTypeId) -> Result<&ComponentSchema, EditorError> {
        self.schema(id)
            .filter(|schema| schema.has_capability(ComponentCapability::Edit))
            .ok_or_else(|| EditorError::ReadOnlyComponent(id.clone()))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum EditorRegistryError {
    #[error(transparent)]
    Codec(#[from] ComponentCodecError),
    #[error(transparent)]
    Catalog(#[from] ComponentRegistryError),
}

fn find<'a>(
    catalog: &'a ComponentSchemaCatalog,
    id: &ComponentTypeId,
) -> Option<&'a ComponentSchema> {
    let components = catalog.components();
    let index = components
        .binary_search_by(|schema| schema.id().cmp(id))
        .ok()?;
    components.get(index)
}

#[derive(Debug, Clone, PartialEq)]
pub enum InspectorValue {
    Missing,
    Shared(ComponentValue),
    Mixed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PersistentSource {
    Default,
    Authored,
    /// Inherited through the immediate source of the mount in this document.
    InheritedFromPrefab {
        prefab_id: AssetId,
    },
    /// Overridden on the mount in this document, rather than inside its source.
    PrefabOverride {
        prefab_id: AssetId,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum EffectiveValue {
    AuthoredOnly,
    Animated {
        clip: AssetId,
        time_secs: f64,
    },
    LiveRuntime {
        session_epoch: u64,
        control_gen: u64,
        fixed_tick: u64,
        sample_phase_tag: u8,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AggregateState {
    Uniform,
    Mixed,
    /// At least one target has no value for the current view, including when all are missing.
    MissingOnSome,
    IncompatibleType,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InspectorAccessReason {
    MissingComponent,
    IncompatibleType,
    ComponentNotEditable,
    FieldNotEditable,
    UnsupportedDraft,
    LiveSample,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessState {
    Editable,
    ReadOnly { reason: InspectorAccessReason },
    LiveReadOnly { reason: InspectorAccessReason },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BaselineDiff {
    Unavailable,
    Unchanged,
    Changed,
}

/// Address within the inspected document. A live caller maps one chosen runtime instance back
/// to that document before supplying samples.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct InspectorFieldAddress {
    pub entity: EntityUuid,
    pub component: ComponentTypeId,
    pub path: ComponentFieldPath,
}

#[derive(Debug, Clone, PartialEq)]
pub struct InspectorFieldSample {
    pub source: EffectiveValue,
    pub value: Option<ComponentValue>,
    /// An explicit comparison baseline, such as the value at Play start. Otherwise compare
    /// against the current persistent value.
    pub baseline: Option<ComponentValue>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct InspectorTargetState {
    pub entity: EntityUuid,
    /// `None` if an absent or unreadable record cannot supply field provenance.
    pub persistent_source: Option<PersistentSource>,
    pub persistent_value: Option<ComponentValue>,
    pub effective: EffectiveValue,
    pub effective_value: Option<ComponentValue>,
    pub baseline_diff: BaselineDiff,
    pub access: AccessState,
    /// Restriction on the authored value even when the current view is a live sample.
    pub persistent_restriction: Option<InspectorAccessReason>,
}

impl InspectorTargetState {
    /// The value appropriate to this view. An unavailable sample does not masquerade as a
    /// current value by falling back to the authoring document.
    pub fn displayed_value(&self) -> Option<&ComponentValue> {
        match self.effective {
            EffectiveValue::AuthoredOnly => self.persistent_value.as_ref(),
            _ => self.effective_value.as_ref(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct InspectorFieldState {
    pub targets: Vec<InspectorTargetState>,
    pub aggregate: AggregateState,
}

#[derive(Debug, Clone)]
pub struct InspectorField {
    pub schema: ComponentFieldSchema,
    /// Authoring value summary used by the legacy Inspector.
    pub value: InspectorValue,
    /// Whether the desktop inspector can open a general value draft.
    pub editable: bool,
    pub state: InspectorFieldState,
}

impl InspectorField {
    /// Whether an incremental edit can use each target's persistent value.
    pub fn patchable(&self) -> bool {
        InspectorPatch::supported(self.schema.shape())
            && self.state.targets.iter().all(|target| {
                target.access == AccessState::Editable && target.persistent_value.is_some()
            })
    }

    /// Returns project labels for this field's declared registry and bit width.
    pub fn bitmask_labels<'a>(
        &self,
        manifest: &'a nara_project::ProjectManifest,
    ) -> Result<impl Iterator<Item = (u8, &'a str)>, nara_project::BitmaskLabelError> {
        let labels = match self.schema.shape() {
            ComponentValueShape::Bitmask {
                bits,
                registry: Some(registry),
            } => manifest.bitmask_labels(registry, *bits)?,
            _ => None,
        };
        Ok(labels.into_iter().flat_map(|labels| labels.iter()))
    }
}

#[derive(Debug, Clone)]
pub struct InspectorComponent {
    pub id: ComponentTypeId,
    pub version: ComponentSchemaVersion,
    pub fields: Vec<InspectorField>,
    /// Stored data retained even when the current catalog cannot interpret it.
    pub opaque: Option<InspectorValue>,
    incompatible_fields: Vec<InspectorField>,
}

impl InspectorComponent {
    /// Includes diagnostic field states when a record is opaque or has a different version.
    pub fn property_fields(&self) -> impl Iterator<Item = &InspectorField> {
        self.fields.iter().chain(&self.incompatible_fields)
    }
}

#[derive(Debug, Clone, Default)]
pub struct InspectorModel {
    pub targets: Vec<EntityUuid>,
    /// Components present on every selected target, as used by the legacy Inspector.
    pub components: Vec<InspectorComponent>,
    pub partial_components: Vec<InspectorComponent>,
}

impl InspectorModel {
    pub fn for_session(session: &EditorSession) -> Self {
        Self::for_session_with_samples(session, &BTreeMap::new())
    }

    pub fn for_session_with_samples(
        session: &EditorSession,
        samples: &BTreeMap<InspectorFieldAddress, InspectorFieldSample>,
    ) -> Self {
        Self::build(
            session.preview_scene(),
            session.selection().entities(),
            session.registry(),
            session
                .expanded_scene()
                .map(|expanded| (session.document().scene(), expanded)),
            samples,
        )
    }

    pub fn new(scene: &SceneDocument, requested: &[EntityUuid], registry: &EditorRegistry) -> Self {
        Self::with_samples(scene, requested, registry, &BTreeMap::new())
    }

    pub fn with_samples(
        scene: &SceneDocument,
        requested: &[EntityUuid],
        registry: &EditorRegistry,
        samples: &BTreeMap<InspectorFieldAddress, InspectorFieldSample>,
    ) -> Self {
        Self::build(scene, requested, registry, None, samples)
    }

    pub fn all_components(&self) -> impl Iterator<Item = &InspectorComponent> {
        self.components.iter().chain(&self.partial_components)
    }

    /// Creates one edit for all selected targets, including mixed values.
    pub fn patch_field(
        &self,
        component: &ComponentTypeId,
        path: &ComponentFieldPath,
        patch: InspectorPatch,
    ) -> Result<EditorCommand, EditorError> {
        let field = self
            .components
            .iter()
            .find(|entry| &entry.id == component)
            .and_then(|entry| {
                entry
                    .fields
                    .iter()
                    .find(|field| field.schema.path() == path)
            })
            .filter(|field| field.patchable())
            .ok_or_else(|| EditorError::ReadOnlyField(path.clone()))?;
        if !patch.accepts(field.schema.shape()) {
            return Err(ComponentCodecError::invalid_field(
                path.to_string(),
                "a field matching the patch shape",
            )
            .into());
        }
        Ok(EditorCommand::PatchField {
            entities: self.targets.clone(),
            component: component.clone(),
            path: path.clone(),
            patch,
        })
    }

    fn build(
        scene: &SceneDocument,
        requested: &[EntityUuid],
        registry: &EditorRegistry,
        expansion: Option<(&SceneDocument, &ExpandedScene)>,
        samples: &BTreeMap<InspectorFieldAddress, InspectorFieldSample>,
    ) -> Self {
        let rows: Vec<_> = requested
            .iter()
            .filter_map(|id| scene.entities.iter().find(|row| row.id == *id))
            .collect();
        let mut mounts = BTreeMap::new();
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
            .map(|row| InspectorTarget {
                row,
                authored: match expansion {
                    Some((authored, _)) => authored_row(authored, row.id),
                    None => Some(row),
                },
                prefab: expansion.and_then(|(_, expanded)| {
                    let origin = expanded.provenance.get(&row.id)?;
                    let mount = mounts.get(&origin.instance)?.as_ref()?;
                    Some(TargetPrefab {
                        asset: mount.asset,
                        overrides: mount.paths.get(origin.child_path.as_slice()),
                    })
                }),
            })
            .collect();
        let mut model = Self {
            targets: selected.iter().map(|target| target.row.id).collect(),
            ..Self::default()
        };
        let mut ids: BTreeSet<_> = selected
            .iter()
            .flat_map(|target| target.row.components.keys())
            .collect();
        let selected_ids: BTreeSet<_> = model.targets.iter().copied().collect();
        ids.extend(samples.iter().filter_map(|(address, sample)| {
            (selected_ids.contains(&address.entity)
                && matches!(sample.source, EffectiveValue::LiveRuntime { .. }))
            .then_some(&address.component)
        }));
        for id in ids {
            let records: Vec<_> = selected
                .iter()
                .map(|target| target.row.components.get(id))
                .collect();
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
            if records.iter().all(Option::is_some) {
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
    fn new(
        mount: EntityUuid,
        authored: &SceneDocument,
        expanded: &ExpandedScene,
        registry: &EditorRegistry,
    ) -> Option<Self> {
        let instance = authored_row(authored, mount)?.prefab.as_ref()?;
        let mut paths = BTreeMap::<_, ComponentOverrides>::new();
        for address in instance.overrides.keys() {
            if let Ok(path) = expanded.parse_override(mount, address, registry.catalog()) {
                paths
                    .entry(path.child_path().to_vec())
                    .or_default()
                    .entry(path.component().clone())
                    .or_default()
                    .push(path.field().clone());
            }
        }
        Some(Self {
            asset: instance.asset,
            paths,
        })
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

fn authored_row(scene: &SceneDocument, entity: EntityUuid) -> Option<&SceneEntity> {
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
        let raw_values: Vec<_> = records
            .iter()
            .map(|record| match record {
                Some(SceneComponent::Unknown(unknown)) => {
                    Some(ComponentValue::String(unknown.raw.as_ron().to_owned()))
                }
                _ => None,
            })
            .collect();
        summarize(raw_values.iter().map(Option::as_ref))
    });
    let fields = schema.map_or_else(Vec::new, |schema| {
        schema
            .fields()
            .iter()
            .filter(|field| field.has_capability(ComponentCapability::Inspect))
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
    let schema_access = if !schema.has_capability(ComponentCapability::Edit) {
        Some(InspectorAccessReason::ComponentNotEditable)
    } else if !field.has_capability(ComponentCapability::Edit) {
        Some(InspectorAccessReason::FieldNotEditable)
    } else if !value_draft::supported(field.shape()) && !InspectorPatch::supported(field.shape()) {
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
        ),
        editable: value_draft::supported(field.shape())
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
                    .is_some_and(|default| same_compact_value(field.shape(), default, value))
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
        let (persistent_value, record_access) =
            match read_field(record, schema.version(), field.path()) {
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

fn same_compact_value(
    shape: &ComponentValueShape,
    left: &ComponentValue,
    right: &ComponentValue,
) -> bool {
    use ComponentValue as Value;
    use ComponentValueShape as Shape;
    left == right
        || match (shape, left, right) {
            (Shape::Optional { value }, _, _) => same_compact_value(value, left, right),
            (
                Shape::Scalar {
                    numeric_domain: Some(ComponentNumericDomain::F32),
                    ..
                },
                Value::F64(left),
                Value::F64(right),
            ) => left.get() as f32 == right.get() as f32,
            (Shape::Record { members }, Value::Map(left), Value::Map(right)) => {
                members.iter().all(|member| {
                    match (left.get(&member.name), right.get(&member.name)) {
                        (Some(left), Some(right)) => same_compact_value(&member.shape, left, right),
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
                            .is_some_and(|right| same_compact_value(value, left, right))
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
                        .all(|(left, right)| same_compact_value(item, left, right))
            }
            _ => false,
        }
}

fn read_field(
    record: Option<&SceneComponent>,
    version: ComponentSchemaVersion,
    path: &ComponentFieldPath,
) -> Result<Option<ComponentValue>, InspectorAccessReason> {
    let record = record.ok_or(InspectorAccessReason::MissingComponent)?;
    let value = record
        .value()
        .filter(|_| record.version() == version)
        .ok_or(InspectorAccessReason::IncompatibleType)?;
    match value.read_path(path) {
        Ok(value) => Ok(Some(value)),
        Err(
            ComponentFieldPathError::MissingField { .. }
            | ComponentFieldPathError::IndexOutOfBounds { .. },
        ) => Ok(None),
        Err(_) => Err(InspectorAccessReason::IncompatibleType),
    }
}

fn same_field_value(
    shape: &ComponentValueShape,
    left: Option<&ComponentValue>,
    right: Option<&ComponentValue>,
) -> bool {
    match (shape, left, right) {
        (ComponentValueShape::Set { item }, Some(left), Some(right)) => {
            same_set_members(item, left, right)
        }
        _ => left == right,
    }
}

fn summarize<'a>(values: impl Iterator<Item = Option<&'a ComponentValue>>) -> InspectorValue {
    summarize_by(values, |left, right| left == right)
}

fn summarize_by<'a>(
    mut values: impl Iterator<Item = Option<&'a ComponentValue>>,
    same: impl Fn(Option<&'a ComponentValue>, Option<&'a ComponentValue>) -> bool,
) -> InspectorValue {
    let first = values.next().flatten();
    if values.any(|value| !same(value, first)) {
        InspectorValue::Mixed
    } else if let Some(value) = first {
        InspectorValue::Shared(value.clone())
    } else {
        InspectorValue::Missing
    }
}

#[cfg(test)]
mod tests {
    use nara_core::{DocumentId, vfs::AssetPath};
    use nara_reflect::{ComponentFieldId, ComponentValueKind};
    use nara_scene::authoring::{PrefabInstance, RawRon, SceneAsset, UnknownComponent};

    use super::*;
    use crate::EditorDocument;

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
        let registry =
            EditorRegistry::new([Tags::type_schema().unwrap()], Default::default()).unwrap();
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
            SceneAsset {
                id: prefab_id,
                hint: AssetPath::new("tagged.prefab.ron").unwrap(),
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
            SceneAsset {
                id: prefab_id,
                hint: AssetPath::new("vitals.prefab.ron").unwrap(),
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
}
