mod apply;
mod evaluate;
use apply::apply_reconcile_to_sparse_layer;
use evaluate::reconcile_sparse_layer;
use std::{borrow::Cow, collections::BTreeMap, fmt};

use super::expansion::edit_layer::{LayerContext, SparseEditLayerMut, SparseEditLayerRef};
use nara_core::{DocumentId, EntityUuid};
use nara_reflect::{
    ComponentFieldPath, ComponentFieldPathError, ComponentFieldPathSegment, ComponentPropertyKey,
    ComponentSchemaCatalog, ComponentTypeId, ComponentValue, ComponentValueShape, InsertAnchor,
    KeyedListInsert, KeyedListPatch, same_representation,
};

use super::{
    super::{
        OverrideBaseline, PrefabInstance, RawKeyedListPatch, RawRon, SceneAssetRecord,
        SceneComponent, SceneDocument, SceneEntity,
    },
    ExpandedScene, PrefabOverrideError, PrefabOverridePath, PrefabVariant,
    address::{
        decode_keyed_list_patch, encode_keyed_list_patch, encode_override_value, find_schema,
        split_target,
    },
};

/// A decoded replacement in the same UUID namespace as both base snapshots.
/// A missing path addresses the entire component.
#[derive(Debug, Clone, PartialEq)]
pub struct PrefabOverride {
    pub entity: EntityUuid,
    pub component: ComponentTypeId,
    pub path: Option<ComponentFieldPath>,
    pub value: ComponentValue,
    /// The declared target shape, absent for dynamic entries.
    pub shape: Option<ComponentValueShape>,
}

impl PrefabOverride {
    /// Decode a variant or instance override map against the original local prefab.
    /// Supply the declaring document's asset aliases. Nested instance paths cross
    /// document boundaries and require resolution in an expanded scene first.
    pub fn decode_all(
        old_base: &SceneDocument,
        overrides: &BTreeMap<String, RawRon>,
        schemas: &ComponentSchemaCatalog,
        assets: &BTreeMap<String, SceneAssetRecord>,
    ) -> Result<Vec<Self>, PrefabOverrideError> {
        let entities = index(old_base);
        let mut roots = old_base.entities.iter().filter(|row| row.parent.is_none());
        let root = roots.next().filter(|_| roots.next().is_none());
        let mut decoded = Vec::with_capacity(overrides.len());
        for (address, raw) in overrides {
            let (ids, tail) = split_target(address)?;
            let target = match ids.as_slice() {
                [] => root,
                [id] => entities.get(id).copied(),
                _ => return Err(PrefabOverrideError::InvalidPath),
            }
            .ok_or(PrefabOverrideError::MissingTarget)?;
            let path = PrefabOverridePath::parse_target(ids, tail, schemas, target)?;
            decoded.push(Self {
                entity: target.id,
                component: path.component().clone(),
                path: (!path.field().is_empty()).then(|| path.field().clone()),
                value: path.decode_replacement(raw, schemas, assets)?,
                shape: path.value_shape(schemas)?.map(|shape| shape.into_owned()),
            });
        }
        Ok(decoded)
    }

    fn compatible(&self, value: &ComponentValue) -> bool {
        match &self.shape {
            Some(shape) => shape.accepts_value(value),
            None => value.kind() == self.value.kind(),
        }
    }

    fn read<'a>(
        &self,
        row: Option<&'a SceneEntity>,
        schemas: Option<&ComponentSchemaCatalog>,
    ) -> Result<Cow<'a, ComponentValue>, PrefabConflictReason> {
        use PrefabConflictReason::*;
        let value = row
            .ok_or(EntityRemovedInBase)?
            .components
            .get(&self.component)
            .ok_or(ComponentRemovedInBase)?
            .value()
            .ok_or(IncompatibleValueShape)?;
        let Some(path) = &self.path else {
            return Ok(Cow::Borrowed(value));
        };
        let schema = schemas.and_then(|catalog| find_schema(catalog, &self.component));
        // Packed elements need an owned scalar. Other paths can borrow until a conflict
        // actually needs to retain the value in the report.
        let result = if matches!(
            path.segments().last(),
            Some(ComponentFieldPathSegment::Index(_))
        ) {
            match schema {
                Some(schema) => value.read_path_with_schema(path, schema),
                None => value.read_path(path),
            }
            .map(Cow::Owned)
        } else {
            match schema {
                Some(schema) => value.get_path_with_schema(path, schema),
                None => value.get_path(path),
            }
            .map(Cow::Borrowed)
        };
        result.map_err(|error| match error {
            ComponentFieldPathError::MissingField { .. }
            | ComponentFieldPathError::IndexOutOfBounds { .. }
            | ComponentFieldPathError::KeyNotFound { .. } => FieldRemovedInBase,
            _ => IncompatibleValueShape,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrefabConflictReason {
    EntityRemovedInBase,
    ComponentRemovedInBase,
    FieldRemovedInBase,
    BaseAndOverrideBothModified,
    IncompatibleValueShape,
    /// Baseline was missing, had an incompatible schema version, or referenced an opaque
    /// component. Never silently substitutes the current base as the old base.
    UnknownBase,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum EditKind {
    Scalar,
    List,
    Remove,
    Insert,
    Reorder,
    Patch,
}

/// Stable within the declaring document and mount, including when a target disappears.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct PrefabConflictKey {
    layer: Option<(DocumentId, Option<EntityUuid>)>,
    mount_path: Vec<EntityUuid>,
    component: ComponentTypeId,
    field: Option<ComponentFieldPath>,
    kind: EditKind,
    operation_path: Option<ComponentFieldPath>,
    invalid_address: Option<String>,
}

impl PrefabThreeWayConflict {
    /// Use this key in the resolution map passed to the corresponding apply function.
    #[must_use]
    pub fn resolution_key(&self) -> PrefabConflictKey {
        self.identity
            .as_deref()
            .cloned()
            .unwrap_or_else(|| PrefabConflictKey {
                layer: None,
                mount_path: vec![self.entity],
                component: self.component.clone(),
                field: self.path.clone(),
                kind: self.kind,
                operation_path: None,
                invalid_address: None,
            })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PrefabThreeWayConflict {
    pub(super) identity: Option<Box<PrefabConflictKey>>,
    pub(super) kind: EditKind,
    pub entity: EntityUuid,
    pub component: ComponentTypeId,
    pub path: Option<ComponentFieldPath>,
    pub old_base: Option<ComponentValue>,
    pub new_base: Option<ComponentValue>,
    pub override_value: Option<ComponentValue>,
    pub reason: PrefabConflictReason,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PrefabOverrideOutcome {
    Preserved {
        entity: EntityUuid,
        component: ComponentTypeId,
        path: Option<ComponentFieldPath>,
        /// Previous and current parent UUIDs, present only for a move.
        relocated_parent: Option<(Option<EntityUuid>, Option<EntityUuid>)>,
    },
    RedundantWithNewBase {
        entity: EntityUuid,
        component: ComponentTypeId,
        path: Option<ComponentFieldPath>,
    },
    Conflict(PrefabThreeWayConflict),
}

/// Resolution policy chosen by a caller or user for a single [`PrefabThreeWayConflict`].
#[derive(Debug, Clone, PartialEq)]
pub enum PrefabConflictResolution {
    KeepLocal,
    TakeIncoming,
    SetValue(ComponentValue),
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct PrefabReconcileReport {
    pub outcomes: Vec<PrefabOverrideOutcome>,
}

impl PrefabReconcileReport {
    pub fn preserved(&self) -> impl Iterator<Item = &PrefabOverrideOutcome> {
        self.outcomes
            .iter()
            .filter(|outcome| matches!(outcome, PrefabOverrideOutcome::Preserved { .. }))
    }

    pub fn relocated(&self) -> impl Iterator<Item = &PrefabOverrideOutcome> {
        self.outcomes.iter().filter(|outcome| {
            matches!(
                outcome,
                PrefabOverrideOutcome::Preserved {
                    relocated_parent: Some(_),
                    ..
                }
            )
        })
    }

    pub fn redundant(&self) -> impl Iterator<Item = &PrefabOverrideOutcome> {
        self.outcomes
            .iter()
            .filter(|outcome| matches!(outcome, PrefabOverrideOutcome::RedundantWithNewBase { .. }))
    }

    pub fn conflicts(&self) -> impl Iterator<Item = &PrefabThreeWayConflict> {
        self.outcomes.iter().filter_map(|outcome| match outcome {
            PrefabOverrideOutcome::Conflict(conflict) => Some(conflict),
            _ => None,
        })
    }

    #[must_use]
    pub fn has_conflicts(&self) -> bool {
        self.conflicts().next().is_some()
    }
}

impl fmt::Display for PrefabReconcileReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} preserved ({} relocated), {} redundant, {} conflicts",
            self.preserved().count(),
            self.relocated().count(),
            self.redundant().count(),
            self.conflicts().count()
        )?;
        for conflict in self.conflicts() {
            write!(f, "\n{} / {}", conflict.entity, conflict.component)?;
            if let Some(path) = &conflict.path {
                write!(f, "::{path}")?;
            }
            write!(f, " ({:?})", conflict.reason)?;
        }
        Ok(())
    }
}

fn index(doc: &SceneDocument) -> BTreeMap<EntityUuid, &SceneEntity> {
    doc.entities.iter().map(|row| (row.id, row)).collect()
}

/// Compare each explicit replacement without modifying either snapshot or the edits.
/// Ordinary parent changes never change the UUID address. Outcomes sort by entity,
/// component and field, retaining input order for duplicate addresses.
#[must_use]
pub fn reconcile_prefab_overrides(
    old_base: &SceneDocument,
    new_base: &SceneDocument,
    variant_or_instance_overrides: &[PrefabOverride],
) -> PrefabReconcileReport {
    reconcile_prefab_overrides_inner(old_base, new_base, variant_or_instance_overrides, None)
}

/// Like [`reconcile_prefab_overrides`], with schema awareness so `KeyedList` `[key=...]` paths
/// resolve accurately across upstream insertions and reorders.
#[must_use]
pub fn reconcile_prefab_overrides_with_schemas(
    old_base: &SceneDocument,
    new_base: &SceneDocument,
    variant_or_instance_overrides: &[PrefabOverride],
    schemas: &ComponentSchemaCatalog,
) -> PrefabReconcileReport {
    reconcile_prefab_overrides_inner(
        old_base,
        new_base,
        variant_or_instance_overrides,
        Some(schemas),
    )
}

fn reconcile_prefab_overrides_inner(
    old_base: &SceneDocument,
    new_base: &SceneDocument,
    variant_or_instance_overrides: &[PrefabOverride],
    schemas: Option<&ComponentSchemaCatalog>,
) -> PrefabReconcileReport {
    let old = index(old_base);
    let new = index(new_base);
    let mut edits: Vec<_> = variant_or_instance_overrides.iter().collect();
    edits.sort_by_key(|&edit| (edit.entity, &edit.component, &edit.path));
    let outcomes = edits
        .into_iter()
        .map(|edit| {
            let entity = edit.entity;
            let component = edit.component.clone();
            let path = edit.path.clone();
            let before = old.get(&entity).copied();
            let after = new.get(&entity).copied();
            let previous = edit.read(before, schemas);
            let current = edit.read(after, schemas);
            let reason = match (&previous, &current) {
                (_, Err(reason)) => *reason,
                (_, Ok(value)) if !edit.compatible(value) || !edit.compatible(&edit.value) => {
                    PrefabConflictReason::IncompatibleValueShape
                }
                (_, Ok(value)) if same_representation(value, &edit.value) => {
                    return PrefabOverrideOutcome::RedundantWithNewBase {
                        entity,
                        component,
                        path,
                    };
                }
                (Ok(a), Ok(b)) if edit.compatible(a) => {
                    if same_representation(a, b) {
                        let from = before.and_then(|row| row.parent);
                        let to = after.and_then(|row| row.parent);
                        return PrefabOverrideOutcome::Preserved {
                            entity,
                            component,
                            path,
                            relocated_parent: (from != to).then_some((from, to)),
                        };
                    }
                    PrefabConflictReason::BaseAndOverrideBothModified
                }
                _ => PrefabConflictReason::IncompatibleValueShape,
            };
            PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
                identity: None,
                kind: EditKind::Scalar,
                entity,
                component,
                path,
                old_base: previous.ok().map(Cow::into_owned),
                new_base: current.ok().map(Cow::into_owned),
                override_value: Some(edit.value.clone()),
                reason,
            })
        })
        .collect();
    PrefabReconcileReport { outcomes }
}

/// Captures a sparse [`OverrideBaseline`] from an effective parent entity row at edit time.
pub fn capture_override_baseline(
    parent_entity: &SceneEntity,
    path: &PrefabOverridePath,
    schemas: &ComponentSchemaCatalog,
    assets: &BTreeMap<String, SceneAssetRecord>,
) -> Result<OverrideBaseline, PrefabOverrideError> {
    let schema = find_schema(schemas, path.component())
        .ok_or_else(|| PrefabOverrideError::MissingSchema(path.component().clone()))?;
    let Some(record) = parent_entity.components.get(path.component()) else {
        return Ok(OverrideBaseline {
            value: None,
            removed: true,
            schema_version: schema.version(),
        });
    };
    let SceneComponent::Known { version, value } = record else {
        return Err(PrefabOverrideError::OpaqueComponent(
            path.component().clone(),
        ));
    };
    if *version != schema.version() {
        return Err(PrefabOverrideError::VersionMismatch {
            stored: *version,
            current: schema.version(),
        });
    }
    match value.read_path_with_schema(path.field(), schema) {
        Ok(current) => {
            let encoded = encode_override_value(path, &current, schemas, assets)?;
            Ok(OverrideBaseline {
                value: Some(encoded),
                removed: false,
                schema_version: schema.version(),
            })
        }
        Err(
            ComponentFieldPathError::MissingField { .. }
            | ComponentFieldPathError::IndexOutOfBounds { .. }
            | ComponentFieldPathError::KeyNotFound { .. },
        ) => Ok(OverrideBaseline {
            value: None,
            removed: true,
            schema_version: schema.version(),
        }),
        Err(err) => Err(err.into()),
    }
}

/// Captures a sparse [`OverrideBaseline`] for a `KeyedList` field prior to applying a
/// [`RawKeyedListPatch`].
pub fn capture_keyed_list_baseline(
    parent_entity: &SceneEntity,
    path: &PrefabOverridePath,
    schemas: &ComponentSchemaCatalog,
    assets: &BTreeMap<String, SceneAssetRecord>,
) -> Result<OverrideBaseline, PrefabOverrideError> {
    capture_override_baseline(parent_entity, path, schemas, assets)
}

use super::address::keyed_list::{
    KeyedListDescriptor, emit_patch_conflicts_with_reason, index_keyed_list,
};
pub use super::address::keyed_list::{KeyedListPatchReconcileItem, reconcile_keyed_list_patch};

struct TargetIndex<'a> {
    root: Option<&'a SceneEntity>,
    rows: BTreeMap<EntityUuid, &'a SceneEntity>,
}
impl<'a> TargetIndex<'a> {
    fn new(doc: &'a SceneDocument) -> Self {
        let mut roots = doc.entities.iter().filter(|row| row.parent.is_none());
        Self {
            root: roots.next().filter(|_| roots.next().is_none()),
            rows: index(doc),
        }
    }
}
enum ReconcileView<'a> {
    Document(TargetIndex<'a>, DocumentId),
    Expanded {
        scene: &'a ExpandedScene,
        instance: EntityUuid,
    },
    ExpandedVariantBase {
        index: TargetIndex<'a>,
        declaring_document: DocumentId,
        scene: &'a ExpandedScene,
    },
}

impl<'a> ReconcileView<'a> {
    fn resolve(&self, ids: &[EntityUuid]) -> Option<&'a SceneEntity> {
        match self {
            Self::Document(doc, _) => match ids {
                [] => doc.root,
                [id] => doc.rows.get(id).copied(),
                _ => None,
            },
            Self::Expanded { scene, instance } => scene.resolve_target(*instance, ids),
            Self::ExpandedVariantBase { scene, index, .. } => {
                let root = || index.root;
                match ids {
                    [] => root(),
                    [first] => index
                        .rows
                        .get(first)
                        .copied()
                        .or_else(|| scene.resolve_target(root()?.id, ids)),
                    [first, rest @ ..] => scene
                        .resolve_target(*first, rest)
                        .or_else(|| scene.resolve_target(root()?.id, ids)),
                }
            }
        }
    }

    fn resolve_component_target<'s>(
        &self,
        path: &PrefabOverridePath,
        schemas: &'s ComponentSchemaCatalog,
    ) -> Result<(&'a ComponentValue, &'s nara_reflect::ComponentSchema), PrefabConflictReason> {
        let target = self
            .resolve(path.child_path())
            .ok_or(PrefabConflictReason::EntityRemovedInBase)?;
        let record = target
            .components
            .get(path.component())
            .ok_or(PrefabConflictReason::ComponentRemovedInBase)?;
        if let SceneComponent::Known { version, value } = record
            && let Some(schema) = find_schema(schemas, path.component())
            && schema.version() == *version
        {
            Ok((value, schema))
        } else {
            Err(PrefabConflictReason::UnknownBase)
        }
    }

    fn layer_id(&self) -> (DocumentId, Option<EntityUuid>) {
        match self {
            Self::Document(_, declaring_document) => (*declaring_document, None),
            Self::Expanded { scene, instance } => (scene.document.id, Some(*instance)),
            Self::ExpandedVariantBase {
                declaring_document, ..
            } => (*declaring_document, None),
        }
    }

    // Only a display hint for removed rows. Decisions use the original mount path.
    fn display_entity(&self, ids: &[EntityUuid]) -> EntityUuid {
        let document = match self {
            Self::Expanded { instance, .. } => {
                return super::derive_path(*instance, ids).unwrap_or(*instance);
            }
            Self::Document(doc, _) | Self::ExpandedVariantBase { index: doc, .. } => doc,
        };
        // Preserve the stable display hint for a missing root, checked at compile time.
        const MISSING: EntityUuid = match EntityUuid::try_from_uuid(uuid::Uuid::from_u128(1)) {
            Ok(id) => id,
            Err(_) => panic!("non-nil fallback UUID"),
        };
        let root = document.root.map_or(MISSING, |row| row.id);
        super::derive_path(root, ids).unwrap_or(root)
    }
}

/// Reconciles a [`PrefabInstance`]'s sparse `overrides`, `override_baselines`, and
/// `keyed_list_patches` against a freshly expanded un-overridden parent prefab.
#[must_use]
pub fn reconcile_prefab_instance(
    new_parent_expanded: &ExpandedScene,
    instance_id: EntityUuid,
    instance: &PrefabInstance,
    schemas: &ComponentSchemaCatalog,
    declaring_assets: &BTreeMap<String, SceneAssetRecord>,
) -> PrefabReconcileReport {
    reconcile_sparse_layer(
        &ReconcileView::Expanded {
            scene: new_parent_expanded,
            instance: instance_id,
        },
        instance.into(),
        schemas,
        declaring_assets,
    )
    .report
}

/// Reconciles a [`PrefabVariant`]'s sparse `overrides`, `override_baselines`, and
/// `keyed_list_patches` against its resolved base prefab document (or expanded base).
/// The declaring document ID identifies the variant owning these decisions, even when
/// several variants share the same base.
#[must_use]
pub fn reconcile_prefab_variant(
    declaring_document: DocumentId,
    new_base: &SceneDocument,
    variant: &PrefabVariant,
    schemas: &ComponentSchemaCatalog,
    declaring_assets: &BTreeMap<String, SceneAssetRecord>,
) -> PrefabReconcileReport {
    reconcile_sparse_layer(
        &ReconcileView::Document(TargetIndex::new(new_base), declaring_document),
        variant.into(),
        schemas,
        declaring_assets,
    )
    .report
}

/// Reconciles a [`PrefabVariant`]'s sparse `overrides`, `override_baselines`, and
/// `keyed_list_patches` against an expanded base prefab (supporting multi-level
/// `child:<mount>/...` variant overrides targeting nested mounts and delegated roots).
/// The declaring document ID identifies the variant owning these decisions, even when
/// several variants share the same base.
#[must_use]
pub fn reconcile_prefab_variant_expanded(
    declaring_document: DocumentId,
    new_base_expanded: &ExpandedScene,
    variant: &PrefabVariant,
    schemas: &ComponentSchemaCatalog,
    declaring_assets: &BTreeMap<String, SceneAssetRecord>,
) -> PrefabReconcileReport {
    reconcile_sparse_layer(
        &ReconcileView::ExpandedVariantBase {
            index: TargetIndex::new(&new_base_expanded.document),
            declaring_document,
            scene: new_base_expanded,
        },
        variant.into(),
        schemas,
        declaring_assets,
    )
    .report
}

/// Atomically reconciles a [`PrefabInstance`] against `new_parent_expanded`, applying any
/// caller-supplied conflict resolutions, pruning `RedundantWithNewBase` entries, and advancing
/// `override_baselines` ONLY after all remaining edits validate cleanly.
///
/// If any unresolved conflict remains, returns `Err(report)` without mutating `instance`.
pub fn apply_reconcile_to_instance(
    new_parent_expanded: &ExpandedScene,
    instance_id: EntityUuid,
    instance: &mut PrefabInstance,
    schemas: &ComponentSchemaCatalog,
    declaring_assets: &BTreeMap<String, SceneAssetRecord>,
    resolutions: &BTreeMap<PrefabConflictKey, PrefabConflictResolution>,
) -> Result<PrefabReconcileReport, PrefabReconcileReport> {
    apply_reconcile_to_sparse_layer(
        &ReconcileView::Expanded {
            scene: new_parent_expanded,
            instance: instance_id,
        },
        instance.into(),
        schemas,
        declaring_assets,
        resolutions,
    )
}

/// Atomically reconciles a [`PrefabVariant`] against `new_base`, pruning redundant entries and
/// advancing `override_baselines` ONLY when zero unresolved conflicts remain and all surviving
/// edits validate cleanly.
/// The declaring document ID identifies the variant owning these decisions, even when
/// several variants share the same base.
pub fn apply_reconcile_to_variant(
    declaring_document: DocumentId,
    new_base: &SceneDocument,
    variant: &mut PrefabVariant,
    schemas: &ComponentSchemaCatalog,
    declaring_assets: &BTreeMap<String, SceneAssetRecord>,
    resolutions: &BTreeMap<PrefabConflictKey, PrefabConflictResolution>,
) -> Result<PrefabReconcileReport, PrefabReconcileReport> {
    apply_reconcile_to_sparse_layer(
        &ReconcileView::Document(TargetIndex::new(new_base), declaring_document),
        variant.into(),
        schemas,
        declaring_assets,
        resolutions,
    )
}

/// Atomically reconciles a [`PrefabVariant`] against an expanded base prefab (supporting
/// multi-level `child:<mount>/...` variant overrides targeting nested mounts and delegated roots).
/// The declaring document ID identifies the variant owning these decisions, even when
/// several variants share the same base.
pub fn apply_reconcile_to_variant_expanded(
    declaring_document: DocumentId,
    new_base_expanded: &ExpandedScene,
    variant: &mut PrefabVariant,
    schemas: &ComponentSchemaCatalog,
    declaring_assets: &BTreeMap<String, SceneAssetRecord>,
    resolutions: &BTreeMap<PrefabConflictKey, PrefabConflictResolution>,
) -> Result<PrefabReconcileReport, PrefabReconcileReport> {
    apply_reconcile_to_sparse_layer(
        &ReconcileView::ExpandedVariantBase {
            index: TargetIndex::new(&new_base_expanded.document),
            declaring_document,
            scene: new_base_expanded,
        },
        variant.into(),
        schemas,
        declaring_assets,
        resolutions,
    )
}

struct EvaluatedOverride<O = PrefabOverrideOutcome> {
    address: String,
    path: Option<PrefabOverridePath>,
    outcome: O,
    new_baseline: Option<OverrideBaseline>,
}

struct EvaluatedListPatch<O = Vec<PrefabOverrideOutcome>> {
    address: String,
    path: Option<PrefabOverridePath>,
    outcomes: O,
    merged_patch: Option<KeyedListPatch>,
    list_shape: Option<ComponentValueShape>,
    new_baseline: Option<OverrideBaseline>,
}

// Store each outcome only once. Decisions reference the matching report slot(s).
struct Evaluation {
    report: PrefabReconcileReport,
    eval_overrides: Vec<EvaluatedOverride<usize>>,
    eval_patches: Vec<EvaluatedListPatch<std::ops::Range<usize>>>,
}
