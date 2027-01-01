use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use nara_core::{AssetId, DocumentId, EntityUuid};
use nara_reflect::{
    ComponentCapability, ComponentFieldPath, ComponentFieldPathError, ComponentFieldPathSegment,
    ComponentPropertyKey, ComponentSchema, ComponentSchemaCatalog, ComponentTypeId, ComponentValue,
    ComponentValueShape, KeyedListPatch, validate_component_value,
};
use nara_scene::authoring::{
    OverrideBaseline, PrefabInstance, RawKeyedListPatch, RawRon, SceneAssetRecord, SceneComponent,
    SceneDocument, SceneEntity,
    prefab::{
        ExpandedScene, MAX_PREFAB_VARIANT_DEPTH, PrefabOverrideError, PrefabOverridePath,
        PrefabVariant, capture_override_baseline, compose_keyed_list_patches,
        decode_keyed_list_patch, decode_override_value, encode_keyed_list_patch,
        encode_override_value, expand_prefab_variant_for_editor, expand_prefabs_for_editor,
    },
};

use super::{EditorError, EditorSession, edits::authored_index, row_index, row_mut};
use crate::{EditorRegistry, collider};

mod apply;
mod destination;
mod overrides;
mod revert;

use destination::set_record_field;
pub(super) use destination::{Destination, remove_component, set_component};
use overrides::{store_keyed_list_patch_into_maps, write_override_into_maps};
use revert::clear_applied_overrides;
pub(super) use revert::{revert, revert_to_layer};

type Library = BTreeMap<AssetId, SceneDocument>;

/// Target layer in a prefab hierarchy for Apply-to-Source or Revert-to-Layer operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PrefabLayerTarget {
    /// Target the immediate mounted prefab asset or immediate `base_prefab` of a variant.
    Immediate,
    /// Target a specific ancestor prefab asset in the mount/variant inheritance chain.
    Asset(AssetId),
    /// Target the deepest concrete root base prefab declaring the target entity/component.
    RootBase,
}

impl PrefabLayerTarget {
    fn index(self, chain: &[LayerStep<'_>]) -> Result<usize, EditorError> {
        match self {
            Self::Immediate => Ok(0),
            Self::RootBase => Ok(chain.len().saturating_sub(1)),
            Self::Asset(asset) => chain
                .iter()
                .position(|step| step.asset == asset)
                .ok_or(EditorError::MissingPrefab(asset)),
        }
    }
}

/// An Inspector action bound to the exact authored override it displayed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrefabFieldOverride {
    document: DocumentId,
    asset: AssetId,
    pub instance: EntityUuid,
    pub address: String,
    path: PrefabOverridePath,
    pub raw: RawRon,
}

impl PrefabFieldOverride {
    pub fn path(&self) -> &PrefabOverridePath {
        &self.path
    }

    pub fn includes_geometry(&self) -> bool {
        collider::discriminator(self.path.component(), self.path.field())
    }

    pub fn prefab_id(&self) -> AssetId {
        self.asset
    }
}

#[derive(Debug, Clone)]
struct LayerStep<'a> {
    asset: AssetId,
    document_id: DocumentId,
    is_variant: bool,
    local_entity: EntityUuid,
    relative_child_path: &'a [EntityUuid],
    expanded_mount: EntityUuid,
}

pub(super) struct PreparedMultiLayerApply {
    pub(super) target_asset: AssetId,
    pub(super) target_after: SceneDocument,
    pub(super) intermediate_updates: Vec<(AssetId, SceneDocument)>,
    pub(super) consumer_after: SceneDocument,
    pub(super) path: PrefabOverridePath,
    pub(super) target_source: Vec<(AssetId, DocumentId, EntityUuid)>,
    pub(super) expected: ComponentValue,
}

impl EditorSession {
    pub fn prefab_sources(&self) -> &BTreeMap<AssetId, SceneDocument> {
        &self.prefabs
    }

    pub fn is_inherited_entity(&self, entity: EntityUuid) -> bool {
        if let Some(variant) = &self.document.scene.variant {
            return !variant.added_children.iter().any(|row| row.id == entity);
        }
        self.projection
            .expanded()
            .and_then(|scene| scene.provenance.get(&entity))
            .is_some_and(|origin| !origin.child_path.is_empty())
    }

    pub fn prefab_overrides(&self, entity: EntityUuid) -> Vec<PrefabFieldOverride> {
        self.overrides_for(entity).unwrap_or_default()
    }

    fn overrides_for(&self, entity: EntityUuid) -> Option<Vec<PrefabFieldOverride>> {
        let expanded = self.expanded_scene()?;
        let scene = &self.document.scene;
        let origin = expanded.provenance.get(&entity);
        let instance = origin.map_or(entity, |o| o.instance);
        let (instance, asset, child_path) = match OverrideOwner::resolve(scene, instance)? {
            OverrideOwner::Mount(index) => {
                let mount = OverrideOwner::mount_at(scene, index)?;
                (instance, mount.asset, Cow::Borrowed(&origin?.child_path))
            }
            OverrideOwner::Variant => {
                let root = resolved_root_for_variant(scene, &self.prefabs)?;
                (
                    root,
                    scene.variant.as_ref()?.base_prefab,
                    Cow::Owned(variant_relative_path(expanded, root, entity)),
                )
            }
        };
        let overrides = consumer_overrides(scene, instance, asset)?;
        Some(
            overrides
                .iter()
                .filter_map(|(address, raw)| {
                    let path = self.parse_override(instance, expanded, address).ok()?;
                    (path.child_path() == child_path.as_slice()).then(|| PrefabFieldOverride {
                        document: scene.id,
                        asset,
                        instance,
                        address: address.clone(),
                        path,
                        raw: raw.clone(),
                    })
                })
                .collect(),
        )
    }

    fn parse_override(
        &self,
        instance: EntityUuid,
        expanded: &ExpandedScene,
        address: &str,
    ) -> Result<PrefabOverridePath, EditorError> {
        let scene = &self.document.scene;
        let path = OverrideScope::consumer(scene, expanded, instance)
            .parse(address, self.registry.catalog())?;
        if OverrideOwner::is_variant(scene, instance)
            && resolve_variant_expanded_entity(expanded, instance, path.child_path()).is_none()
        {
            return Err(EditorError::StalePrefabOverride);
        }
        Ok(path)
    }

    pub fn can_apply_to_prefab(&self, edit: &PrefabFieldOverride) -> bool {
        if self.abandoned_gesture().is_some() {
            return self
                .snapshot_for_background()
                .is_ok_and(|s| s.editable_override(edit).is_ok());
        }
        !self.gesture_active() && self.editable_override(edit).is_ok()
    }

    fn editable_override(
        &self,
        edit: &PrefabFieldOverride,
    ) -> Result<(&ExpandedScene, PrefabOverridePath, ComponentValue), EditorError> {
        let scene = &self.document.scene;
        matching_override(scene, edit)?;
        let expanded = self
            .expanded_scene()
            .ok_or(EditorError::StalePrefabOverride)?;
        let path = self.parse_override(edit.instance, expanded, &edit.address)?;
        check_editable_field(self.registry.editable(path.component())?, path.field())?;
        let value = resolve_consumer_value(
            scene,
            expanded,
            edit.instance,
            &path,
            self.registry.catalog(),
        )?;
        Ok((expanded, path, value))
    }
}

impl LayerStep<'_> {
    fn outermost_asset(&self, chain: &[LayerStep<'_>]) -> AssetId {
        chain
            .iter()
            .find(|s| s.expanded_mount == self.expanded_mount)
            .map_or(self.asset, |s| s.asset)
    }

    fn nested_path(&self) -> &[EntityUuid] {
        self.relative_child_path
            .strip_prefix(&[self.local_entity])
            .unwrap_or(self.relative_child_path)
    }
}

fn variant_base<'a>(scene: &'a SceneDocument, library: &'a Library) -> Option<&'a SceneDocument> {
    let mut visited = BTreeSet::new();
    let mut current = scene;
    let mut depth = 0;
    while let Some(variant) = &current.variant {
        if depth >= MAX_PREFAB_VARIANT_DEPTH || !visited.insert(variant.base_prefab) {
            return None;
        }
        depth += 1;
        current = library.get(&variant.base_prefab)?;
    }
    Some(current)
}

fn resolved_root_for_variant(scene: &SceneDocument, library: &Library) -> Option<EntityUuid> {
    variant_base(scene, library)?
        .entities
        .iter()
        .find(|row| row.parent.is_none())
        .map(|row| row.id)
}

fn resolve_variant_expanded_entity<'a>(
    expanded: &'a ExpandedScene,
    root: EntityUuid,
    child_path: &[EntityUuid],
) -> Option<&'a SceneEntity> {
    match child_path {
        [] => row(&expanded.document, root),
        [first] => row(&expanded.document, *first),
        [mount, rest @ ..] => expanded.resolve_target(*mount, rest),
    }
}

fn resolve_consumer_entity<'a>(
    scene: &SceneDocument,
    expanded: &'a ExpandedScene,
    instance: EntityUuid,
    child_path: &[EntityUuid],
) -> Option<&'a SceneEntity> {
    if OverrideOwner::is_variant(scene, instance) {
        resolve_variant_expanded_entity(expanded, instance, child_path)
    } else {
        expanded.resolve_target(instance, child_path)
    }
}

pub(super) fn resolve_consumer_value(
    scene: &SceneDocument,
    expanded: &ExpandedScene,
    instance: EntityUuid,
    path: &PrefabOverridePath,
    catalog: &nara_reflect::ComponentSchemaCatalog,
) -> Result<ComponentValue, EditorError> {
    if OverrideOwner::is_variant(scene, instance) {
        let target = resolve_variant_expanded_entity(expanded, instance, path.child_path())
            .ok_or(EditorError::StalePrefabOverride)?;
        let record = target
            .components
            .get(path.component())
            .ok_or(EditorError::StalePrefabOverride)?;
        let value = record.value().ok_or(EditorError::StalePrefabOverride)?;
        let schema = catalog
            .components()
            .iter()
            .find(|s| s.id() == path.component());
        return Ok(if let Some(schema) = schema {
            value.read_path_with_schema(path.field(), schema)?
        } else {
            value.read_path(path.field())?
        });
    }
    Ok(expanded.resolve_override_with_schema(instance, path, catalog)?)
}

fn target_row<'a>(
    scene: &'a SceneDocument,
    projection: Option<&'a ExpandedScene>,
    entity: EntityUuid,
) -> Result<&'a SceneEntity, EditorError> {
    row(projection.map_or(scene, |p| &p.document), entity).ok_or(EditorError::MissingEntity(entity))
}

/// History replay and save ordering must compare the same values as Apply.
pub(super) fn applied_value_with_catalog(
    scene: &SceneDocument,
    expanded: &ExpandedScene,
    instance: EntityUuid,
    path: &PrefabOverridePath,
    catalog: &nara_reflect::ComponentSchemaCatalog,
) -> Result<ComponentValue, EditorError> {
    if collider::discriminator(path.component(), path.field()) {
        let record = resolve_consumer_entity(scene, expanded, instance, path.child_path())
            .and_then(|r| r.components.get(path.component()))
            .and_then(SceneComponent::value)
            .ok_or(EditorError::StalePrefabOverride)?;
        return Ok(collider::geometry(path.component(), record));
    }
    resolve_consumer_value(scene, expanded, instance, path, catalog)
}

fn resolve_layer_chain<'a>(
    consumer: &SceneDocument,
    library: &Library,
    instance: EntityUuid,
    mut asset: AssetId,
    path: &'a PrefabOverridePath,
) -> Result<Vec<LayerStep<'a>>, EditorError> {
    let mut remaining = path.child_path();
    let mut expanded_mount = instance;
    let mut chain = Vec::new();
    let mut visited = BTreeSet::new();
    let stale = || EditorError::PrefabApplyTargetChanged;
    loop {
        if !visited.insert(asset) || chain.len() >= MAX_PREFAB_VARIANT_DEPTH + 16 {
            return Err(stale());
        }
        let document = library
            .get(&asset)
            .ok_or(EditorError::MissingPrefab(asset))?;
        let step = |local_entity| LayerStep {
            asset,
            document_id: document.id,
            is_variant: document.variant.is_some(),
            local_entity,
            relative_child_path: remaining,
            expanded_mount,
        };
        // Inheritance preserves the address. Only a locally authored mount
        // consumes its child segment and enters another entity namespace.
        let (entity, consumed, root_mount) = if let Some(variant) = &document.variant {
            let added = remaining
                .first()
                .and_then(|id| variant.added_children.iter().find(|r| r.id == *id));
            let Some(added) = added else {
                let root = resolved_root_for_variant(document, library).ok_or_else(stale)?;
                chain.push(step(remaining.first().copied().unwrap_or(root)));
                asset = variant.base_prefab;
                continue;
            };
            (added, true, false)
        } else {
            let root = document
                .entities
                .iter()
                .find(|r| r.parent.is_none())
                .ok_or_else(stale)?;
            let child = remaining
                .first()
                .and_then(|&id| row(document, id))
                .filter(|r| r.id != root.id || r.prefab.is_some());
            let entity = child.unwrap_or(root);
            (entity, child.is_some(), entity.id == root.id)
        };
        chain.push(step(entity.id));
        if consumed {
            remaining = &remaining[1..];
        }
        if remaining.is_empty() && has_local_component(entity, path.component()) {
            return Ok(chain);
        }
        asset = entity.prefab.as_ref().ok_or_else(stale)?.asset;
        if consumed && !root_mount {
            expanded_mount =
                if expanded_mount == instance && OverrideOwner::is_variant(consumer, instance) {
                    entity.id
                } else {
                    nara_scene::authoring::prefab::child_id(expanded_mount, entity.id)
                        .ok_or_else(stale)?
                };
        }
    }
}

fn source_path(chain: &[LayerStep<'_>]) -> Vec<(AssetId, DocumentId, EntityUuid)> {
    chain
        .iter()
        .map(|step| (step.asset, step.document_id, step.local_entity))
        .collect()
}

pub(super) fn override_source_path(
    consumer: &SceneDocument,
    library: &Library,
    instance: EntityUuid,
    asset: AssetId,
    path: &PrefabOverridePath,
) -> Result<Vec<(AssetId, DocumentId, EntityUuid)>, EditorError> {
    Ok(source_path(&resolve_layer_chain(
        consumer, library, instance, asset, path,
    )?))
}

fn relative_entity<'a>(
    doc: &'a SceneDocument,
    expanded: Option<&'a ExpandedScene>,
    path: &[EntityUuid],
) -> Option<&'a SceneEntity> {
    let view = expanded.map_or(doc, |e| &e.document);
    match path {
        [] => view.entities.iter().find(|r| r.parent.is_none()),
        [id] => row(view, *id),
        [mount, rest @ ..] => expanded?.resolve_target(*mount, rest),
    }
}

fn has_local_component(entity: &SceneEntity, component: &ComponentTypeId) -> bool {
    entity.components.contains_key(component)
        || entity
            .prefab
            .as_ref()
            .is_some_and(|mount| mount.added_components.contains_key(component))
}

pub(super) fn expand_strict(
    scene: &SceneDocument,
    self_asset: Option<AssetId>,
    prefabs: &Library,
    registry: &EditorRegistry,
) -> Result<Option<Arc<ExpandedScene>>, EditorError> {
    let catalog = registry.catalog();
    let expanded =
        expand_resolving_for_asset(scene, self_asset, catalog, |asset| prefabs.get(&asset))?;
    // Sparse overrides are serialized as raw fields. Check the resulting components,
    // including inherited companion fields, before accepting a persisted version.
    let document = expanded.as_ref().map_or(scene, |view| &view.document);
    for row in &document.entities {
        for (id, record) in &row.components {
            if let Some(schema) = registry.schema(id)
                && schema.has_value_validator()
                && record.version() == schema.version()
                && let Some(value) = record.value()
            {
                validate_component_value(schema, value)?;
            }
        }
    }
    Ok(expanded)
}

pub(super) fn expand_preview(
    scene: &SceneDocument,
    prefabs: &Library,
    registry: &EditorRegistry,
) -> Result<Option<Arc<ExpandedScene>>, EditorError> {
    let self_asset = prefabs
        .iter()
        .find(|(_, doc)| doc.id == scene.id)
        .map(|(&asset, _)| asset);
    expand_with_asset(scene, self_asset, prefabs, registry)
}

pub(super) fn expand_with_asset(
    scene: &SceneDocument,
    self_asset: Option<AssetId>,
    prefabs: &Library,
    registry: &EditorRegistry,
) -> Result<Option<Arc<ExpandedScene>>, EditorError> {
    expand_resolving_for_asset(scene, self_asset, registry.draft_catalog(), |asset| {
        prefabs.get(&asset)
    })
}

pub(super) fn expand_resolving<'a>(
    scene: &SceneDocument,
    registry: &EditorRegistry,
    load: impl FnMut(AssetId) -> Option<&'a SceneDocument>,
) -> Result<Option<Arc<ExpandedScene>>, EditorError> {
    expand_resolving_for_asset(scene, None, registry.draft_catalog(), load)
}

pub(super) fn expand_resolving_for_asset<'a>(
    scene: &SceneDocument,
    self_asset: Option<AssetId>,
    catalog: &ComponentSchemaCatalog,
    mut load: impl FnMut(AssetId) -> Option<&'a SceneDocument>,
) -> Result<Option<Arc<ExpandedScene>>, EditorError> {
    let load = |asset| {
        load(asset)
            .cloned()
            .ok_or(EditorError::MissingPrefab(asset))
    };
    let expanded = if scene.variant.is_some() {
        let asset = self_asset
            .or_else(|| AssetId::try_from_uuid(scene.id.as_uuid()).ok())
            .ok_or(EditorError::StalePrefabOverride)?;
        Some(Arc::new(expand_prefab_variant_for_editor(
            asset, scene, catalog, load,
        )?))
    } else if scene.entities.iter().any(|row| row.prefab.is_some()) {
        Some(Arc::new(expand_prefabs_for_editor(scene, catalog, load)?))
    } else {
        None
    };
    super::validate_domains(
        expanded.as_ref().map_or(scene, |view| &view.document),
        catalog,
    )?;
    Ok(expanded)
}

pub(super) fn declare_asset(
    assets: &mut BTreeMap<String, SceneAssetRecord>,
    asset: SceneAssetRecord,
) {
    if assets.values().any(|entry| entry.id == asset.id) {
        return;
    }
    let filename = asset.hint.as_str().rsplit('/').next().unwrap_or("asset");
    let base = filename
        .split_once('.')
        .map_or(filename, |(stem, _)| stem)
        .replace(|c: char| !c.is_ascii_alphanumeric() && c != '_', "_");
    let base = if base.is_empty() { "asset" } else { &base };
    let mut key = base.to_owned();
    let mut suffix = 2;
    while assets.contains_key(&key) {
        key = format!("{base}_{suffix}");
        suffix += 1;
    }
    assets.insert(key, asset);
}

pub(super) fn known<'a>(
    component: &ComponentTypeId,
    record: &'a SceneComponent,
    schema: &ComponentSchema,
) -> Result<&'a ComponentValue, EditorError> {
    record
        .value()
        .filter(|_| record.version() == schema.version())
        .ok_or_else(|| EditorError::ReadOnlyComponent(component.clone()))
}

/// Checks the schema access policy for an authoring field path.
pub fn check_editable_field(
    schema: &ComponentSchema,
    path: &ComponentFieldPath,
) -> Result<(), EditorError> {
    let permitted = schema
        .fields()
        .iter()
        .filter(|field| path.segments().starts_with(field.path().segments()))
        .max_by_key(|field| field.path().segments().len())
        .is_some_and(|field| field.has_capability(ComponentCapability::Edit));
    if !permitted {
        return Err(EditorError::ReadOnlyField(path.clone()));
    }
    Ok(())
}

pub(crate) fn variant_relative_path(
    expanded: &ExpandedScene,
    root: EntityUuid,
    entity: EntityUuid,
) -> Vec<EntityUuid> {
    if entity == root {
        Vec::new()
    } else if let Some(origin) = expanded.provenance.get(&entity) {
        if origin.instance == root {
            origin.child_path.clone()
        } else {
            let mut cp = vec![origin.instance];
            cp.extend(origin.child_path.iter().copied());
            cp
        }
    } else {
        vec![entity]
    }
}

/// Index into the authored rows of this document (added children for a variant).
/// Inherited mounts have no local row, so their edits belong to the variant itself.
enum OverrideOwner {
    Mount(usize),
    Variant,
}

impl OverrideOwner {
    fn resolve(scene: &SceneDocument, instance: EntityUuid) -> Option<Self> {
        if let Some(variant) = &scene.variant {
            return match variant.added_children.iter().position(|r| r.id == instance) {
                Some(index) => variant.added_children[index]
                    .prefab
                    .as_ref()
                    .map(|_| Self::Mount(index)),
                None => Some(Self::Variant),
            };
        }
        let index = authored_index(scene, instance).ok()?;
        scene.entities[index]
            .prefab
            .as_ref()
            .map(|_| Self::Mount(index))
    }

    fn mount_at(scene: &SceneDocument, index: usize) -> Option<&PrefabInstance> {
        let rows = scene
            .variant
            .as_ref()
            .map_or(&scene.entities, |v| &v.added_children);
        rows.get(index)?.prefab.as_ref()
    }

    fn is_variant(scene: &SceneDocument, instance: EntityUuid) -> bool {
        matches!(Self::resolve(scene, instance), Some(Self::Variant))
    }
}

pub(crate) fn authored_mount(
    scene: &SceneDocument,
    instance: EntityUuid,
) -> Option<&PrefabInstance> {
    let OverrideOwner::Mount(index) = OverrideOwner::resolve(scene, instance)? else {
        return None;
    };
    OverrideOwner::mount_at(scene, index)
}

/// A mount addresses references in its own namespace. A variant stores base-relative paths.
#[derive(Clone, Copy)]
enum OverrideScope<'a> {
    Document,
    Mount(&'a ExpandedScene, EntityUuid),
}

impl<'a> OverrideScope<'a> {
    fn consumer(scene: &SceneDocument, expanded: &'a ExpandedScene, instance: EntityUuid) -> Self {
        if OverrideOwner::is_variant(scene, instance) {
            Self::Document
        } else {
            Self::Mount(expanded, instance)
        }
    }

    fn parse(
        self,
        address: &str,
        catalog: &ComponentSchemaCatalog,
    ) -> Result<PrefabOverridePath, PrefabOverrideError> {
        match self {
            Self::Document => PrefabOverridePath::parse(address, catalog),
            Self::Mount(expanded, id) => expanded.parse_override(id, address, catalog),
        }
    }

    fn remap_in_place(self, value: &mut ComponentValue) -> Result<(), EditorError> {
        let Self::Mount(expanded, id) = self else {
            return Ok(());
        };
        remap_references(value, &mut |reference| {
            expanded
                .override_entity_reference(id, reference)
                .ok_or(EditorError::PrefabReferenceScope(reference))
        })
    }

    fn remap(self, value: &ComponentValue) -> Result<Cow<'_, ComponentValue>, EditorError> {
        if matches!(self, Self::Document) {
            return Ok(Cow::Borrowed(value));
        }
        let mut mapped = value.clone();
        self.remap_in_place(&mut mapped)?;
        Ok(Cow::Owned(mapped))
    }

    fn remap_patch(self, patch: &KeyedListPatch) -> Result<Cow<'_, KeyedListPatch>, EditorError> {
        if matches!(self, Self::Document) {
            return Ok(Cow::Borrowed(patch));
        }
        let mut mapped = patch.clone();
        for value in mapped.insert.iter_mut().map(|item| &mut item.value).chain(
            mapped
                .patch
                .values_mut()
                .flat_map(|fields| fields.values_mut()),
        ) {
            self.remap_in_place(value)?;
        }
        Ok(Cow::Owned(mapped))
    }
}

struct OverrideMaps<'a> {
    overrides: &'a mut BTreeMap<String, RawRon>,
    override_baselines: &'a mut BTreeMap<String, OverrideBaseline>,
    keyed_list_patches: &'a mut BTreeMap<String, RawKeyedListPatch>,
}

impl<'a> OverrideMaps<'a> {
    fn variant(v: &'a mut PrefabVariant) -> Self {
        Self {
            overrides: &mut v.overrides,
            override_baselines: &mut v.override_baselines,
            keyed_list_patches: &mut v.keyed_list_patches,
        }
    }
    fn mount(m: &'a mut PrefabInstance) -> Self {
        Self {
            overrides: &mut m.overrides,
            override_baselines: &mut m.override_baselines,
            keyed_list_patches: &mut m.keyed_list_patches,
        }
    }
    fn consumer(scene: &'a mut SceneDocument, instance: EntityUuid) -> Result<Self, EditorError> {
        match OverrideOwner::resolve(scene, instance).ok_or(EditorError::StalePrefabOverride)? {
            OverrideOwner::Mount(index) => {
                let rows = scene
                    .variant
                    .as_mut()
                    .map_or(&mut scene.entities, |v| &mut v.added_children);
                let mount = rows[index]
                    .prefab
                    .as_mut()
                    .ok_or(EditorError::NotPrefabInstance(instance))?;
                Ok(Self::mount(mount))
            }
            OverrideOwner::Variant => scene
                .variant
                .as_mut()
                .map(Self::variant)
                .ok_or(EditorError::StalePrefabOverride),
        }
    }
    fn remove(&mut self, address: &str) {
        self.overrides.remove(address);
        self.override_baselines.remove(address);
    }
}

#[derive(Clone, Copy)]
struct OverrideContext<'a> {
    scope: OverrideScope<'a>,
    catalog: &'a ComponentSchemaCatalog,
    assets: &'a BTreeMap<String, SceneAssetRecord>,
}

pub(super) fn consumer_overrides(
    scene: &SceneDocument,
    instance: EntityUuid,
    asset: AssetId,
) -> Option<&BTreeMap<String, RawRon>> {
    let (actual, overrides) = match OverrideOwner::resolve(scene, instance)? {
        OverrideOwner::Mount(index) => {
            let mount = OverrideOwner::mount_at(scene, index)?;
            (mount.asset, &mount.overrides)
        }
        OverrideOwner::Variant => {
            let variant = scene.variant.as_ref()?;
            (variant.base_prefab, &variant.overrides)
        }
    };
    (actual == asset).then_some(overrides)
}

pub(super) fn redo_overrides<'a>(
    scene: &'a SceneDocument,
    expanded: &'a ExpandedScene,
    instance: EntityUuid,
    asset: AssetId,
    catalog: &'a ComponentSchemaCatalog,
) -> Result<impl Iterator<Item = PrefabOverridePath> + 'a, EditorError> {
    let scope = OverrideScope::consumer(scene, expanded, instance);
    Ok(consumer_overrides(scene, instance, asset)
        .ok_or(EditorError::PrefabApplyTargetChanged)?
        .keys()
        .filter_map(move |key| scope.parse(key, catalog).ok()))
}

fn matching_override(scene: &SceneDocument, edit: &PrefabFieldOverride) -> Result<(), EditorError> {
    if scene.id != edit.document
        || consumer_overrides(scene, edit.instance, edit.asset)
            .and_then(|overrides| overrides.get(&edit.address))
            != Some(&edit.raw)
    {
        return Err(EditorError::StalePrefabOverride);
    }
    Ok(())
}

pub(super) fn projection(
    scene: &SceneDocument,
    prefabs: &Library,
    registry: &EditorRegistry,
    previous: Option<&Arc<ExpandedScene>>,
    entity: EntityUuid,
) -> Result<Option<Arc<ExpandedScene>>, EditorError> {
    if scene.variant.is_none() && row(scene, entity).is_some_and(|row| row.prefab.is_none()) {
        return Ok(None);
    }
    let expanded = if let Some(previous) = previous {
        Some(Arc::clone(previous))
    } else {
        expand_preview(scene, prefabs, registry)?
    };
    if scene.variant.is_some() {
        return expanded
            .filter(|expanded| row(&expanded.document, entity).is_some())
            .map(Some)
            .ok_or(EditorError::MissingEntity(entity));
    }
    expanded
        .filter(|expanded| expanded.provenance.contains_key(&entity))
        .map(Some)
        .ok_or(EditorError::MissingEntity(entity))
}

pub(super) fn row(scene: &SceneDocument, id: EntityUuid) -> Option<&SceneEntity> {
    row_index(scene, id)
        .map(|index| &scene.entities[index])
        .or_else(|| scene.entities.iter().find(|row| row.id == id))
}

fn instance_mut(
    scene: &mut SceneDocument,
    id: EntityUuid,
) -> Result<&mut PrefabInstance, EditorError> {
    row_mut(scene, id)?
        .prefab
        .as_mut()
        .ok_or(EditorError::NotPrefabInstance(id))
}

pub(super) fn remap_references(
    value: &mut ComponentValue,
    map: &mut impl FnMut(EntityUuid) -> Result<EntityUuid, EditorError>,
) -> Result<(), EditorError> {
    match value {
        ComponentValue::EntityReference(reference) => *reference = map(*reference)?,
        ComponentValue::List(items) => {
            for item in items {
                remap_references(item, map)?;
            }
        }
        ComponentValue::Map(items) => {
            for item in items.values_mut() {
                remap_references(item, map)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn copy_asset_aliases(
    upstream: &mut SceneDocument,
    scene: &SceneDocument,
    value: &ComponentValue,
    shape: Option<&ComponentValueShape>,
) {
    visit_assets(value, shape, &mut |id| {
        if let Some(asset) = scene.assets.values().find(|asset| asset.id == id) {
            declare_asset(&mut upstream.assets, asset.clone());
        }
    });
}

/// A missing mount identifies the variant's inheritance edge.
pub(super) fn prefab_edges(
    scene: &SceneDocument,
) -> impl Iterator<Item = (Option<EntityUuid>, AssetId)> + '_ {
    authored_rows(scene)
        .filter_map(|row| Some((Some(row.id), row.prefab.as_ref()?.asset)))
        .chain(
            scene
                .variant
                .iter()
                .map(|variant| (None, variant.base_prefab)),
        )
}

pub(crate) fn prefab_references(scene: &SceneDocument) -> impl Iterator<Item = AssetId> + '_ {
    prefab_edges(scene).map(|(_, asset)| asset)
}

pub(super) fn authored_rows(scene: &SceneDocument) -> impl Iterator<Item = &SceneEntity> {
    scene
        .entities
        .iter()
        .chain(scene.variant.iter().flat_map(|v| &v.added_children))
}

pub(super) fn visit_override_assets(
    scene: &SceneDocument,
    registry: &EditorRegistry,
    mut visit: impl FnMut(&str, nara_asset::AssetRef),
) -> bool {
    let catalog = registry.catalog();
    let mut complete = true;
    let overrides = authored_rows(scene)
        .filter_map(|row| row.prefab.as_ref().map(|p| &p.overrides))
        .chain(scene.variant.iter().map(|v| &v.overrides));
    for (address, raw) in overrides.flatten() {
        if let Ok(path) = PrefabOverridePath::parse(address, catalog)
            && let Ok(shape) = path.value_shape(catalog)
            && let Ok(value) = decode_override_value(&path, raw, catalog, &scene.assets)
        {
            complete &=
                super::edits::walk_asset_references(&value, shape.as_deref(), &mut |reference| {
                    visit(address, reference);
                    true
                });
        } else {
            complete = false;
        }
    }
    let patches = authored_rows(scene)
        .filter_map(|row| row.prefab.as_ref().map(|p| &p.keyed_list_patches))
        .chain(scene.variant.iter().map(|v| &v.keyed_list_patches));
    for (address, raw_patch) in patches.flatten() {
        if let Ok(path) = PrefabOverridePath::parse(address, catalog)
            && let Ok((list_shape, decoded)) =
                decode_keyed_list_patch(&path, address, raw_patch, catalog, &scene.assets)
        {
            let item_shape = match &list_shape {
                ComponentValueShape::KeyedList { item, .. } => Some(item.as_ref()),
                _ => None,
            };
            for ins in &decoded.insert {
                complete &=
                    super::edits::walk_asset_references(&ins.value, item_shape, &mut |reference| {
                        visit(address, reference);
                        true
                    });
            }
            for fields in decoded.patch.values() {
                for value in fields.values() {
                    complete &=
                        super::edits::walk_asset_references(value, None, &mut |reference| {
                            visit(address, reference);
                            true
                        });
                }
            }
        } else {
            complete = false;
        }
    }
    complete
}

pub(super) fn collect_authored_assets(
    scene: &SceneDocument,
    registry: &EditorRegistry,
    referenced: &mut BTreeSet<AssetId>,
) {
    referenced.extend(prefab_references(scene));
    visit_override_assets(scene, registry, |_, reference| match reference {
        nara_asset::AssetRef::StableId(id) => {
            referenced.insert(id);
        }
        nara_asset::AssetRef::Product(product) => {
            referenced.insert(product.source_id());
        }
        nara_asset::AssetRef::Path(_) => {}
    });
    let mut collect = |id| {
        referenced.insert(id);
    };
    for row in authored_rows(scene) {
        let added = row
            .prefab
            .iter()
            .flat_map(|prefab| &prefab.added_components);
        for (id, record) in row.components.iter().chain(added) {
            let Some(schema) = registry
                .schema(id)
                .filter(|schema| schema.version() == record.version())
            else {
                continue;
            };
            if let Some(value) = record.value() {
                for field in schema.fields() {
                    if let Some(item) = value.get_path(field.path()).ok().or(field.default_value())
                    {
                        visit_assets(item, Some(field.shape()), &mut collect);
                    }
                }
            }
        }
    }
}

fn visit_assets(
    value: &ComponentValue,
    shape: Option<&ComponentValueShape>,
    visit: &mut impl FnMut(AssetId),
) {
    super::edits::walk_asset_references(value, shape, &mut |reference| {
        match reference {
            nara_asset::AssetRef::StableId(id) => visit(id),
            nara_asset::AssetRef::Product(product) => visit(product.source_id()),
            nara_asset::AssetRef::Path(_) => {}
        }
        true
    });
}

#[cfg(test)]
mod tests {
    use nara_asset::{AssetProductRef, AssetRef, ImportedProductId};
    use nara_reflect::{AssetReferenceDemand, encode_asset_reference_value};

    use super::*;

    #[test]
    fn nested_product_references_copy_the_source_alias_to_the_prefab() {
        let mut scene = SceneDocument::new("bcbaa580-417c-4e5b-93ba-dcbe4686c58c".parse().unwrap());
        let source = "26c27aed-2c06-44ce-9432-3317fb04f8d4".parse().unwrap();
        let product =
            ImportedProductId::parse_subproduct("27ce4674-75a9-5770-9a32-cffda4f71946").unwrap();
        let reference = AssetRef::product(AssetProductRef::new(source, product));
        let selection =
            ComponentValue::List(vec![encode_asset_reference_value(&reference).unwrap()]);
        let alias = SceneAssetRecord {
            id: source,
            hint: nara_core::vfs::VfsPath::new("robot.glb").unwrap(),
        };
        scene.assets.insert("r".into(), alias.clone());
        let mut prefab =
            SceneDocument::new("bae91b8d-27b2-4291-962f-7f452ad9b5e4".parse().unwrap());
        let shape = ComponentValueShape::list(ComponentValueShape::asset_ref(
            AssetReferenceDemand::Immediate,
        ));
        copy_asset_aliases(&mut prefab, &scene, &selection, Some(&shape));
        assert_eq!(prefab.assets.values().collect::<Vec<_>>(), [&alias]);
    }
}

#[cfg(test)]
#[test]
fn active_variant_asset_sets_and_omitted_defaults_are_checked_and_visited() {
    use nara_asset::AssetRef;
    use nara_reflect::{
        AssetReferenceDemand, ComponentEnumVariant, ComponentShapeMember,
        encode_asset_reference_value,
    };

    let default_id = "26c27aed-2c06-44ce-9432-3317fb04f8d4".parse().unwrap();
    let selected_id = "bcbaa580-417c-4e5b-93ba-dcbe4686c58c".parse().unwrap();
    let asset = ComponentValueShape::asset_ref(AssetReferenceDemand::Immediate);
    let mut default = ComponentShapeMember::new("default", asset.clone());
    default.default_value = Some(ComponentValue::AssetReference(default_id));
    let selection = ComponentShapeMember::new("selected", ComponentValueShape::set(asset));
    let shape = ComponentValueShape::enum_variants([ComponentEnumVariant {
        name: "Show".into(),
        discriminant: 1,
        payload: Some(ComponentValueShape::record_members([default, selection])),
    }]);
    let value = |asset| {
        ComponentValue::map([(
            "Show",
            ComponentValue::map([("selected", ComponentValue::List(vec![asset]))]),
        )])
    };
    let authored = value(ComponentValue::AssetReference(selected_id));
    assert!(super::edits::contains_compact_assets(&shape, &authored));
    let mut assets = BTreeSet::new();
    visit_assets(&authored, Some(&shape), &mut |id| {
        assets.insert(id);
    });
    assert_eq!(assets, BTreeSet::from([default_id, selected_id]));
    let path = AssetRef::path("unresolved.png").unwrap();
    let authored = value(encode_asset_reference_value(&path).unwrap());
    assert!(!super::edits::contains_compact_assets(&shape, &authored));
}
