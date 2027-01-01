use crate::{EditorCommand, EditorError, EditorSession};
use nara_core::{AssetId, EntityUuid};
use nara_reflect::{
    ComponentCodecError, ComponentFieldPath, ComponentFieldPathError, ComponentFieldPathSegment,
    ComponentFieldSchema, ComponentNumericDomain, ComponentPropertyKey, ComponentSchema,
    ComponentSchemaVersion, ComponentTypeId, ComponentValue, ComponentValueShape,
};
use nara_scene::authoring::{SceneComponent, SceneDocument, SceneEntity};
use std::collections::BTreeMap;

mod evaluate;
mod patch;
mod registry;

pub use patch::InspectorPatch;
use patch::PatchShape;
pub use registry::{EditorRegistry, EditorRegistryError};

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
            if let Some(row) = evaluate::authored_row(session.preview_scene(), id) {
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
