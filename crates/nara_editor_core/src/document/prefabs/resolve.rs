use super::*;

impl PrefabLayerTarget {
    pub(super) fn index(self, chain: &[LayerStep<'_>]) -> Result<usize, EditorError> {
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

#[derive(Debug, Clone)]
pub(super) struct LayerStep<'a> {
    pub(super) asset: AssetId,
    document_id: DocumentId,
    pub(super) is_variant: bool,
    pub(super) local_entity: EntityUuid,
    pub(super) relative_child_path: &'a [EntityUuid],
    pub(super) expanded_mount: EntityUuid,
}

impl LayerStep<'_> {
    pub(super) fn outermost_asset(&self, chain: &[LayerStep<'_>]) -> AssetId {
        chain
            .iter()
            .find(|s| s.expanded_mount == self.expanded_mount)
            .map_or(self.asset, |s| s.asset)
    }

    pub(super) fn nested_path(&self) -> &[EntityUuid] {
        self.relative_child_path
            .strip_prefix(&[self.local_entity])
            .unwrap_or(self.relative_child_path)
    }
}

pub(super) fn variant_base<'a>(
    scene: &'a SceneDocument,
    library: &'a Library,
) -> Option<&'a SceneDocument> {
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

pub(super) fn resolved_root_for_variant(
    scene: &SceneDocument,
    library: &Library,
) -> Option<EntityUuid> {
    variant_base(scene, library)?
        .entities
        .iter()
        .find(|row| row.parent.is_none())
        .map(|row| row.id)
}

pub(super) fn resolve_variant_expanded_entity<'a>(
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

pub(super) fn resolve_consumer_entity<'a>(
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

pub(in crate::document) fn resolve_consumer_value(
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

pub(super) fn target_row<'a>(
    scene: &'a SceneDocument,
    projection: Option<&'a ExpandedScene>,
    entity: EntityUuid,
) -> Result<&'a SceneEntity, EditorError> {
    row(projection.map_or(scene, |p| &p.document), entity).ok_or(EditorError::MissingEntity(entity))
}

/// History replay and save ordering must compare the same values as Apply.
pub(in crate::document) fn applied_value_with_catalog(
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

pub(super) fn resolve_layer_chain<'a>(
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

pub(super) fn source_path(chain: &[LayerStep<'_>]) -> Vec<(AssetId, DocumentId, EntityUuid)> {
    chain
        .iter()
        .map(|step| (step.asset, step.document_id, step.local_entity))
        .collect()
}

pub(in crate::document) fn override_source_path(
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

pub(super) fn relative_entity<'a>(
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

pub(super) fn has_local_component(entity: &SceneEntity, component: &ComponentTypeId) -> bool {
    entity.components.contains_key(component)
        || entity
            .prefab
            .as_ref()
            .is_some_and(|mount| mount.added_components.contains_key(component))
}

pub(in crate::document) fn expand_strict(
    scene: &SceneDocument,
    self_asset: Option<AssetId>,
    prefabs: &Library,
    registry: &EditorRegistry,
) -> Result<Option<Arc<ExpandedScene>>, EditorError> {
    let catalog = registry.draft_catalog();
    let expanded =
        expand_resolving_for_asset(scene, self_asset, catalog, |asset| prefabs.get(&asset))?;
    // Sparse overrides are serialized as raw fields. Check the resulting components,
    // including inherited companion fields, against the authoring draft catalog before
    // accepting a persisted version (cook-blocking collider drafts surface via CookDiagnostic).
    let document = expanded.as_ref().map_or(scene, |view| &view.document);
    for row in &document.entities {
        for (id, record) in &row.components {
            if let Some(schema) = catalog.get(id.as_str())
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

pub(in crate::document) fn expand_preview(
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

pub(in crate::document) fn expand_with_asset(
    scene: &SceneDocument,
    self_asset: Option<AssetId>,
    prefabs: &Library,
    registry: &EditorRegistry,
) -> Result<Option<Arc<ExpandedScene>>, EditorError> {
    expand_resolving_for_asset(scene, self_asset, registry.draft_catalog(), |asset| {
        prefabs.get(&asset)
    })
}

pub(in crate::document) fn expand_resolving<'a>(
    scene: &SceneDocument,
    registry: &EditorRegistry,
    load: impl FnMut(AssetId) -> Option<&'a SceneDocument>,
) -> Result<Option<Arc<ExpandedScene>>, EditorError> {
    expand_resolving_for_asset(scene, None, registry.draft_catalog(), load)
}

pub(in crate::document) fn expand_resolving_for_asset<'a>(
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
    crate::document::validate_domains(
        expanded.as_ref().map_or(scene, |view| &view.document),
        catalog,
    )?;
    Ok(expanded)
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
pub(super) enum OverrideOwner {
    Mount(usize),
    Variant,
}

impl OverrideOwner {
    pub(super) fn resolve(scene: &SceneDocument, instance: EntityUuid) -> Option<Self> {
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

    pub(super) fn mount_at(scene: &SceneDocument, index: usize) -> Option<&PrefabInstance> {
        let rows = scene
            .variant
            .as_ref()
            .map_or(&scene.entities, |v| &v.added_children);
        rows.get(index)?.prefab.as_ref()
    }

    pub(super) fn is_variant(scene: &SceneDocument, instance: EntityUuid) -> bool {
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

pub(in crate::document) fn projection(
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

pub(in crate::document) fn row(scene: &SceneDocument, id: EntityUuid) -> Option<&SceneEntity> {
    row_index(scene, id)
        .map(|index| &scene.entities[index])
        .or_else(|| scene.entities.iter().find(|row| row.id == id))
}

/// A missing mount identifies the variant's inheritance edge.
pub(in crate::document) fn prefab_edges(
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

pub(in crate::document) fn authored_rows(
    scene: &SceneDocument,
) -> impl Iterator<Item = &SceneEntity> {
    scene
        .entities
        .iter()
        .chain(scene.variant.iter().flat_map(|v| &v.added_children))
}
