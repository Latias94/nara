#[path = "edit_layer.rs"]
pub(super) mod edit_layer;
use super::budget;
use edit_layer::{LayerContext, MountContext, SparseEditLayerRef};
use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    fmt::Display,
    rc::Rc,
};

use nara_core::{AssetId, DocumentId, EntityUuid, vfs::VfsPath};
use nara_reflect::{
    ComponentCodecError, ComponentFieldPath, ComponentFieldPathSegment, ComponentSchema,
    ComponentSchemaCatalog, ComponentShapeErrorKind, ComponentTypeId, ComponentValue,
    ComponentValueShape, KeyedListPatch, Schema, validate_component_value,
};

use crate::{
    AnimationTargetBindings, components::AnimationSource,
    prefab_identity::visit_entity_references_mut,
};

#[cfg(feature = "cook")]
use super::address::is_entity_set;
use super::{
    super::{
        PrefabInstance, RawKeyedListPatch, RawRon, SceneAssetRecord, SceneComponent, SceneDocument,
        SceneDocumentError, SceneEntity, compact::ValueShape,
    },
    ComponentProvenance, DeferredPrefabOverride, EntityIds, EntityTargetMeta, ExpandOptions,
    ExpandedScene, FieldLayerContribution, InstanceEntityIds, MAX_EXPANDED_ENTITIES,
    MAX_PREFAB_DEPTH, PrefabChainId, PrefabEdgeKind, PrefabError, PrefabGraphEdge,
    PrefabOverrideError, PrefabOverridePath, PrefabProvenance, PrefabProvenanceTable,
    PrefabResolverCache,
    address::{
        decode_budgeted_patch, find_schema, keyed_list::KeyedListDescriptor, nested_shape,
        paths_overlap, resolve_set_path, split_target,
    },
    child_id, derive_path,
    variant::{ResolvedPrefabVariant, VariantMountLayer},
};

#[cfg(feature = "cook")]
const MAX_BINDING_PATH_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Default)]
pub(super) struct PrefabGraphStack {
    pub(super) assets: Vec<AssetId>,
    pub(super) edges: Vec<PrefabGraphEdge>,
}

impl PrefabGraphStack {
    pub(super) fn check_edge(
        &self,
        from: AssetId,
        to: AssetId,
        kind: PrefabEdgeKind,
    ) -> Result<(), PrefabError> {
        if let Some(pos) = self.assets.iter().position(|&asset| asset == to) {
            let mut edges = self.edges[pos..].to_vec();
            edges.push(PrefabGraphEdge { from, to, kind });
            if edges.iter().all(|edge| edge.kind == PrefabEdgeKind::Mount) {
                let mut chain = self.assets[pos..].to_vec();
                chain.push(to);
                return Err(PrefabError::Cycle { chain });
            }
            return Err(PrefabError::GraphCycle { edges });
        }
        Ok(())
    }

    pub(super) fn push_root(&mut self, asset: AssetId) {
        self.assets.push(asset);
    }

    pub(super) fn push_edge(&mut self, edge: PrefabGraphEdge) {
        self.edges.push(edge);
        self.assets.push(edge.to);
    }

    pub(super) fn checkpoint(&self) -> (usize, usize) {
        (self.assets.len(), self.edges.len())
    }

    pub(super) fn restore(&mut self, (assets, edges): (usize, usize)) {
        self.assets.truncate(assets);
        self.edges.truncate(edges);
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn expand<E: Display>(
    source: &SceneDocument,
    schemas: &ComponentSchemaCatalog,
    mode: Mode,
    options: ExpandOptions,
    cache: &mut PrefabResolverCache,
    #[cfg(feature = "cook")] mount_bindings: Option<&mut TemplateMountBindings>,
    mut load: impl FnMut(AssetId) -> Result<SceneDocument, E>,
    mut on_dependency: impl FnMut(AssetId),
) -> Result<ExpandedScene, PrefabError> {
    if source.variant.is_some() {
        return Err(PrefabError::invalid_document(
            source.id,
            SceneDocumentError::UnresolvedVariant,
        ));
    }
    let budget = cache.budget();
    budget.charge(budget::document(source))?;
    validate_source(source)?;
    #[cfg(feature = "cook")]
    let standalone = mount_bindings.is_some();
    #[cfg(not(feature = "cook"))]
    let standalone = false;
    let mut expansion = Expansion {
        schemas,
        load: &mut load,
        on_dependency: &mut on_dependency,
        cache,
        mode,
        options,
        stack: PrefabGraphStack::default(),
        mount_depth: 0,
        entities: Vec::new(),
        indices: BTreeMap::new(),
        provenance: BTreeMap::new(),
        provenance_table: PrefabProvenanceTable::default(),
        entity_chains: BTreeMap::new(),
        override_counts: BTreeMap::new(),
        field_provenance: BTreeMap::new(),
        target_metadata: BTreeMap::new(),
        prefab_dependencies: BTreeSet::new(),
        instance_ids: InstanceEntityIds::default(),
        asset_hints: BTreeMap::new(),
        deferred_overrides: Vec::new(),
        animation_targets: source.valid_animation_targets().into_owned(),
        #[cfg(feature = "cook")]
        mount_bindings,
    };
    expansion.collect_hints(source)?;
    let outer = Scope {
        budget,
        document: source.id,
        asset: None,
        schemas,
        ids: if standalone {
            BTreeMap::new()
        } else {
            source
                .entities
                .iter()
                .map(|entity| (entity.id, entity.id))
                .collect()
        },
        parent: None,
        assets: &source.assets,
        animation_index: Cell::new(None),
    };
    let mut ordered: Vec<_> = source.entities.iter().collect();
    ordered.sort_unstable_by_key(|entity| entity.id);
    for entity in ordered {
        let mut root_deps = BTreeSet::new();
        expansion.entity(
            entity,
            entity.id,
            entity.parent,
            &outer,
            None,
            None,
            None,
            &mut root_deps,
        )?;
    }
    expansion.entities.sort_unstable_by_key(|entity| entity.id);
    #[cfg(feature = "cook")]
    if let Some(bindings) = expansion.mount_bindings.as_deref_mut() {
        bindings.canonicalize_sets(source.id, &expansion.entities, schemas)?;
    }
    Ok(ExpandedScene {
        document: SceneDocument {
            id: source.id,
            assets: source.assets.clone(),
            entities: expansion.entities,
            variant: None,
            animation_targets: expansion.animation_targets,
        },
        provenance: expansion.provenance,
        provenance_table: expansion.provenance_table,
        entity_chains: expansion.entity_chains,
        override_counts: expansion.override_counts,
        field_provenance: expansion.field_provenance,
        prefab_dependencies: expansion.prefab_dependencies,
        asset_hints: expansion.asset_hints,
        deferred_overrides: expansion.deferred_overrides,
        instance_ids: expansion.instance_ids,
        target_metadata: expansion.target_metadata,
        authored_ids: outer.ids.into_keys().collect::<BTreeSet<_>>(),
    })
}

/// Expand an open `PrefabVariant` document directly in its local UUID namespace while preserving
/// full variant inheritance edges, override counts, field provenance, and forwarded nested-mount
/// layers.
#[allow(clippy::too_many_arguments)]
pub(super) fn expand_variant<E: Display>(
    variant_asset: AssetId,
    source: &SceneDocument,
    schemas: &ComponentSchemaCatalog,
    mode: Mode,
    options: ExpandOptions,
    cache: &mut PrefabResolverCache,
    mut load: impl FnMut(AssetId) -> Result<SceneDocument, E>,
    mut on_dependency: impl FnMut(AssetId),
) -> Result<ExpandedScene, PrefabError> {
    if source.variant.is_none() {
        cache.begin_request();
        return expand(
            source,
            schemas,
            mode,
            options,
            cache,
            #[cfg(feature = "cook")]
            None,
            load,
            on_dependency,
        );
    }
    let cache = &mut cache.overlay(variant_asset, source, schemas)?;
    let mut initial_deps = BTreeSet::new();
    let mut wrapped_dep = |asset: AssetId| {
        if asset != variant_asset {
            initial_deps.insert(asset);
            on_dependency(asset);
        }
    };
    let resolved = cache.resolve(
        variant_asset,
        schemas,
        (mode, options),
        &PrefabGraphStack::default(),
        &mut load,
        &mut wrapped_dep,
    )?;

    let budget = cache.budget();
    budget.charge(budget::assets(&resolved.document.assets))?;
    let mut stack = PrefabGraphStack::default();
    stack.push_root(variant_asset);
    let mut expansion = Expansion {
        schemas,
        load: &mut load,
        on_dependency: &mut wrapped_dep,
        cache,
        mode,
        options,
        stack,
        mount_depth: 0,
        entities: Vec::new(),
        indices: BTreeMap::new(),
        provenance: BTreeMap::new(),
        provenance_table: PrefabProvenanceTable::default(),
        entity_chains: BTreeMap::new(),
        override_counts: BTreeMap::new(),
        field_provenance: BTreeMap::new(),
        target_metadata: BTreeMap::new(),
        prefab_dependencies: BTreeSet::new(),
        instance_ids: InstanceEntityIds::default(),
        asset_hints: BTreeMap::new(),
        deferred_overrides: Vec::new(),
        animation_targets: resolved.document.valid_animation_targets().into_owned(),
        #[cfg(feature = "cook")]
        mount_bindings: None,
    };
    expansion.collect_hints(&resolved.document)?;
    let outer = Scope {
        budget,
        document: resolved.document.id,
        asset: Some(variant_asset),
        schemas,
        ids: resolved
            .document
            .entities
            .iter()
            .map(|entity| (entity.id, entity.id))
            .collect(),
        parent: None,
        assets: &resolved.document.assets,
        animation_index: Cell::new(None),
    };
    let mut ordered: Vec<_> = resolved.document.entities.iter().collect();
    ordered.sort_unstable_by_key(|entity| entity.id);
    for entity in ordered {
        let mut root_deps = BTreeSet::new();
        let nested_layers = resolved.mount_layers.get(&entity.id).map(Vec::as_slice);
        expansion.entity(
            entity,
            entity.id,
            entity.parent,
            &outer,
            None,
            Some(&resolved),
            nested_layers,
            &mut root_deps,
        )?;
    }
    for deferred in &resolved.deferred_overrides {
        expansion.deferred_overrides.push(DeferredPrefabOverride {
            instance: resolved.root,
            target: deferred.local_target,
            address: deferred.address.clone(),
            component: deferred.component.clone(),
        });
    }
    expansion.entities.sort_unstable_by_key(|entity| entity.id);
    let Expansion {
        entities,
        provenance,
        provenance_table,
        entity_chains,
        override_counts,
        field_provenance,
        mut prefab_dependencies,
        instance_ids,
        asset_hints,
        deferred_overrides,
        animation_targets,
        target_metadata,
        ..
    } = expansion;
    prefab_dependencies.extend(initial_deps);
    prefab_dependencies.extend(resolved.variant_dependencies.iter().copied());
    prefab_dependencies.remove(&variant_asset);
    Ok(ExpandedScene {
        document: SceneDocument {
            id: source.id,
            assets: resolved.document.assets.clone(),
            entities,
            variant: None,
            animation_targets,
        },
        provenance,
        provenance_table,
        entity_chains,
        override_counts,
        field_provenance,
        prefab_dependencies,
        asset_hints,
        deferred_overrides,
        instance_ids,
        target_metadata,
        authored_ids: outer.ids.into_keys().collect::<BTreeSet<_>>(),
    })
}

#[path = "bindings.rs"]
mod bindings;
use bindings::*;
#[cfg(feature = "cook")]
pub use bindings::{TemplateEntityBinding, TemplateMountBindings};
#[path = "scope.rs"]
mod scope;
use scope::Scope;
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Strict,
    Editor,
}

struct Mount {
    id: EntityUuid,
    parent: Option<EntityUuid>,
    provenance: PrefabProvenance,
}

struct Expansion<'a, F, D> {
    schemas: &'a ComponentSchemaCatalog,
    load: &'a mut F,
    on_dependency: &'a mut D,
    cache: &'a mut PrefabResolverCache,
    mode: Mode,
    options: ExpandOptions,
    stack: PrefabGraphStack,
    mount_depth: usize,
    entities: Vec<SceneEntity>,
    indices: BTreeMap<EntityUuid, usize>,
    provenance: BTreeMap<EntityUuid, PrefabProvenance>,
    provenance_table: PrefabProvenanceTable,
    entity_chains: BTreeMap<EntityUuid, PrefabChainId>,
    override_counts: BTreeMap<EntityUuid, u32>,
    field_provenance: BTreeMap<EntityUuid, BTreeMap<ComponentTypeId, ComponentProvenance>>,
    target_metadata: BTreeMap<EntityUuid, EntityTargetMeta>,
    prefab_dependencies: BTreeSet<AssetId>,
    instance_ids: InstanceEntityIds,
    asset_hints: BTreeMap<AssetId, VfsPath>,
    deferred_overrides: Vec<DeferredPrefabOverride>,
    animation_targets: AnimationTargetBindings,
    #[cfg(feature = "cook")]
    mount_bindings: Option<&'a mut TemplateMountBindings>,
}

impl<F, D, E> Expansion<'_, F, D>
where
    E: Display,
    F: FnMut(AssetId) -> Result<SceneDocument, E>,
    D: FnMut(AssetId),
{
    fn collect_hints(&mut self, document: &SceneDocument) -> Result<(), PrefabError> {
        for asset in document.assets.values() {
            if let Entry::Vacant(slot) = self.asset_hints.entry(asset.id) {
                self.cache.budget().charge(64 + asset.hint.as_str().len())?;
                slot.insert(asset.hint.clone());
            }
        }
        Ok(())
    }

    fn resolve_prefab(
        &mut self,
        asset: AssetId,
        deps_out: &mut BTreeSet<AssetId>,
    ) -> Result<Rc<ResolvedPrefabVariant>, PrefabError> {
        let mut observed = BTreeSet::new();
        let resolved = self.cache.resolve(
            asset,
            self.schemas,
            (self.mode, self.options),
            &self.stack,
            self.load,
            &mut |dep| {
                observed.insert(dep);
            },
        )?;
        for dep in observed {
            self.prefab_dependencies.insert(dep);
            deps_out.insert(dep);
            (self.on_dependency)(dep);
        }
        self.collect_hints(&resolved.document)?;
        Ok(resolved)
    }

    #[allow(clippy::too_many_arguments)]
    fn entity(
        &mut self,
        entity: &SceneEntity,
        id: EntityUuid,
        parent: Option<EntityUuid>,
        scope: &Scope<'_>,
        provenance: Option<PrefabProvenance>,
        declaring_source: Option<&ResolvedPrefabVariant>,
        extra_mount_layers: Option<&[VariantMountLayer]>,
        deps_out: &mut BTreeSet<AssetId>,
    ) -> Result<(), PrefabError> {
        scope.budget.charge(budget::row(entity) + 256)?;
        if let Some(instance) = &entity.prefab {
            let mount = Mount {
                id,
                parent,
                provenance: provenance.unwrap_or_else(|| PrefabProvenance {
                    instance: id,
                    child_path: Vec::new(),
                }),
            };
            let checkpoint = self.stack.checkpoint();
            // Push any variant prefix from the declaring prefab down to the asset that authored
            // this mount entity so mixed `Variant -> Mount -> ...` cycles retain exact edges.
            if let Some(source) = declaring_source
                && let Some(&declaring_asset) = source.declaring_assets.get(&entity.id)
            {
                for &edge in source.edges_to_declaring(declaring_asset) {
                    self.stack.check_edge(edge.from, edge.to, edge.kind)?;
                    self.stack.push_edge(edge);
                }
            }
            if let Some(&from) = self.stack.assets.last() {
                self.stack
                    .check_edge(from, instance.asset, PrefabEdgeKind::Mount)?;
            }
            if self.mount_depth == MAX_PREFAB_DEPTH {
                self.stack.restore(checkpoint);
                return Err(PrefabError::DepthLimit {
                    asset: instance.asset,
                    limit: MAX_PREFAB_DEPTH,
                });
            }
            if let Some(&from) = self.stack.assets.last() {
                self.stack.push_edge(PrefabGraphEdge {
                    from,
                    to: instance.asset,
                    kind: PrefabEdgeKind::Mount,
                });
            } else {
                self.stack.push_root(instance.asset);
            }
            self.mount_depth += 1;
            let result = (|| {
                let mut child_deps = BTreeSet::new();
                let source = self.resolve_prefab(instance.asset, &mut child_deps)?;
                self.instance(
                    entity,
                    instance,
                    mount,
                    scope,
                    &source,
                    extra_mount_layers.unwrap_or(&[]),
                    &mut child_deps,
                )?;
                self.cache
                    .record_transitive_dependencies(instance.asset, &child_deps)?;
                deps_out.extend(child_deps);
                Ok(())
            })();
            self.mount_depth -= 1;
            self.stack.restore(checkpoint);
            return result;
        }
        if self.entities.len() == MAX_EXPANDED_ENTITIES {
            return Err(PrefabError::EntityLimit {
                limit: MAX_EXPANDED_ENTITIES,
            });
        }
        if self.indices.insert(id, self.entities.len()).is_some() {
            return Err(PrefabError::EntityCollision { entity: id });
        }
        let components = entity
            .components
            .iter()
            .map(|(component, record)| {
                #[cfg(feature = "cook")]
                let mut fields = FieldBindings::new();
                #[cfg(feature = "cook")]
                let trace = self
                    .mount_bindings
                    .as_deref_mut()
                    .map(|bindings| bindings.component_trace(&mut fields));
                let record = scope.component(
                    entity.id,
                    component,
                    record,
                    None,
                    #[cfg(feature = "cook")]
                    trace,
                )?;
                #[cfg(feature = "cook")]
                if let Some(bindings) = self.mount_bindings.as_deref_mut() {
                    bindings.replace(id, component, fields);
                }
                Ok((component.clone(), record))
            })
            .collect::<Result<_, PrefabError>>()?;
        if entity
            .components
            .keys()
            .any(|component| component.as_str() == AnimationSource::COMPONENT_ID)
        {
            scope.bind_animation(&mut self.animation_targets, id, None)?;
        }
        self.entities.push(SceneEntity {
            id,
            name: entity.name.clone(),
            parent,
            components,
            prefab: None,
        });
        if provenance.is_some() || declaring_source.is_some() {
            let chain_len =
                self.stack.edges.len() + declaring_source.map_or(0, |src| src.variant_edges.len());
            scope.budget.charge(
                chain_len * size_of::<PrefabGraphEdge>() * 2
                    + self.mount_depth * size_of::<AssetId>(),
            )?;
            let mut full_edges = self.stack.edges.clone();
            let declaring_asset = declaring_source
                .and_then(|src| src.declaring_assets.get(&entity.id).copied())
                .or(scope.asset);
            if let (Some(src), Some(decl)) = (declaring_source, declaring_asset) {
                full_edges.extend_from_slice(src.edges_to_declaring(decl));
            }
            let chain_id = self.provenance_table.intern(full_edges);
            self.entity_chains.insert(id, chain_id);
            if let Some(src) = declaring_source {
                if let Some(&count) = src.variant_override_counts.get(&entity.id)
                    && count > 0
                {
                    *self.override_counts.entry(id).or_insert(0) += count;
                }
                if self.options.include_field_provenance
                    && let Some(comp_layers) = src.variant_field_layers.get(&entity.id)
                {
                    scope.budget.charge(budget::provenance(comp_layers))?;
                    let entity_prov = self.field_provenance.entry(id).or_default();
                    for (comp_id, fields) in comp_layers {
                        let comp_prov = entity_prov.entry(comp_id.clone()).or_default();
                        for (field_key, contribs) in fields {
                            comp_prov
                                .fields
                                .entry(field_key.clone())
                                .or_default()
                                .extend(contribs.iter().cloned());
                        }
                    }
                }
            }
            let document = declaring_source
                .zip(declaring_asset)
                .and_then(|(src, asset)| src.declaring_documents.get(&asset).copied())
                .unwrap_or(scope.document);
            self.target_metadata.insert(
                id,
                EntityTargetMeta {
                    declaring_asset,
                    document,
                    source_uuid: entity.id,
                    chain_id: Some(chain_id),
                    reference_scope: scope.asset_chain(),
                },
            );
            if let Some(origin) = provenance {
                self.provenance.insert(id, origin);
            }
        } else {
            self.target_metadata.insert(
                id,
                EntityTargetMeta {
                    declaring_asset: None,
                    document: scope.document,
                    source_uuid: entity.id,
                    chain_id: None,
                    reference_scope: Vec::new(),
                },
            );
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn instance(
        &mut self,
        entity: &SceneEntity,
        instance: &PrefabInstance,
        mount: Mount,
        enclosing: &Scope<'_>,
        source: &ResolvedPrefabVariant,
        extra_mount_layers: &[VariantMountLayer],
        deps_out: &mut BTreeSet<AssetId>,
    ) -> Result<(), PrefabError> {
        enclosing.budget.charge(
            source.document.entities.len()
                * (64 + mount.provenance.child_path.len() * size_of::<EntityUuid>()),
        )?;
        let mut ids = BTreeMap::new();
        for row in &source.document.entities {
            let instance_id = if row.id == source.root {
                mount.id
            } else {
                child_id(mount.id, row.id).ok_or(PrefabError::InvalidDerivedId {
                    instance: mount.id,
                    child: row.id,
                })?
            };
            ids.insert(row.id, instance_id);
        }
        let scope = Scope {
            budget: enclosing.budget.clone(),
            document: source.document.id,
            asset: Some(instance.asset),
            schemas: self.schemas,
            ids,
            parent: Some(enclosing),
            assets: &source.document.assets,
            animation_index: Cell::new(None),
        };
        let start = self.entities.len();
        for row in &source.document.entities {
            let mut provenance = mount.provenance.clone();
            if row.id != source.root {
                provenance.child_path.push(row.id);
            }
            let parent = row
                .parent
                .map_or(mount.parent, |parent| scope.ids.get(&parent).copied());
            let nested_layers = source.mount_layers.get(&row.id).map(Vec::as_slice);
            self.entity(
                row,
                scope.ids[&row.id],
                parent,
                &scope,
                Some(provenance),
                Some(source),
                nested_layers,
                deps_out,
            )?;
        }
        for deferred in &source.deferred_overrides {
            if let Some(&target_id) = scope.ids.get(&deferred.local_target) {
                scope
                    .budget
                    .charge(96 + deferred.address.len() + deferred.component.as_str().len())?;
                self.deferred_overrides.push(DeferredPrefabOverride {
                    instance: mount.id,
                    target: target_id,
                    address: deferred.address.clone(),
                    component: deferred.component.clone(),
                });
            }
        }
        let root_index = self.indices[&mount.id];
        let root = &mut self.entities[root_index];
        if !entity.name.is_empty() {
            root.name.clone_from(&entity.name);
        }
        for component in &instance.removed_components {
            root.components.remove(component);
            #[cfg(feature = "cook")]
            if let Some(bindings) = self.mount_bindings.as_deref_mut() {
                bindings.remove_component(mount.id, component);
            }
            if component.as_str() == AnimationSource::COMPONENT_ID {
                self.animation_targets.players.remove(&mount.id);
                #[cfg(feature = "cook")]
                if let Some(bindings) = self.mount_bindings.as_deref_mut() {
                    bindings.animation.remove(&mount.id);
                }
            }
        }
        for (component, record) in entity.components.iter().chain(&instance.added_components) {
            if instance.removed_components.contains(component) {
                return Err(PrefabError::AddRemoveConflict {
                    instance: mount.id,
                    component: component.clone(),
                });
            }
            let Entry::Vacant(entry) = root.components.entry(component.clone()) else {
                return Err(PrefabError::DuplicateComponent {
                    instance: mount.id,
                    component: component.clone(),
                });
            };
            #[cfg(feature = "cook")]
            let trace = self
                .mount_bindings
                .as_deref_mut()
                .map(|bindings| bindings.trace(mount.id, component));
            entry.insert(enclosing.component(
                entity.id,
                component,
                record,
                Some(&scope),
                #[cfg(feature = "cook")]
                trace,
            )?);
            if component.as_str() == AnimationSource::COMPONENT_ID {
                enclosing.bind_animation(&mut self.animation_targets, mount.id, Some(&scope))?;
                #[cfg(feature = "cook")]
                if let Some(bindings) = self.mount_bindings.as_deref_mut() {
                    bindings.animation.insert(mount.id);
                }
            }
        }
        // Apply this mount's own overrides and keyed_list_patches first.
        self.apply_edit_layer(
            mount.id,
            start,
            instance.into(),
            enclosing.assets,
            enclosing.asset,
            PrefabEdgeKind::Mount,
            enclosing,
            &scope,
        )?;
        // Apply any forwarded variant layers targeting this mount, in base -> derived order.
        for layer in extra_mount_layers {
            self.apply_edit_layer(
                mount.id,
                start,
                SparseEditLayerRef {
                    overrides: &layer.overrides,
                    override_baselines: &BTreeMap::new(),
                    keyed_list_patches: &layer.keyed_list_patches,
                },
                &layer.assets,
                Some(layer.asset),
                PrefabEdgeKind::Variant,
                enclosing,
                &scope,
            )?;
        }
        self.instance_ids
            .record_completed(mount.id, instance.asset, scope.ids);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_edit_layer(
        &mut self,
        instance_id: EntityUuid,
        start: usize,
        layer: SparseEditLayerRef<'_>,
        declaring_assets: &BTreeMap<String, SceneAssetRecord>,
        layer_asset: Option<AssetId>,
        layer_kind: PrefabEdgeKind,
        enclosing: &Scope<'_>,
        prefab: &Scope<'_>,
    ) -> Result<(), PrefabError> {
        enclosing.budget.charge(budget::layer(layer))?;
        let groups = layer.group(|address, _| {
            let invalid = |source| override_error(instance_id, address, source);
            let (ids, tail) = split_target(address).map_err(invalid)?;
            let index = derive_path(instance_id, &ids)
                .and_then(|id| self.indices.get(&id).copied())
                .filter(|i| *i >= start)
                .ok_or_else(|| invalid(PrefabOverrideError::MissingTarget))?;
            let path =
                PrefabOverridePath::parse_target(ids, tail, self.schemas, &self.entities[index])
                    .map_err(invalid)?;
            Ok::<_, PrefabError>(Some((index, path)))
        })?;
        for ((index, component), group) in groups {
            let target = &mut self.entities[index];
            let target_id = target.id;
            let record = target.components.get_mut(&component).ok_or_else(|| {
                override_error(
                    instance_id,
                    group.first(),
                    PrefabOverrideError::MissingComponent(component.clone()),
                )
            })?;
            if matches!(record, SceneComponent::Unknown(_)) && self.mode != Mode::Strict {
                group
                    .check_declared_paths()
                    .map_err(|(a, e)| override_error(instance_id, a, e))?;
                self.deferred_overrides
                    .extend(group.addresses().map(|address| DeferredPrefabOverride {
                        instance: instance_id,
                        target: target_id,
                        address: address.to_owned(),
                        component: component.clone(),
                    }));
                continue;
            }
            let context = LayerContext {
                budget: &enclosing.budget,
                schemas: self.schemas,
                assets: declaring_assets,
                asset: layer_asset,
                kind: layer_kind,
                mount_semantics: true,
                provenance: self.options.include_field_provenance.then(|| {
                    &mut self
                        .field_provenance
                        .entry(target_id)
                        .or_default()
                        .entry(component.clone())
                        .or_default()
                        .fields
                }),
            };
            let mount = MountContext {
                enclosing,
                prefab,
                #[cfg(feature = "cook")]
                bindings: self.mount_bindings.as_deref_mut(),
            };
            let count = group.apply_inner(
                target_id,
                &component,
                record,
                context,
                Some(mount),
                |a, e| override_error(instance_id, a, e),
                std::convert::identity,
            )?;
            *self.override_counts.entry(target_id).or_default() += count;
            if component.as_str() == AnimationSource::COMPONENT_ID {
                enclosing.bind_animation(&mut self.animation_targets, target_id, Some(prefab))?;
                #[cfg(feature = "cook")]
                if let Some(bindings) = self.mount_bindings.as_deref_mut() {
                    bindings.animation.insert(target_id);
                }
            }
        }
        Ok(())
    }
}

fn override_error(instance: EntityUuid, address: &str, source: PrefabOverrideError) -> PrefabError {
    PrefabError::Override {
        instance,
        address: address.to_owned(),
        source,
    }
}

fn validate_source(document: &SceneDocument) -> Result<(), PrefabError> {
    if document.entities.len() > MAX_EXPANDED_ENTITIES {
        return Err(PrefabError::EntityLimit {
            limit: MAX_EXPANDED_ENTITIES,
        });
    }
    document
        .validate()
        .map_err(|source| PrefabError::invalid_document(document.id, source))
}
