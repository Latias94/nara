use std::{collections::BTreeMap, path::Path};

use nara_core::{AssetId, DocumentId, EntityUuid};
use nara_reflect::{ComponentSchemaCatalog, ComponentValue};
use nara_scene::authoring::{
    SceneAssetRecord, SceneComponent, SceneDocument, SceneDocumentError, SceneEntity,
    prefab::{ExpandedScene, PrefabOverrideError, PrefabOverridePath},
};

use super::{
    CaptureComparison, CaptureError, CompactScene, LiveCapabilities, LiveEntityAddress,
    LiveFieldAddress, LiveFieldDiff3Way, LiveFieldSample, LiveSceneInstanceId,
    PlayBaselineSnapshot, PlayError, PlayProvenance, PrefabOrigin,
};
use crate::EditorSession;

impl PlayBaselineSnapshot {
    pub fn from_scene(mut scene: SceneDocument) -> Self {
        let prefab_origins = take_prefab_origins(&mut scene);
        let entities = scene
            .entities
            .iter()
            .enumerate()
            .map(|(index, row)| (row.id, index))
            .collect();
        Self {
            scene,
            entities,
            instance: None,
            mounted_asset: None,
            schemas: None,
            prefab_origins,
        }
    }

    /// Captures a resolved document and its schema defaults before launching a runtime.
    pub fn for_launch(
        scene: SceneDocument,
        schemas: ComponentSchemaCatalog,
        mounted_asset: Option<AssetId>,
    ) -> Self {
        let mut baseline = Self::from_scene(scene);
        baseline.schemas = Some(schemas);
        baseline.mounted_asset = mounted_asset;
        baseline
    }

    pub(in crate::play) fn write_scene(&self, path: &Path) -> Result<(), SceneDocumentError> {
        let schemas = self
            .schemas
            .as_ref()
            .map_or(&[][..], ComponentSchemaCatalog::components);
        self.scene.write_with(path, schemas)
    }

    /// Constructs a pure-data baseline when the caller already knows the launched instance.
    /// Use [`Self::for_instance_with_schemas`] to retain the defaults of the launch schema.
    pub fn for_instance(scene: SceneDocument, epoch: u64, instance: LiveSceneInstanceId) -> Self {
        let mut baseline = Self::from_scene(scene);
        baseline.instance = Some((epoch, instance));
        baseline
    }

    /// Constructs a bound baseline with the schemas used for the launch snapshot.
    pub fn for_instance_with_schemas(
        scene: SceneDocument,
        schemas: ComponentSchemaCatalog,
        epoch: u64,
        instance: LiveSceneInstanceId,
    ) -> Self {
        let mut baseline = Self::for_launch(scene, schemas, None);
        baseline.instance = Some((epoch, instance));
        baseline
    }

    pub fn document_id(&self) -> DocumentId {
        self.scene.id
    }

    pub fn mounted_asset(&self) -> Option<AssetId> {
        self.mounted_asset
    }

    pub(super) fn check_sample_epoch(&self, sample: &LiveFieldSample) -> Result<(), CaptureError> {
        if self
            .instance
            .is_some_and(|(epoch, _)| epoch == sample.stamp.session_epoch)
        {
            Ok(())
        } else {
            Err(CaptureError::ProvenanceMismatch)
        }
    }

    pub fn provenance(&self, entity: EntityUuid) -> Option<PlayProvenance> {
        let (session_epoch, instance) = self.instance?;
        self.entities
            .contains_key(&entity)
            .then_some(PlayProvenance {
                session_epoch,
                target: LiveEntityAddress { instance, entity },
            })
    }

    pub(super) fn bind_main_scene(&mut self, capabilities: &LiveCapabilities) {
        if capabilities.protocol_version == super::PLAY_BRIDGE_PROTOCOL_VERSION
            && self.instance.is_none()
            && let Some(main) = capabilities.main_scene
            && self.mounted_asset.is_none_or(|asset| main.asset == asset)
            && capabilities
                .startup_document
                .map_or(self.mounted_asset == Some(main.asset), |document| {
                    document == self.document_id()
                })
        {
            self.mounted_asset = Some(main.asset);
            self.instance = Some((capabilities.stamp.session_epoch, main.instance));
        }
    }

    /// Borrow an authored launch value without cloning the component or indexing the scene again.
    pub fn field_value(
        &self,
        entity: EntityUuid,
        component: &nara_reflect::ComponentTypeId,
        path: &nara_reflect::ComponentFieldPath,
    ) -> Option<&ComponentValue> {
        let row = self.scene.entities.get(*self.entities.get(&entity)?)?;
        let record = row.components.get(component)?;
        let value = record.value()?;
        if let Ok(found) = value.get_path(path) {
            return Some(found);
        }
        let schemas = self.schemas.as_ref()?.components();
        let schema = &schemas[schemas.binary_search_by(|s| s.id().cmp(component)).ok()?];
        if let Ok(resolved) = value.resolve_path_with_schema(path, schema)
            && let Ok(found) = value.get_path(&resolved)
        {
            return Some(found);
        }
        let field = schema.field_at_path(path)?;
        let tail = path.segments().strip_prefix(field.path().segments())?;
        let default = field.default_value()?;
        let tail_path = nara_reflect::ComponentFieldPath::new(tail.iter().cloned());
        if let Ok(found) = default.get_path(&tail_path) {
            return Some(found);
        }
        let resolved_tail = default
            .resolve_path_with_shape(&tail_path, field.shape())
            .ok()?;
        default.get_path(&resolved_tail).ok()
    }

    pub fn compared_values(
        &self,
        authoring: &EditorSession,
        sample: &LiveFieldSample,
    ) -> Result<(ComponentValue, ComponentValue), CaptureError> {
        CaptureComparison::new(self, authoring)?.values(sample)
    }

    pub fn diff(
        &self,
        authoring: &EditorSession,
        sample: &LiveFieldSample,
    ) -> Result<LiveFieldDiff3Way, CaptureError> {
        let (baseline, current) = self.compared_values(authoring, sample)?;
        Ok(LiveFieldDiff3Way::compare(&baseline, sample, &current))
    }
}

impl LiveFieldSample {
    pub fn is_transform_rotation(&self) -> bool {
        self.field.component.as_str() == "nara.Transform"
            && self.field.path == nara_reflect::ComponentFieldPath::from_fields(["rotation"])
    }
    /// Match the subtraction performed by shift_roots. Adding the offset back
    /// can lose low bits even when the runtime never edited the translation.
    pub(super) fn matches_authored(&self, authored: &ComponentValue) -> bool {
        let Some(origin) = self.translation.as_ref().and_then(|sample| sample.origin) else {
            return self.equivalent(&self.value, authored);
        };
        let raw = self.runtime_value();
        let matches = |a: &ComponentValue, b: &ComponentValue, offset: f64| {
            a.as_f64()
                .zip(b.as_f64())
                .is_some_and(|(a, b)| f64::from(a as f32 - offset as f32) == b)
        };
        let axes = ["x", "y", "z"];
        if let [_, nara_reflect::ComponentFieldPathSegment::Field(axis)] =
            self.field.path.segments()
        {
            return axes
                .iter()
                .position(|name| *name == axis)
                .is_some_and(|i| matches(authored, raw, origin[i]));
        }
        axes.into_iter().zip(origin).all(|(axis, offset)| {
            authored
                .get(axis)
                .zip(raw.get(axis))
                .is_some_and(|(a, b)| matches(a, b, offset))
        })
    }

    pub(super) fn for_capture(&self, current: &ComponentValue) -> std::borrow::Cow<'_, Self> {
        let mut result = std::borrow::Cow::Borrowed(self);
        // A changed vector may still contain untouched axes that lost precision.
        if self.field.path.top_level_field() == Some("translation")
            && self
                .translation
                .as_ref()
                .is_some_and(|s| s.origin.is_some())
        {
            for axis in ["x", "y", "z"] {
                if let Some(value) = current.get(axis)
                    && self.value.get(axis) != Some(value)
                    && let Some(leaf) = self.leaf(nara_reflect::ComponentFieldPath::from_fields([
                        "translation",
                        axis,
                    ]))
                    && leaf.matches_authored(value)
                    && let Ok(slot) = result
                        .to_mut()
                        .value
                        .get_path_mut(&nara_reflect::ComponentFieldPath::from_fields([axis]))
                {
                    *slot = value.clone();
                }
            }
        }
        result
    }

    pub(super) fn equivalent(&self, a: &ComponentValue, b: &ComponentValue) -> bool {
        if a == b {
            return true;
        }
        if !self.is_transform_rotation() {
            return false;
        }
        let orientation = |value: &ComponentValue| {
            let axis = |name| value.get(name)?.as_f64().map(|v| v as f32);
            nara_core::Vec4::new(axis("x")?, axis("y")?, axis("z")?, axis("w")?).try_normalize()
        };
        orientation(a)
            .zip(orientation(b))
            .is_some_and(|(a, b)| a.abs_diff_eq(b, 1e-6) || a.abs_diff_eq(-b, 1e-6))
    }
}

impl LiveFieldDiff3Way {
    pub fn compare(
        baseline: &ComponentValue,
        live: &LiveFieldSample,
        authoring: &ComponentValue,
    ) -> Self {
        match (
            live.matches_authored(baseline),
            live.equivalent(authoring, baseline),
            live.matches_authored(authoring),
        ) {
            (true, true, _) => Self::Unchanged,
            (false, true, _) => Self::LiveOnlyChanged,
            (true, false, _) => Self::AuthoringOnlyChanged,
            (false, false, true) => Self::ConvergedSameValue,
            (false, false, false) => Self::ConflictBothChanged,
        }
    }
}

pub(super) fn override_path(
    field: &LiveFieldAddress,
) -> Result<PrefabOverridePath, PrefabOverrideError> {
    PrefabOverridePath::new([], field.component.clone(), field.path.clone())
}

fn index_entities(scene: &SceneDocument) -> BTreeMap<EntityUuid, &SceneEntity> {
    scene.entities.iter().map(|row| (row.id, row)).collect()
}

impl<'a> CompactScene<'a> {
    pub(super) fn new(scene: &'a SceneDocument, schemas: &'a ComponentSchemaCatalog) -> Self {
        Self {
            probe: SceneDocument {
                assets: scene.assets.clone(),
                ..SceneDocument::new(scene.id)
            },
            schemas,
            rows: index_entities(scene),
            values: BTreeMap::new(),
        }
    }

    fn spatial_parent(
        &self,
        field: &LiveFieldAddress,
    ) -> Result<super::SpatialParent, CaptureError> {
        let mut id = field.target.entity;
        for _ in 0..self.rows.len() {
            let row = self.rows.get(&id).ok_or(CaptureError::ProvenanceMismatch)?;
            let Some(parent) = row.parent else {
                return Ok(super::SpatialParent::Root);
            };
            let ancestor = self
                .rows
                .get(&parent)
                .ok_or(CaptureError::ProvenanceMismatch)?;
            if ancestor.components.contains_key(&field.component) {
                return Ok(super::SpatialParent::Entity(parent));
            }
            id = parent;
        }
        Err(CaptureError::ProvenanceMismatch)
    }

    fn record(&self, field: &LiveFieldAddress) -> Option<&'a SceneComponent> {
        self.rows
            .get(&field.target.entity)?
            .components
            .get(&field.component)
    }

    pub(super) fn field(
        &mut self,
        field: &LiveFieldAddress,
    ) -> Result<Option<ComponentValue>, CaptureError> {
        let Some(record) = self.record(field) else {
            return Ok(None);
        };
        let values = self.values.entry(field.target.entity).or_default();
        if !values.contains_key(&field.component) {
            let schemas = self.schemas.components();
            let schema = schemas
                .binary_search_by(|schema| schema.id().cmp(&field.component))
                .ok()
                .map(|index| &schemas[index])
                .filter(|schema| schema.version() == record.version())
                .ok_or(CaptureError::StaleSchema)?;
            let value = record.value().ok_or(CaptureError::StaleSchema)?;
            let mut row = SceneEntity::new(field.target.entity, "Field sample");
            row.components.insert(
                field.component.clone(),
                SceneComponent::known(record.version(), schema.with_defaults(value.clone())?),
            );
            self.probe.entities.clear();
            self.probe.entities.push(row);
            let schema = std::slice::from_ref(schema);
            let mut normalized =
                SceneDocument::parse_with(&self.probe.to_ron_with(schema)?, schema)?;
            let Some(value) = normalized
                .entities
                .pop()
                .and_then(|mut row| row.components.remove(&field.component))
                .and_then(|record| record.value().cloned())
            else {
                return Err(CaptureError::StaleSchema);
            };
            values.insert(field.component.clone(), value);
        }
        let schemas = self.schemas.components();
        let schema = schemas
            .binary_search_by(|schema| schema.id().cmp(&field.component))
            .ok()
            .map(|index| &schemas[index]);
        Ok(match schema {
            Some(schema) => values[&field.component]
                .read_path_with_schema(&field.path, schema)
                .ok(),
            None => values[&field.component].read_path(&field.path).ok(),
        })
    }
}

impl<'a> CaptureComparison<'a> {
    pub(super) fn new(
        baseline: &'a PlayBaselineSnapshot,
        authoring: &'a EditorSession,
    ) -> Result<Self, CaptureError> {
        let source = authoring.document().scene();
        if source.id != baseline.document_id() {
            return Err(CaptureError::DocumentMismatch);
        }
        let expanded = authoring.expanded_scene();
        let origins = match expanded {
            Some(expanded) => prefab_origins(source, authoring.prefab_sources(), expanded)
                .ok_or(CaptureError::ProvenanceMismatch)?,
            None => BTreeMap::new(),
        };
        let schemas = authoring.registry().catalog();
        Ok(Self {
            baseline,
            source: index_entities(source),
            origins,
            snapshot_values: CompactScene::new(
                &baseline.scene,
                baseline.schemas.as_ref().unwrap_or(schemas),
            ),
            current_values: CompactScene::new(authoring.preview_scene(), schemas),
            unresolved_prefabs: expanded.is_none()
                && (source.variant.is_some()
                    || source.entities.iter().any(|row| row.prefab.is_some())),
            is_variant: source.variant.is_some(),
        })
    }

    pub(super) fn values(
        &mut self,
        sample: &LiveFieldSample,
    ) -> Result<(ComponentValue, ComponentValue), CaptureError> {
        let field = &sample.field;
        let entity = field.target.entity;
        if self.baseline.provenance(entity)
            != Some(PlayProvenance {
                session_epoch: sample.stamp.session_epoch,
                target: field.target,
            })
        {
            return Err(CaptureError::ProvenanceMismatch);
        }
        let origin = self.baseline.prefab_origins.get(&entity);
        let mount = origin.map_or(entity, |origin| origin.mount);
        if self.unresolved_prefabs
            && (self.is_variant
                || self
                    .source
                    .get(&mount)
                    .is_some_and(|row| row.prefab.is_some()))
        {
            return Err(CaptureError::UnresolvedPrefab);
        }
        if self.origins.get(&entity) != origin {
            return Err(CaptureError::ProvenanceMismatch);
        }
        let baseline = self
            .snapshot_values
            .record(field)
            .ok_or(CaptureError::MissingBaselineField)?;
        let current = self
            .current_values
            .record(field)
            .ok_or(CaptureError::MissingAuthoringField)?;
        if baseline.version() != current.version() {
            return Err(CaptureError::StaleSchema);
        }
        if field.is_translation() {
            let launched = self.snapshot_values.spatial_parent(field)?;
            if self.current_values.spatial_parent(field)? != launched
                || sample
                    .translation
                    .as_ref()
                    .is_some_and(|sample| sample.spatial_parent != launched)
            {
                return Err(CaptureError::ProvenanceMismatch);
            }
        }
        let path = override_path(field)?;
        if matches!(
            path.value_shape(self.current_values.schemas),
            Err(PrefabOverrideError::UnknownField | PrefabOverrideError::MissingSchema(_))
        ) {
            return Err(CaptureError::StaleSchema);
        }
        let baseline = self
            .snapshot_values
            .field(field)?
            .ok_or(CaptureError::MissingBaselineField)?;
        let current = self
            .current_values
            .field(field)?
            .ok_or(CaptureError::MissingAuthoringField)?;
        Ok((baseline, current))
    }
}

/// Resolves a prefab (including `PrefabVariant` inheritance chains whose root lives in
/// `base_prefab` rather than `document.entities`) into its effective root UUID and local row map.
fn resolve_prefab_structure<'a>(
    asset: AssetId,
    prefabs: &'a BTreeMap<AssetId, SceneDocument>,
) -> Option<(EntityUuid, BTreeMap<EntityUuid, &'a SceneEntity>)> {
    use std::collections::BTreeSet;
    let mut visited = BTreeSet::from([asset]);
    let mut layers = Vec::new();
    let mut current = prefabs.get(&asset)?;
    while let Some(variant) = &current.variant {
        if layers.len() >= nara_scene::authoring::prefab::MAX_PREFAB_VARIANT_DEPTH
            || !visited.insert(variant.base_prefab)
        {
            return None;
        }
        layers.push(variant);
        current = prefabs.get(&variant.base_prefab)?;
    }
    let root = current.entities.iter().find(|row| row.parent.is_none())?.id;
    let mut rows: BTreeMap<EntityUuid, &'a SceneEntity> =
        current.entities.iter().map(|row| (row.id, row)).collect();
    for variant in layers.into_iter().rev() {
        let mut children = BTreeMap::<EntityUuid, Vec<EntityUuid>>::new();
        for (&id, row) in &rows {
            if let Some(parent) = row.parent {
                children.entry(parent).or_default().push(id);
            }
        }
        let mut pending: Vec<EntityUuid> = variant.removed_children.iter().copied().collect();
        let mut removed = BTreeSet::new();
        while let Some(id) = pending.pop() {
            if id == root {
                return None;
            }
            if removed.insert(id)
                && let Some(sub) = children.remove(&id)
            {
                pending.extend(sub);
            }
        }
        rows.retain(|id, _| !removed.contains(id));
        for added in &variant.added_children {
            rows.insert(added.id, added);
        }
    }
    Some((root, rows))
}

pub(in crate::play) fn prefab_origins(
    source: &SceneDocument,
    prefabs: &BTreeMap<AssetId, SceneDocument>,
    expanded: &ExpandedScene,
) -> Option<BTreeMap<EntityUuid, PrefabOrigin>> {
    let mut mounts: BTreeMap<EntityUuid, AssetId> = source
        .entities
        .iter()
        .filter_map(|row| Some((row.id, row.prefab.as_ref()?.asset)))
        .collect();
    // If `source` itself is a `PrefabVariant`, resolve its effective root and mounted children from
    // `base_prefab` + `added_children` - `removed_children`.
    let mut variant_root_asset = None;
    if let Some(variant) = &source.variant {
        let (base_root, base_rows) = resolve_prefab_structure(variant.base_prefab, prefabs)?;
        variant_root_asset = Some((base_root, variant.base_prefab));
        let mut children = BTreeMap::<EntityUuid, Vec<EntityUuid>>::new();
        for (&id, row) in &base_rows {
            if let Some(parent) = row.parent {
                children.entry(parent).or_default().push(id);
            }
        }
        let mut pending: Vec<EntityUuid> = variant.removed_children.iter().copied().collect();
        let mut removed = std::collections::BTreeSet::new();
        while let Some(id) = pending.pop() {
            if id == base_root {
                return None;
            }
            if removed.insert(id)
                && let Some(sub) = children.remove(&id)
            {
                pending.extend(sub);
            }
        }
        for (&id, row) in &base_rows {
            if !removed.contains(&id)
                && let Some(mount) = &row.prefab
            {
                mounts.insert(id, mount.asset);
            }
        }
        for added in &variant.added_children {
            if let Some(mount) = &added.prefab {
                mounts.insert(added.id, mount.asset);
            }
        }
    }

    let mut indices = BTreeMap::<AssetId, (EntityUuid, BTreeMap<EntityUuid, &SceneEntity>)>::new();
    expanded
        .provenance
        .iter()
        .map(|(&entity, origin)| {
            let mut asset = match mounts.get(&origin.instance).copied() {
                Some(asset) => asset,
                None if variant_root_asset.is_some_and(|(root, _)| root == origin.instance) => {
                    variant_root_asset.unwrap().1
                }
                None => return None,
            };
            let mut path = origin.child_path.iter();
            let mut chain = Vec::new();
            loop {
                let (root, rows) = match indices.entry(asset) {
                    std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::btree_map::Entry::Vacant(entry) => {
                        entry.insert(resolve_prefab_structure(asset, prefabs)?)
                    }
                };
                let id = path.next().copied().unwrap_or(*root);
                let row = rows.get(&id)?;
                chain.push((asset, id));
                if let Some(nested) = &row.prefab {
                    if chain.len() >= nara_scene::authoring::prefab::MAX_PREFAB_DEPTH {
                        return None;
                    }
                    asset = nested.asset;
                } else {
                    return path.next().is_none().then_some((
                        entity,
                        PrefabOrigin {
                            mount: origin.instance,
                            chain,
                        },
                    ));
                }
            }
        })
        .collect()
}

const PREFAB_ORIGIN_ALIAS: &str = "__nara_play_origin_v1:";
const PREFAB_ORIGIN_HINT: &str = "play-prefab-origin";

// The frozen shell passes a flat SceneDocument between flattening and launch. Keep its source
// coordinates in snapshot-only aliases and strip them before writing the child's scene.
pub(in crate::play) fn attach_prefab_origins(
    scene: &mut SceneDocument,
    origins: &BTreeMap<EntityUuid, PrefabOrigin>,
) -> Result<(), PlayError> {
    if scene
        .assets
        .keys()
        .any(|alias| alias.starts_with(PREFAB_ORIGIN_ALIAS))
    {
        return Err(PlayError::PrefabProvenance);
    }
    for (entity, origin) in origins {
        let encoded = ron::to_string(&(entity, origin)).map_err(|_| PlayError::PrefabProvenance)?;
        scene.assets.insert(
            format!("{PREFAB_ORIGIN_ALIAS}{encoded}"),
            SceneAssetRecord {
                id: origin.chain.first().ok_or(PlayError::PrefabProvenance)?.0,
                hint: nara_core::vfs::VfsPath::new(PREFAB_ORIGIN_HINT)
                    .map_err(|_| PlayError::PrefabProvenance)?,
            },
        );
    }
    Ok(())
}

fn take_prefab_origins(scene: &mut SceneDocument) -> BTreeMap<EntityUuid, PrefabOrigin> {
    let mut origins = BTreeMap::new();
    scene.assets.retain(|alias, asset| {
        let Some(encoded) = alias.strip_prefix(PREFAB_ORIGIN_ALIAS) else {
            return true;
        };
        if asset.hint.as_str() == PREFAB_ORIGIN_HINT
            && let Ok((entity, origin)) = ron::from_str::<(EntityUuid, PrefabOrigin)>(encoded)
            && origin
                .chain
                .first()
                .is_some_and(|&(source, _)| source == asset.id)
        {
            origins.insert(entity, origin);
            return false;
        }
        true
    });
    origins
}
