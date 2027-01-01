use std::{collections::BTreeMap, sync::Arc};

use nara_core::{AssetId, EntityUuid};
use nara_reflect::{
    BitmaskPatch, ComponentCapability, ComponentCodecError, ComponentFieldPath,
    ComponentFieldPathError, ComponentFieldPathSegment, ComponentFieldSchema,
    ComponentNumericDomain, ComponentPropertyKey, ComponentRegistryError, ComponentSchema,
    ComponentSchemaCatalog, ComponentSchemaVersion, ComponentTypeId, ComponentValue,
    ComponentValueShape, KeyedListPatch, SetPatch, same_set_members,
};
use nara_scene::authoring::{
    SceneComponent, SceneDocument, SceneEntity,
    prefab::{ExpandedScene, PrefabOverridePath},
};

use crate::{
    EditorCommand, EditorError, EditorSession,
    value_draft::{self, unwrap_optional_shape},
};

/// An incremental edit evaluated against each target's current authored value.
#[derive(Debug, Clone)]
pub enum InspectorPatch {
    Bitmask(BitmaskPatch),
    Set(SetPatch),
    KeyedList(KeyedListPatch),
    ReplaceArray(ComponentValue),
}

enum PatchShape<'a> {
    Bitmask(u8),
    Set(&'a ComponentValueShape),
    KeyedList(&'a ComponentValueShape),
    Array(&'a ComponentValueShape),
}

impl<'a> PatchShape<'a> {
    fn of(shape: &'a ComponentValueShape) -> Option<Self> {
        use ComponentValueShape as Shape;
        match shape {
            Shape::Bitmask { bits, .. } => Some(Self::Bitmask(*bits)),
            Shape::Set { .. } => Some(Self::Set(shape)),
            _ if value_draft::array_text(shape) => Some(Self::Array(shape)),
            _ => match unwrap_optional_shape(shape) {
                inner @ Shape::KeyedList { .. } => Some(Self::KeyedList(inner)),
                _ => None,
            },
        }
    }

    fn accepts(self, patch: &InspectorPatch) -> bool {
        match (self, patch) {
            (Self::Bitmask(_), InspectorPatch::Bitmask(_))
            | (Self::Set(_), InspectorPatch::Set(_))
            | (Self::KeyedList(_), InspectorPatch::KeyedList(_)) => true,
            (Self::Array(shape), InspectorPatch::ReplaceArray(value)) => shape.accepts_value(value),
            _ => false,
        }
    }
}

impl InspectorPatch {
    /// Evaluates the patch against a current value under the field's schema.
    pub fn apply(
        &self,
        current: &ComponentValue,
        field: &ComponentFieldSchema,
    ) -> Result<ComponentValue, ComponentCodecError> {
        match (self, PatchShape::of(field.shape()), current) {
            (Self::ReplaceArray(v), Some(PatchShape::Array(shape)), _) => {
                shape.validate_value(v)?;
                Ok(v.clone())
            }
            (Self::Bitmask(patch), Some(PatchShape::Bitmask(bits)), ComponentValue::U64(mask)) => {
                patch.apply(*mask, bits).map(ComponentValue::U64)
            }
            (Self::Set(patch), Some(PatchShape::Set(shape)), _) => patch.apply(current, shape),
            (Self::KeyedList(patch), Some(PatchShape::KeyedList(shape)), _) => {
                patch.validate_and_apply(current, shape).map_err(|error| {
                    ComponentCodecError::invalid_field(field.path().to_string(), error.to_string())
                })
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
    catalog: Arc<ComponentSchemaCatalog>,
    drafts: Arc<ComponentSchemaCatalog>,
}

impl EditorRegistry {
    pub fn new(
        engine: impl IntoIterator<Item = ComponentSchema>,
        project: ComponentSchemaCatalog,
    ) -> Result<Self, EditorRegistryError> {
        let engine = ComponentSchemaCatalog::from_components(engine)?;
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        let subsystem = nara_cook::schema::builtin_subsystem_schemas()?;
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        let subsystem = {
            let mut schemas = nara_render_data::builtin_render_data_schemas()?;
            schemas.extend(nara_render_data_3d::builtin_render_data_3d_schemas()?);
            schemas
        };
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
        let catalog = Arc::new(ComponentSchemaCatalog::from_components(
            schemas.into_values(),
        )?);
        let drafts = crate::collider::draft_catalog(&catalog)?
            .map_or_else(|| Arc::clone(&catalog), Arc::new);
        Ok(Self { catalog, drafts })
    }

    /// Only field editing and prefab preview may see incomplete geometry.
    pub(crate) fn draft_catalog(&self) -> &ComponentSchemaCatalog {
        &self.drafts
    }

    pub fn schema(&self, id: &ComponentTypeId) -> Option<&ComponentSchema> {
        self.catalog.get(id.as_str())
    }

    pub fn schemas(&self) -> impl Iterator<Item = &ComponentSchema> {
        self.catalog.components().iter()
    }

    pub fn catalog(&self) -> &ComponentSchemaCatalog {
        &self.catalog
    }

    /// Returns the schema for a component that admits scene authoring edits.
    pub fn editable(&self, id: &ComponentTypeId) -> Result<&ComponentSchema, EditorError> {
        editable_schema(&self.catalog, id)
    }

    pub(crate) fn editable_draft(
        &self,
        id: &ComponentTypeId,
    ) -> Result<&ComponentSchema, EditorError> {
        editable_schema(&self.drafts, id)
    }
}

fn editable_schema<'a>(
    catalog: &'a ComponentSchemaCatalog,
    id: &ComponentTypeId,
) -> Result<&'a ComponentSchema, EditorError> {
    catalog
        .get(id.as_str())
        .filter(|schema| schema.has_capability(ComponentCapability::Edit))
        .ok_or_else(|| EditorError::ReadOnlyComponent(id.clone()))
}

#[derive(Debug, thiserror::Error)]
pub enum EditorRegistryError {
    #[error(transparent)]
    Codec(#[from] ComponentCodecError),
    #[error(transparent)]
    Catalog(#[from] ComponentRegistryError),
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
    /// Aggregated authoring value summary across the inspected targets.
    pub value: InspectorValue,
    /// Whether the desktop inspector can open a general value draft.
    pub editable: bool,
    pub state: InspectorFieldState,
}

impl InspectorField {
    /// Whether an incremental edit can use each target's persistent value.
    pub fn patchable(&self) -> bool {
        self.patch_shape().is_some()
    }

    fn patch_shape(&self) -> Option<PatchShape<'_>> {
        PatchShape::of(self.schema.shape()).filter(|_| {
            self.state.targets.iter().all(|target| {
                target.access == AccessState::Editable && target.persistent_value.is_some()
            })
        })
    }

    /// Returns project labels for this field's declared registry and bit width.
    pub fn bitmask_labels<'a>(
        &self,
        manifest: &'a nara_manifest::ProjectManifest,
    ) -> Result<impl Iterator<Item = (u8, &'a str)>, nara_manifest::BitmaskLabelError> {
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CookDiagnostic {
    pub entity: EntityUuid,
    pub name: String,
    pub component: ComponentTypeId,
    pub message: String,
}

impl CookDiagnostic {
    pub(crate) fn for_entity(
        row: &SceneEntity,
        registry: &EditorRegistry,
        exists: impl Fn(&EntityUuid) -> bool,
    ) -> Vec<Self> {
        fn missing(
            value: &ComponentValue,
            exists: &impl Fn(&EntityUuid) -> bool,
        ) -> Option<EntityUuid> {
            match value {
                ComponentValue::EntityReference(id) if !exists(id) => Some(*id),
                ComponentValue::List(values) => values.iter().find_map(|v| missing(v, exists)),
                ComponentValue::Map(values) => values.values().find_map(|v| missing(v, exists)),
                _ => None,
            }
        }
        row.components
            .iter()
            .filter_map(|(id, record)| {
                let message = match (registry.schema(id), record.value()) {
                    (Some(schema), Some(value)) if schema.version() == record.version() => {
                        if let Some(target) = missing(value, &exists) {
                            format!("has a dangling entity reference to {target}")
                        } else {
                            let error = crate::collider::validate(id, value).err()?;
                            crate::collider::describe_error(id, value, error)
                        }
                    }
                    _ => String::from("has no matching schema. Register it before cooking."),
                };
                Some(Self {
                    entity: row.id,
                    name: row.name.clone(),
                    component: id.clone(),
                    message,
                })
            })
            .collect()
    }
}

#[derive(Debug, Clone, Default)]
pub struct InspectorModel {
    pub cook_diagnostics: Vec<CookDiagnostic>,
    pub targets: Vec<EntityUuid>,
    /// Components present on every selected target.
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
        Self::session_targets(session, session.selection().entities(), samples)
    }

    /// Uses the session's sorted preview for pinned or otherwise independent targets.
    pub fn for_session_targets(session: &EditorSession, targets: &[EntityUuid]) -> Self {
        Self::session_targets(session, targets, &BTreeMap::new())
    }

    /// Includes imported product links when a project index is available.
    #[cfg(any(unix, windows))]
    pub fn for_project_targets(
        session: &EditorSession,
        targets: &[EntityUuid],
        project: &crate::EditorProject,
    ) -> Self {
        let mut model = Self::for_session_targets(session, targets);
        for &id in &model.targets {
            if let Some(row) = authored_row(session.preview_scene(), id) {
                model
                    .cook_diagnostics
                    .extend(project.product_diagnostics(row));
            }
        }
        model
    }

    fn session_targets(
        session: &EditorSession,
        targets: &[EntityUuid],
        samples: &BTreeMap<InspectorFieldAddress, InspectorFieldSample>,
    ) -> Self {
        Self::build(
            session.preview_scene(),
            targets,
            session.registry(),
            session
                .expanded_scene()
                .map(|expanded| (session.document().scene(), expanded)),
            samples,
            true,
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
        Self::build(scene, requested, registry, None, samples, false)
    }

    pub fn all_components(&self) -> impl Iterator<Item = &InspectorComponent> {
        self.components.iter().chain(&self.partial_components)
    }

    /// Canonicalizes any `Index` segment targeting a declared `KeyedList` into a stable
    /// `[key=...]` segment so commits never drift onto the wrong row after list reorders.
    pub fn canonicalize_field_path(
        schema: &ComponentSchema,
        component_value: &ComponentValue,
        path: &ComponentFieldPath,
    ) -> Result<ComponentFieldPath, ComponentFieldPathError> {
        component_value.canonicalize_path_with_schema(path, schema)
    }

    fn patchable_field(
        &self,
        component: &ComponentTypeId,
        path: &ComponentFieldPath,
    ) -> Result<PatchShape<'_>, EditorError> {
        self.components
            .iter()
            .find(|entry| &entry.id == component)
            .and_then(|entry| {
                entry
                    .fields
                    .iter()
                    .find(|field| field.schema.path() == path)
            })
            .and_then(InspectorField::patch_shape)
            .ok_or_else(|| EditorError::ReadOnlyField(path.clone()))
    }

    /// Constructs a schema-canonical `[key=...]` field edit targeting a specific keyed item
    /// across all currently inspected targets.
    pub fn edit_keyed_list_item_field(
        &self,
        component: &ComponentTypeId,
        list_path: &ComponentFieldPath,
        key: ComponentPropertyKey,
        item_field: &ComponentFieldPath,
        value: ComponentValue,
    ) -> Result<EditorCommand, EditorError> {
        let field = self.patchable_field(component, list_path)?;
        if !matches!(field, PatchShape::KeyedList(_)) {
            return Err(ComponentCodecError::invalid_field(
                list_path.to_string(),
                "a KeyedList field",
            )
            .into());
        }
        let mut segments = list_path.segments().to_vec();
        segments.push(ComponentFieldPathSegment::key(key));
        segments.extend(item_field.segments().iter().cloned());
        Ok(EditorCommand::SetField {
            entities: self.targets.clone(),
            component: component.clone(),
            path: ComponentFieldPath::new(segments),
            value,
        })
    }

    /// Creates one edit for all selected targets, including mixed values.
    pub fn patch_field(
        &self,
        component: &ComponentTypeId,
        path: &ComponentFieldPath,
        patch: InspectorPatch,
    ) -> Result<EditorCommand, EditorError> {
        let field = self.patchable_field(component, path)?;
        if !field.accepts(&patch) {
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

#[test]
fn repeated_targets_keep_first_selection_order_and_one_sample_per_entity() {
    use nara_reflect::Schema;
    use nara_scene::Tags;
    let registry = EditorRegistry::new([Tags::type_schema().unwrap()], Default::default()).unwrap();
    let mut scene = SceneDocument::new("97270f99-fd97-483f-a605-a1e7acaea745".parse().unwrap());
    let first = "fc46193e-2e80-4a44-934a-000000000001".parse().unwrap();
    let second = "fc46193e-2e80-4a44-934a-000000000002".parse().unwrap();
    for id in [first, second] {
        let mut row = SceneEntity::new(id, "Actor");
        row.set(&Tags::single("tag")).unwrap();
        scene.entities.push(row);
    }
    let model = InspectorModel::new(&scene, &[second, first, second, first], &registry);
    assert_eq!(model.targets, [second, first]);
    let field = model.components[0].property_fields().next().unwrap();
    assert_eq!(
        field
            .state
            .targets
            .iter()
            .map(|sample| sample.entity)
            .collect::<Vec<_>>(),
        model.targets
    );
}
