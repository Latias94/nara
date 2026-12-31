//! Preview and atomically apply source schema migrations before prefab expansion.

mod registry;

use std::collections::{BTreeMap, BTreeSet};

use nara_core::{AssetId, EntityUuid};
use nara_reflect::{
    ComponentCodecError, ComponentFieldPath, ComponentSchema, ComponentSchemaCatalog,
    ComponentTypeId, ComponentValue, SchemaChangeKind, SchemaDiff, same_representation,
    validate_component_value,
};
use thiserror::Error;

use super::{
    CompactValueError, OverrideBaseline, RawKeyedListPatch, RawRon, SceneAssetRecord,
    SceneComponent, SceneDocument,
    prefab::{
        PrefabOverrideError, PrefabOverridePath, SparseEditLayerMut, decode_keyed_list_patch,
        decode_override_value, encode_override_value,
    },
};
use crate::documents::authoring::compact;
pub use registry::{
    ComponentMigration, ComponentMigrationFn, FieldPathRemap, MigrationContext, MigrationRegistry,
};

#[derive(Debug, Error)]
pub enum MigrationError {
    #[error("missing migration for {type_id} from v{from} to v{to}")]
    MissingMigration {
        type_id: ComponentTypeId,
        from: u32,
        to: u32,
    },
    #[error("ambiguous migration for {type_id} from v{from} to v{to}")]
    AmbiguousPath {
        type_id: ComponentTypeId,
        from: u32,
        to: u32,
    },
    #[error("cycle in migration graph for {type_id}")]
    CycleDetected { type_id: ComponentTypeId },
    #[error("missing schema for {0}")]
    MissingSchema(ComponentTypeId),
    #[error("no destination field for {type_id}::{path}")]
    UnmappedField {
        type_id: ComponentTypeId,
        path: ComponentFieldPath,
    },
    #[error("multiple remaps match {0}")]
    AmbiguousField(ComponentFieldPath),
    #[error("overlapping destination overrides at {0}")]
    OverrideCollision(String),
    #[error(transparent)]
    Codec(#[from] ComponentCodecError),
    #[error(transparent)]
    Compact(#[from] CompactValueError),
    #[error(transparent)]
    Override(#[from] PrefabOverrideError),
    #[error("{0}")]
    Message(String),
    #[error("migration blocked by {0} item(s)")]
    Blocked(usize),
    #[error("source documents changed since preview")]
    StalePlan,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnimationTrackTarget {
    pub track_id: String,
    pub component: ComponentTypeId,
    pub field_path: ComponentFieldPath,
}

/// Source inputs, including sparse prefab layers. Prefabs keyed by asset ID can
/// supply inherited asset aliases and be used directly by the expansion loader.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct MigrationDocumentSet {
    pub documents: Vec<SceneDocument>,
    pub prefabs: BTreeMap<AssetId, SceneDocument>,
    pub animation_tracks: Vec<AnimationTrackTarget>,
    /// Overrides and property tracks have no version in their source format.
    /// An absent entry means the caller's old catalog describes these paths.
    pub path_versions: BTreeMap<ComponentTypeId, u32>,
}

#[derive(Debug)]
pub struct MigrationBlockedItem {
    pub location: String,
    pub error: MigrationError,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationEdit {
    pub location: String,
    pub component: ComponentTypeId,
    pub from_version: u32,
    pub to_version: u32,
    pub old_path: Option<ComponentFieldPath>,
    pub new_path: Option<ComponentFieldPath>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MigrationApplyReport {
    pub edits_applied: usize,
}

#[derive(Debug)]
pub struct MigrationPlan {
    original: MigrationDocumentSet,
    candidate: MigrationDocumentSet,
    edits: Vec<MigrationEdit>,
    blocked_items: Vec<MigrationBlockedItem>,
    pub default_drift_warnings: Vec<SchemaChangeKind>,
}

impl MigrationPlan {
    /// Callbacks run during preview only. A blocked plan cannot publish partial changes.
    #[must_use]
    pub fn preview(
        documents: &MigrationDocumentSet,
        old_catalog: &ComponentSchemaCatalog,
        new_catalog: &ComponentSchemaCatalog,
        registry: &MigrationRegistry,
    ) -> Self {
        let diff = SchemaDiff::between(old_catalog, new_catalog);
        let mut preview = Preview {
            input: documents,
            old: old_catalog,
            new: new_catalog,
            registry,
            edits: Vec::new(),
            blocked: Vec::new(),
            path_versions: BTreeMap::new(),
        };
        let mut candidate = documents.clone();
        for document in candidate
            .documents
            .iter_mut()
            .chain(candidate.prefabs.values_mut())
        {
            preview.document(document);
        }
        for track in &mut candidate.animation_tracks {
            let location = format!("track {}", track.track_id);
            match preview.destination(&track.component, &track.field_path, None) {
                Ok((path, from, to)) if path != track.field_path => {
                    preview.edits.push(MigrationEdit {
                        location,
                        component: track.component.clone(),
                        from_version: from,
                        to_version: to,
                        old_path: Some(track.field_path.clone()),
                        new_path: Some(path.clone()),
                    });
                    track.field_path = path;
                }
                Ok(_) => {}
                Err(error) => preview
                    .blocked
                    .push(MigrationBlockedItem { location, error }),
            }
        }
        candidate.path_versions.extend(preview.path_versions);
        Self {
            original: documents.clone(),
            candidate,
            edits: preview.edits,
            blocked_items: preview.blocked,
            default_drift_warnings: diff.same_version_default_drifts().cloned().collect(),
        }
    }

    #[must_use]
    pub fn edits(&self) -> &[MigrationEdit] {
        &self.edits
    }

    #[must_use]
    pub fn blocked_items(&self) -> &[MigrationBlockedItem] {
        &self.blocked_items
    }

    #[must_use]
    pub fn default_drift_warnings(&self) -> &[SchemaChangeKind] {
        &self.default_drift_warnings
    }

    /// Inspect replacement values and raw overrides before committing.
    #[must_use]
    pub fn previewed_documents(&self) -> &MigrationDocumentSet {
        &self.candidate
    }

    pub fn apply(
        &self,
        documents: &mut MigrationDocumentSet,
    ) -> Result<MigrationApplyReport, MigrationError> {
        if !self.blocked_items.is_empty() {
            return Err(MigrationError::Blocked(self.blocked_items.len()));
        }
        if *documents == self.candidate {
            return Ok(MigrationApplyReport::default());
        }
        if *documents != self.original {
            return Err(MigrationError::StalePlan);
        }
        *documents = self.candidate.clone();
        Ok(MigrationApplyReport {
            edits_applied: self.edits.len(),
        })
    }
}

type Assets = BTreeMap<String, SceneAssetRecord>;

struct Preview<'a> {
    input: &'a MigrationDocumentSet,
    old: &'a ComponentSchemaCatalog,
    new: &'a ComponentSchemaCatalog,
    registry: &'a MigrationRegistry,
    edits: Vec<MigrationEdit>,
    blocked: Vec<MigrationBlockedItem>,
    path_versions: BTreeMap<ComponentTypeId, u32>,
}

struct OverrideReplacement {
    source: PrefabOverridePath,
    target: PrefabOverridePath,
    raw: RawRon,
    from: u32,
    to: u32,
}

fn canonical_root(
    path: &PrefabOverridePath,
    root: Option<EntityUuid>,
) -> Result<PrefabOverridePath, PrefabOverrideError> {
    if let Some(root) = root
        && path.child_path().is_empty()
    {
        return PrefabOverridePath::new([root], path.component().clone(), path.field().clone());
    }
    Ok(path.clone())
}

impl Preview<'_> {
    fn document(&mut self, document: &mut SceneDocument) {
        let id = document.id;
        if let Err(error) = document.validate() {
            self.blocked.push(MigrationBlockedItem {
                location: id.to_string(),
                error: MigrationError::Message(error.to_string()),
            });
            return;
        }
        let mut aliases;
        let (rows, assets) = if let Some(variant) = &mut document.variant {
            aliases = document.assets.clone();
            let mut root = None;
            let mut base = Some(variant.base_prefab);
            let mut visited = BTreeSet::new();
            while let Some(asset) = base
                && visited.insert(asset)
                && let Some(parent) = self.input.prefabs.get(&asset)
            {
                for (alias, record) in &parent.assets {
                    aliases
                        .entry(alias.clone())
                        .or_insert_with(|| record.clone());
                }
                base = parent.variant.as_ref().map(|layer| layer.base_prefab);
                if base.is_none() {
                    let mut roots = parent.entities.iter().filter(|row| row.parent.is_none());
                    root = roots
                        .next()
                        .filter(|_| roots.next().is_none())
                        .map(|row| row.id);
                }
            }
            self.overrides(&format!("{id} variant"), variant.into(), &aliases, root);
            (&mut variant.added_children, &aliases)
        } else {
            (&mut document.entities, &document.assets)
        };
        for row in rows {
            let location = format!("{id} entity {}", row.id);
            self.components(&location, &mut row.components, assets);
            if let Some(instance) = &mut row.prefab {
                let location = format!("{location} instance");
                self.components(&location, &mut instance.added_components, assets);
                self.overrides(&location, instance.into(), assets, None);
            }
        }
    }

    fn components(
        &mut self,
        scope: &str,
        records: &mut BTreeMap<ComponentTypeId, SceneComponent>,
        assets: &Assets,
    ) {
        for (id, record) in records {
            let location = format!("{scope} {id}");
            match self.component(id, record, assets) {
                Ok(Some(replacement)) => {
                    self.edits.push(MigrationEdit {
                        location,
                        component: id.clone(),
                        from_version: record.version().get(),
                        to_version: replacement.version().get(),
                        old_path: None,
                        new_path: None,
                    });
                    *record = replacement;
                }
                Ok(None) => {}
                Err(error) => self.blocked.push(MigrationBlockedItem { location, error }),
            }
        }
    }

    fn schema(&self, id: &ComponentTypeId) -> Result<&ComponentSchema, MigrationError> {
        self.new
            .get(id.as_str())
            .ok_or_else(|| MigrationError::MissingSchema(id.clone()))
    }

    fn component(
        &self,
        id: &ComponentTypeId,
        record: &SceneComponent,
        assets: &Assets,
    ) -> Result<Option<SceneComponent>, MigrationError> {
        let old = self.old.get(id.as_str());
        if old.is_none() && self.new.get(id.as_str()).is_none() && record.value().is_some() {
            return Ok(None);
        }
        let new = self.schema(id)?;
        let stored = record.version();
        let from = stored.get();
        let to = new.version.get();
        let source = old.filter(|schema| schema.version == stored);
        if stored == new.version
            && let Some(value) = record.value()
        {
            if let Some(old) = source
                && old.postcard_schema_hash() != new.postcard_schema_hash()
            {
                let materialized = old.with_defaults(value.clone())?;
                if !same_representation(&materialized, value) {
                    return Ok(Some(SceneComponent::known(
                        stored,
                        new.with_defaults(materialized)?,
                    )));
                }
            }
            validate_component_value(new, value)?;
            return Ok(None);
        }
        let chain = self.registry.resolve(id, from, to)?;
        let schema = source
            .or_else(|| (stored == new.version).then_some(new))
            .ok_or_else(|| MigrationError::MissingSchema(id.clone()))?;
        let mut value = match record {
            SceneComponent::Unknown(raw) => compact::decode_component(&raw.raw, schema, assets)?,
            SceneComponent::Known { value, .. } => schema.with_defaults(value.clone())?,
        };
        for step in chain {
            value = (step.migrate)(&step.context(id), &value)?;
        }
        let value = new.with_defaults(value)?;
        Ok(Some(SceneComponent::known(new.version, value)))
    }

    fn destination(
        &mut self,
        id: &ComponentTypeId,
        path: &ComponentFieldPath,
        mut value: Option<&mut ComponentValue>,
    ) -> Result<(ComponentFieldPath, u32, u32), MigrationError> {
        let new = self.schema(id)?;
        let old = self.old.get(id.as_str());
        let to = new.version.get();
        let from = self
            .input
            .path_versions
            .get(id)
            .copied()
            .unwrap_or_else(|| old.map_or(to, |schema| schema.version.get()));
        let mut target = path.clone();
        if old.is_some_and(|schema| schema.field_at_path(path).is_some()) {
            for step in self.registry.resolve(id, from, to)? {
                step.remap(id, &mut target, value.as_deref_mut())?;
            }
        }
        if new.field_at_path(&target).is_none() {
            return Err(MigrationError::UnmappedField {
                type_id: id.clone(),
                path: path.clone(),
            });
        }
        if from != to {
            self.path_versions.insert(id.clone(), to);
        }
        Ok((target, from, to))
    }

    fn migrated_address(
        &self,
        key: &str,
        source: &PrefabOverridePath,
        target: &PrefabOverridePath,
    ) -> String {
        if source == target
            && PrefabOverridePath::parse(key, self.new)
                .as_ref()
                .is_ok_and(|p| p == target)
        {
            key.to_owned()
        } else {
            target.canonical_key(self.new)
        }
    }

    fn overrides(
        &mut self,
        scope: &str,
        layer: SparseEditLayerMut<'_>,
        assets: &Assets,
        root: Option<EntityUuid>,
    ) {
        let mut replacements = BTreeMap::new();
        let mut baselines = BTreeMap::new();
        let mut patches = BTreeMap::new();
        let mut targets = BTreeMap::new();
        let mut paths = BTreeSet::new();
        let start = self.edits.len();
        let blocked = self.blocked.len();
        for (key, raw) in layer.overrides.iter() {
            let location = format!("{scope} {key}");
            match self.replacement(key, raw, assets) {
                Ok(replacement) => {
                    let target =
                        self.migrated_address(key, &replacement.source, &replacement.target);
                    let address =
                        canonical_root(&replacement.target, root).expect("a single validated root");
                    if !paths.insert(address) || replacements.contains_key(&target) {
                        self.blocked.push(MigrationBlockedItem {
                            location,
                            error: MigrationError::OverrideCollision(target),
                        });
                        continue;
                    }
                    if target != *key || replacement.raw != *raw {
                        self.edits.push(MigrationEdit {
                            location,
                            component: replacement.source.component().clone(),
                            from_version: replacement.from,
                            to_version: replacement.to,
                            old_path: Some(replacement.source.field().clone()),
                            new_path: Some(replacement.target.field().clone()),
                        });
                    }
                    targets.insert(
                        canonical_root(&replacement.source, root).expect("a single validated root"),
                        target.clone(),
                    );
                    replacements.insert(target, replacement.raw);
                }
                Err(error) => self.blocked.push(MigrationBlockedItem { location, error }),
            }
        }
        for (key, patch) in layer.keyed_list_patches.iter() {
            let location = format!("{scope} patch {key}");
            let result = self
                .patch(key, patch, assets)
                .and_then(|(source, target, from, to)| {
                    let address = self.migrated_address(key, &source, &target);
                    let identity = canonical_root(&target, root)?;
                    if !paths.insert(identity) {
                        return Err(MigrationError::OverrideCollision(address));
                    }
                    if *key != address || from != to {
                        self.edits.push(MigrationEdit {
                            location: location.clone(),
                            component: source.component().clone(),
                            from_version: from,
                            to_version: to,
                            old_path: Some(source.field().clone()),
                            new_path: Some(target.field().clone()),
                        });
                    }
                    targets.insert(canonical_root(&source, root)?, address.clone());
                    patches.insert(address, patch.clone());
                    Ok(())
                });
            if let Err(error) = result {
                self.blocked.push(MigrationBlockedItem { location, error });
            }
        }
        for (key, baseline) in layer.override_baselines.iter() {
            let location = format!("{scope} baseline {key}");
            let result =
                self.baseline(key, baseline, assets)
                    .and_then(|(source, target, updated)| {
                        let address = targets
                            .get(&canonical_root(&source, root)?)
                            .cloned()
                            .unwrap_or_else(|| self.migrated_address(key, &source, &target));
                        if baselines.contains_key(&address) {
                            return Err(MigrationError::OverrideCollision(address));
                        }
                        if address != *key || &updated != baseline {
                            self.edits.push(MigrationEdit {
                                location: location.clone(),
                                component: source.component().clone(),
                                from_version: baseline.schema_version.get(),
                                to_version: updated.schema_version.get(),
                                old_path: Some(source.field().clone()),
                                new_path: Some(target.field().clone()),
                            });
                        }
                        baselines.insert(address, updated);
                        Ok(())
                    });
            if let Err(error) = result {
                self.blocked.push(MigrationBlockedItem { location, error });
            }
        }
        let ordered: Vec<_> = paths.into_iter().collect();
        for pair in ordered.windows(2) {
            let [first, second] = pair else { continue };
            if first.child_path() == second.child_path()
                && first.component() == second.component()
                && second
                    .field()
                    .segments()
                    .starts_with(first.field().segments())
            {
                self.blocked.push(MigrationBlockedItem {
                    location: scope.to_owned(),
                    error: MigrationError::OverrideCollision(second.to_string()),
                });
            }
        }
        if self.blocked.len() == blocked {
            *layer.overrides = replacements;
            *layer.override_baselines = baselines;
            *layer.keyed_list_patches = patches;
        } else {
            self.edits.truncate(start);
        }
    }

    fn sparse_path(
        &mut self,
        key: &str,
    ) -> Result<(PrefabOverridePath, PrefabOverridePath, u32, u32), MigrationError> {
        let current = PrefabOverridePath::parse(key, self.new);
        if let Ok(path) = &current
            && let Some(schema) = self.new.get(path.component().as_str())
            && self.input.path_versions.get(path.component()) == Some(&schema.version.get())
        {
            return Ok((
                path.clone(),
                path.clone(),
                schema.version.get(),
                schema.version.get(),
            ));
        }
        let source = PrefabOverridePath::parse(key, self.old).or(current)?;
        let (field, from, to) = self.destination(source.component(), source.field(), None)?;
        let target = PrefabOverridePath::new(
            source.child_path().iter().copied(),
            source.component().clone(),
            field,
        )?;
        Ok((source, target, from, to))
    }

    fn baseline(
        &mut self,
        key: &str,
        baseline: &OverrideBaseline,
        assets: &Assets,
    ) -> Result<(PrefabOverridePath, PrefabOverridePath, OverrideBaseline), MigrationError> {
        let (source, target, from, _) = self.sparse_path(key)?;
        if baseline.schema_version.get() != from || baseline.removed == baseline.value.is_some() {
            return Err(MigrationError::Message(format!(
                "inconsistent baseline for {key}"
            )));
        }
        let value = baseline
            .value
            .as_ref()
            .map(|raw| self.replacement(key, raw, assets).map(|r| r.raw))
            .transpose()?;
        let schema_version = self.schema(target.component())?.version();
        Ok((
            source,
            target,
            OverrideBaseline {
                value,
                removed: baseline.removed,
                schema_version,
            },
        ))
    }

    fn patch(
        &mut self,
        key: &str,
        patch: &RawKeyedListPatch,
        assets: &Assets,
    ) -> Result<(PrefabOverridePath, PrefabOverridePath, u32, u32), MigrationError> {
        let (source, target, from, to) = self.sparse_path(key)?;
        let (new_shape, _) = decode_keyed_list_patch(&target, key, patch, self.new, assets)?;
        if self.input.path_versions.get(source.component()) != Some(&to)
            && self.old.get(source.component().as_str()).is_some()
        {
            let (old_shape, _) = decode_keyed_list_patch(&source, key, patch, self.old, assets)?;
            // Whole-list transforms cannot be applied to sparse edits without their parent list.
            let mut field = source.field().clone();
            for step in self.registry.resolve(source.component(), from, to)? {
                step.remap_sparse(source.component(), &mut field)?;
            }
            if old_shape != new_shape {
                return Err(MigrationError::UnmappedField {
                    type_id: source.component().clone(),
                    path: source.field().clone(),
                });
            }
        }
        Ok((source, target, from, to))
    }

    fn replacement(
        &mut self,
        key: &str,
        raw: &RawRon,
        assets: &Assets,
    ) -> Result<OverrideReplacement, MigrationError> {
        let current = PrefabOverridePath::parse(key, self.new);
        let applied = current.as_ref().is_ok_and(|path| {
            let id = path.component();
            self.new.get(id.as_str()).is_some_and(|schema| {
                self.input.path_versions.get(id) == Some(&schema.version.get())
            })
        });
        let path = if applied {
            current?
        } else {
            PrefabOverridePath::parse(key, self.old).or(current)?
        };
        let id = path.component();
        let to = self.schema(id)?.version.get();
        if applied || path.value_shape(self.old).is_err() {
            decode_override_value(&path, raw, self.new, assets)?;
            return Ok(OverrideReplacement {
                source: path.clone(),
                target: path,
                raw: raw.clone(),
                from: to,
                to,
            });
        }
        let mut value = decode_override_value(&path, raw, self.old, assets)?;
        if let Some(shape) = path.value_shape(self.old)? {
            shape.materialize_defaults(&mut value);
        }
        let (field, from, to) = self.destination(id, path.field(), Some(&mut value))?;
        let target = PrefabOverridePath::new(path.child_path().iter().copied(), id.clone(), field)?;
        let replacement = if decode_override_value(&target, raw, self.new, assets)
            .is_ok_and(|current| same_representation(&current, &value))
        {
            raw.clone()
        } else {
            encode_override_value(&target, &value, self.new, assets)?
        };
        Ok(OverrideReplacement {
            source: path,
            target,
            raw: replacement,
            from,
            to,
        })
    }
}
