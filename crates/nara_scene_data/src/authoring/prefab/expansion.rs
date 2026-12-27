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
        decode_keyed_list_patch, find_schema, nested_shape, paths_overlap, resolve_set_path,
        split_target,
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
    expansion.collect_hints(source);
    let outer = Scope {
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
    // Always invalidate the live open variant so unsaved in-memory edits are never shadowed.
    cache.invalidate(variant_asset);
    let mut wrapped_load = |asset: AssetId| {
        if asset == variant_asset {
            Ok(source.clone())
        } else {
            load(asset)
        }
    };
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
        mode,
        options,
        &PrefabGraphStack::default(),
        &mut wrapped_load,
        &mut wrapped_dep,
    )?;

    let mut stack = PrefabGraphStack::default();
    stack.push_root(variant_asset);
    let mut expansion = Expansion {
        schemas,
        load: &mut wrapped_load,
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
    expansion.collect_hints(&resolved.document);
    let outer = Scope {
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

#[cfg(feature = "cook")]
type FieldBindings = BTreeMap<ComponentFieldPath, TemplateEntityBinding>;

#[cfg(feature = "cook")]
pub enum TemplateEntityBinding {
    MountFallback(EntityUuid),
    Unresolved(EntityUuid),
}

#[cfg(feature = "cook")]
#[derive(Default)]
pub struct TemplateMountBindings {
    fields: BTreeMap<EntityUuid, BTreeMap<ComponentTypeId, FieldBindings>>,
    animation: BTreeSet<EntityUuid>,
    path_bytes: usize,
}

#[cfg(feature = "cook")]
impl TemplateMountBindings {
    pub fn entity_fields(
        &self,
        entity: EntityUuid,
    ) -> impl Iterator<
        Item = (
            &ComponentTypeId,
            &BTreeMap<ComponentFieldPath, TemplateEntityBinding>,
        ),
    > {
        self.fields.get(&entity).into_iter().flatten()
    }

    pub fn has_animation_fallback(&self, entity: EntityUuid) -> bool {
        self.animation.contains(&entity)
    }

    fn trace(&mut self, entity: EntityUuid, component: &ComponentTypeId) -> BindingTrace<'_> {
        let fields = self
            .fields
            .entry(entity)
            .or_default()
            .entry(component.clone())
            .or_default();
        BindingTrace {
            fields,
            path_bytes: &mut self.path_bytes,
        }
    }

    fn canonicalize_sets(
        &mut self,
        document: DocumentId,
        entities: &[SceneEntity],
        schemas: &ComponentSchemaCatalog,
    ) -> Result<(), PrefabError> {
        for entity in entities {
            let Some(components) = self.fields.get_mut(&entity.id) else {
                continue;
            };
            for (id, fields) in components
                .iter_mut()
                .filter(|(_, fields)| !fields.is_empty())
            {
                if let Some(schema) = find_schema(schemas, id)
                    && let Some(value) = entity.components.get(id).and_then(SceneComponent::value)
                {
                    canonicalize_set_paths(fields, schema, value).map_err(|source| {
                        PrefabError::invalid_document(
                            document,
                            SceneDocumentError::InvalidComponentValue {
                                entity: entity.id,
                                component: id.clone(),
                                source: source.into(),
                            },
                        )
                    })?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(feature = "cook")]
struct BindingTrace<'a> {
    fields: &'a mut FieldBindings,
    path_bytes: &'a mut usize,
}

#[cfg(feature = "cook")]
impl BindingTrace<'_> {
    fn record(
        &mut self,
        segments: &[ComponentFieldPathSegment],
        binding: TemplateEntityBinding,
    ) -> Result<(), PrefabError> {
        let path = ComponentFieldPath::new(segments.iter().cloned());
        // A set's canonical wire index can have more digits than its authored index.
        let index_growth = 10
            * usize::from(matches!(
                segments.last(),
                Some(ComponentFieldPathSegment::Index(_))
            ));
        let bytes = path.to_string().len() + index_growth;
        if bytes > MAX_BINDING_PATH_BYTES - *self.path_bytes {
            return Err(PrefabError::BindingPathByteLimit {
                limit: MAX_BINDING_PATH_BYTES,
            });
        }
        *self.path_bytes += bytes;
        self.fields.insert(path, binding);
        Ok(())
    }
}

#[cfg(feature = "cook")]
fn canonicalize_set_paths(
    fields: &mut FieldBindings,
    schema: &ComponentSchema,
    value: &ComponentValue,
) -> Result<(), ComponentCodecError> {
    let mut set_indices = BTreeMap::new();
    for (mut path, binding) in std::mem::take(fields) {
        if let Some((ComponentFieldPathSegment::Index(index), parent)) =
            path.segments().split_last()
            && is_entity_set(schema, parent)
        {
            let parent = ComponentFieldPath::new(parent.iter().cloned());
            let indices = match set_indices.entry(parent) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    let list = value.get_path(entry.key())?;
                    entry.insert(entity_set_wire_indices(list)?)
                }
            };
            let &wire_index = indices.get(*index as usize).ok_or_else(|| {
                ComponentCodecError::invalid_field(path.to_string(), "an existing set member")
            })?;
            let mut segments = path.into_segments();
            segments.pop();
            segments.push(ComponentFieldPathSegment::index(wire_index));
            path = ComponentFieldPath::new(segments);
        }
        fields.insert(path, binding);
    }
    Ok(())
}

#[cfg(feature = "cook")]
fn entity_set_wire_indices(list: &ComponentValue) -> Result<Vec<u32>, ComponentCodecError> {
    let invalid = || ComponentCodecError::invalid_field("NPRF binding", "a set of entity UUIDs");
    let ComponentValue::List(items) = list else {
        return Err(invalid());
    };
    let mut sorted = items
        .iter()
        .enumerate()
        .map(|(index, value)| {
            let ComponentValue::EntityReference(id) = value else {
                return Err(invalid());
            };
            Ok((*id, index))
        })
        .collect::<Result<Vec<_>, _>>()?;
    // Entity sets use UUID ordering in both the native BTreeSet and dynamic Postcard codec.
    sorted.sort_unstable_by_key(|&(uuid, _)| uuid);
    let mut positions = vec![0; sorted.len()];
    for (wire_index, (_, original_index)) in (0..).zip(sorted) {
        positions[original_index] = wire_index;
    }
    Ok(positions)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Strict,
    Editor,
}

struct Scope<'a> {
    document: DocumentId,
    asset: Option<AssetId>,
    schemas: &'a ComponentSchemaCatalog,
    ids: EntityIds,
    parent: Option<&'a Scope<'a>>,
    assets: &'a BTreeMap<String, SceneAssetRecord>,
    animation_index: Cell<Option<u32>>,
}

impl Scope<'_> {
    fn resolve(&self, id: EntityUuid) -> Option<EntityUuid> {
        let mut scope = Some(self);
        while let Some(current) = scope {
            if let Some(final_id) = current.ids.get(&id) {
                return Some(*final_id);
            }
            scope = current.parent;
        }
        None
    }

    fn asset_chain(&self) -> Vec<AssetId> {
        let mut chain = Vec::new();
        let mut scope = Some(self);
        while let Some(current) = scope {
            if let Some(asset) = current.asset {
                chain.push(asset);
            }
            scope = current.parent;
        }
        chain
    }

    fn remap(
        &self,
        value: &mut ComponentValue,
        fallback: Option<&Scope<'_>>,
        #[cfg(feature = "cook")] trace: Option<(BindingTrace<'_>, &ComponentFieldPath)>,
    ) -> Result<(), PrefabError> {
        #[cfg(feature = "cook")]
        if let Some((mut trace, prefix)) = trace {
            // Enum variants are one-key maps in ComponentValue. Use the concrete key so
            // a sparse variant edit can replace bindings recorded for that subtree.
            let mut path: Vec<_> = prefix
                .segments()
                .iter()
                .map(|segment| match segment {
                    ComponentFieldPathSegment::Variant(variant) => {
                        ComponentFieldPathSegment::field(variant)
                    }
                    segment => segment.clone(),
                })
                .collect();
            trace
                .fields
                .retain(|key, _| !key.segments().starts_with(&path));
            return remap_with_paths(value, &mut path, &mut |id, path| {
                if let Some(target) = self.resolve(*id) {
                    *id = target;
                } else if let Some(&target) = fallback.and_then(|scope| scope.ids.get(id)) {
                    trace.record(path, TemplateEntityBinding::MountFallback(*id))?;
                    *id = target;
                } else {
                    trace.record(path, TemplateEntityBinding::Unresolved(*id))?;
                }
                Ok(())
            });
        }
        visit_entity_references_mut(value, |id| {
            if let Some(final_id) = self
                .resolve(*id)
                .or_else(|| fallback.and_then(|scope| scope.ids.get(id).copied()))
            {
                *id = final_id;
            }
        });
        Ok(())
    }

    fn component(
        &self,
        entity: EntityUuid,
        id: &ComponentTypeId,
        source: &SceneComponent,
        fallback: Option<&Scope<'_>>,
        #[cfg(feature = "cook")] trace: Option<BindingTrace<'_>>,
    ) -> Result<SceneComponent, PrefabError> {
        let SceneComponent::Known { version, value } = source else {
            return Ok(source.clone());
        };
        let mut value = value.clone();
        if let Some(schema) =
            find_schema(self.schemas, id).filter(|schema| schema.version() == *version)
        {
            value = schema.with_defaults(value).map_err(|source| {
                PrefabError::invalid_document(
                    self.document,
                    SceneDocumentError::InvalidComponentValue {
                        entity,
                        component: id.clone(),
                        source: source.into(),
                    },
                )
            })?;
        }
        #[cfg(feature = "cook")]
        let root = ComponentFieldPath::empty();
        self.remap(
            &mut value,
            fallback,
            #[cfg(feature = "cook")]
            trace.map(|trace| (trace, &root)),
        )?;
        Ok(SceneComponent::known(*version, value))
    }

    fn bind_animation(
        &self,
        targets: &mut AnimationTargetBindings,
        entity: EntityUuid,
        fallback: Option<&Scope<'_>>,
    ) {
        if self.parent.is_none() && fallback.is_none() {
            return;
        }
        let order = std::iter::successors(Some(self), |scope| scope.parent)
            // A final scene UUID already resolves to itself. Keep the scene map when its IDs
            // must take precedence over a mounted prefab's fallback map.
            .filter(|scope| scope.parent.is_some() || fallback.is_some())
            .chain(fallback)
            .filter(|scope| !scope.ids.is_empty())
            .map(|scope| {
                if let Some(index) = scope.animation_index.get() {
                    return index;
                }
                let index = targets.scopes.len() as u32;
                targets.scopes.push(scope.ids.clone());
                scope.animation_index.set(Some(index));
                index
            })
            .collect();
        targets.players.insert(entity, order);
    }
}

#[cfg(feature = "cook")]
fn remap_with_paths(
    value: &mut ComponentValue,
    path: &mut Vec<ComponentFieldPathSegment>,
    remap: &mut impl FnMut(&mut EntityUuid, &[ComponentFieldPathSegment]) -> Result<(), PrefabError>,
) -> Result<(), PrefabError> {
    match value {
        ComponentValue::EntityReference(id) => remap(id, path)?,
        ComponentValue::List(items) => {
            for (index, item) in items.iter_mut().enumerate() {
                path.push(ComponentFieldPathSegment::index(index as u32));
                remap_with_paths(item, path, remap)?;
                path.pop();
            }
        }
        ComponentValue::Map(fields) => {
            for (key, value) in fields {
                path.push(ComponentFieldPathSegment::field(key));
                remap_with_paths(value, path, remap)?;
                path.pop();
            }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(feature = "cook")]
fn collect_relative_bindings(
    value: &mut ComponentValue,
    scope: &Scope<'_>,
    fallback: Option<&Scope<'_>>,
    path: &mut Vec<ComponentFieldPathSegment>,
    out: &mut Vec<(Vec<ComponentFieldPathSegment>, TemplateEntityBinding)>,
) {
    match value {
        ComponentValue::EntityReference(id) => {
            if let Some(target) = scope.resolve(*id) {
                *id = target;
            } else if let Some(&target) = fallback.and_then(|s| s.ids.get(id)) {
                out.push((path.clone(), TemplateEntityBinding::MountFallback(*id)));
                *id = target;
            } else {
                out.push((path.clone(), TemplateEntityBinding::Unresolved(*id)));
            }
        }
        ComponentValue::List(items) => {
            for (index, item) in items.iter_mut().enumerate() {
                path.push(ComponentFieldPathSegment::index(index as u32));
                collect_relative_bindings(item, scope, fallback, path, out);
                path.pop();
            }
        }
        ComponentValue::Map(fields) => {
            for (key, value) in fields {
                path.push(ComponentFieldPathSegment::field(key));
                collect_relative_bindings(value, scope, fallback, path, out);
                path.pop();
            }
        }
        _ => {}
    }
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
    fn collect_hints(&mut self, document: &SceneDocument) {
        for asset in document.assets.values() {
            self.asset_hints
                .entry(asset.id)
                .or_insert_with(|| asset.hint.clone());
        }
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
            self.mode,
            self.options,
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
        self.collect_hints(&resolved.document);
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
                    .record_transitive_dependencies(instance.asset, &child_deps);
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
                    .map(|bindings| BindingTrace {
                        fields: &mut fields,
                        path_bytes: &mut bindings.path_bytes,
                    });
                let record = scope.component(
                    entity.id,
                    component,
                    record,
                    None,
                    #[cfg(feature = "cook")]
                    trace,
                )?;
                #[cfg(feature = "cook")]
                if let Some(bindings) = self.mount_bindings.as_deref_mut()
                    && !fields.is_empty()
                {
                    bindings
                        .fields
                        .entry(id)
                        .or_default()
                        .insert(component.clone(), fields);
                }
                Ok((component.clone(), record))
            })
            .collect::<Result<_, PrefabError>>()?;
        if entity
            .components
            .keys()
            .any(|component| component.as_str() == AnimationSource::COMPONENT_ID)
        {
            scope.bind_animation(&mut self.animation_targets, id, None);
        }
        self.entities.push(SceneEntity {
            id,
            name: entity.name.clone(),
            parent,
            components,
            prefab: None,
        });
        if provenance.is_some() || declaring_source.is_some() {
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
            if let Some(bindings) = self.mount_bindings.as_deref_mut()
                && let Some(fields) = bindings.fields.get_mut(&mount.id)
            {
                fields.remove(component);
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
                enclosing.bind_animation(&mut self.animation_targets, mount.id, Some(&scope));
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
            &instance.overrides,
            &instance.keyed_list_patches,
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
                &layer.overrides,
                &layer.keyed_list_patches,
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
        raw_overrides: &BTreeMap<String, RawRon>,
        raw_patches: &BTreeMap<String, RawKeyedListPatch>,
        declaring_assets: &BTreeMap<String, SceneAssetRecord>,
        layer_asset: Option<AssetId>,
        layer_kind: PrefabEdgeKind,
        enclosing: &Scope<'_>,
        prefab: &Scope<'_>,
    ) -> Result<(), PrefabError> {
        let mut override_groups: BTreeMap<(usize, ComponentTypeId), Vec<Override<'_>>> =
            BTreeMap::new();
        let mut patch_groups: BTreeMap<(usize, ComponentTypeId), Vec<ListPatchEdit<'_>>> =
            BTreeMap::new();

        for (address, raw) in raw_overrides {
            let invalid = |source| override_error(instance_id, address, source);
            let (child_path, tail) = split_target(address).map_err(invalid)?;
            let target = derive_path(instance_id, &child_path)
                .and_then(|target| self.indices.get(&target).copied())
                .filter(|index| *index >= start)
                .ok_or_else(|| invalid(PrefabOverrideError::MissingTarget))?;
            let path = PrefabOverridePath::parse_target(
                child_path,
                tail,
                self.schemas,
                &self.entities[target],
            )
            .map_err(invalid)?;
            override_groups
                .entry((target, path.component().clone()))
                .or_default()
                .push(Override {
                    address,
                    raw,
                    path,
                    previous: None,
                });
        }

        for (address, raw_patch) in raw_patches {
            let invalid = |source| override_error(instance_id, address, source);
            let (child_path, tail) = split_target(address).map_err(invalid)?;
            let target = derive_path(instance_id, &child_path)
                .and_then(|target| self.indices.get(&target).copied())
                .filter(|index| *index >= start)
                .ok_or_else(|| invalid(PrefabOverrideError::MissingTarget))?;
            let path = PrefabOverridePath::parse_target(
                child_path,
                tail,
                self.schemas,
                &self.entities[target],
            )
            .map_err(invalid)?;
            patch_groups
                .entry((target, path.component().clone()))
                .or_default()
                .push(ListPatchEdit {
                    address,
                    raw: raw_patch,
                    path,
                });
        }

        let keys: BTreeSet<(usize, ComponentTypeId)> = override_groups
            .keys()
            .chain(patch_groups.keys())
            .cloned()
            .collect();

        for (index, component) in keys {
            let mut overrides = override_groups
                .remove(&(index, component.clone()))
                .unwrap_or_default();
            let mut patches = patch_groups
                .remove(&(index, component.clone()))
                .unwrap_or_default();

            overrides.sort_unstable_by(|left, right| {
                left.path
                    .field()
                    .cmp(right.path.field())
                    .then(left.address.cmp(right.address))
            });
            patches.sort_unstable_by(|left, right| {
                left.path
                    .field()
                    .cmp(right.path.field())
                    .then(left.address.cmp(right.address))
            });

            for pair in overrides.windows(2) {
                let [first, second] = pair else { continue };
                if paths_overlap(first.path.field(), second.path.field()) {
                    return Err(override_error(
                        instance_id,
                        second.address,
                        PrefabOverrideError::OverlappingField(first.address.to_owned()),
                    ));
                }
            }
            for pair in patches.windows(2) {
                let [first, second] = pair else { continue };
                if paths_overlap(first.path.field(), second.path.field()) {
                    return Err(override_error(
                        instance_id,
                        second.address,
                        PrefabOverrideError::OverlappingField(first.address.to_owned()),
                    ));
                }
            }
            for patch in &patches {
                for ov in &overrides {
                    if paths_overlap(patch.path.field(), ov.path.field()) {
                        return Err(override_error(
                            instance_id,
                            patch.address,
                            PrefabOverrideError::OverlappingKeyedListPatch {
                                patch: patch.address.to_owned(),
                                override_address: ov.address.to_owned(),
                            },
                        ));
                    }
                }
            }

            let first_address = overrides
                .first()
                .map(|edit| edit.address)
                .or_else(|| patches.first().map(|edit| edit.address))
                .expect("non-empty group");
            let invalid_component = |source| override_error(instance_id, first_address, source);
            let target = &mut self.entities[index];
            let target_id = target.id;
            let record = target.components.get_mut(&component).ok_or_else(|| {
                invalid_component(PrefabOverrideError::MissingComponent(component.clone()))
            })?;
            let SceneComponent::Known { version, value } = record else {
                if self.mode == Mode::Strict {
                    return Err(invalid_component(PrefabOverrideError::OpaqueComponent(
                        component,
                    )));
                }
                self.deferred_overrides.extend(
                    overrides
                        .iter()
                        .map(|edit| edit.address)
                        .chain(patches.iter().map(|edit| edit.address))
                        .map(|address| DeferredPrefabOverride {
                            instance: instance_id,
                            target: target_id,
                            address: address.to_owned(),
                            component: component.clone(),
                        }),
                );
                continue;
            };
            let schema = find_schema(self.schemas, &component).ok_or_else(|| {
                invalid_component(PrefabOverrideError::MissingSchema(component.clone()))
            })?;
            if *version != schema.version() {
                return Err(invalid_component(PrefabOverrideError::VersionMismatch {
                    stored: *version,
                    current: schema.version(),
                }));
            }

            // Re-check overlaps on resolved concrete paths so `Index(i)` vs `Key(k)` aliasing on
            // the same KeyedList element within one layer is rejected deterministically.
            let mut resolved_overrides: Vec<(ComponentFieldPath, &str)> = overrides
                .iter()
                .map(|edit| {
                    let resolved = resolve_set_path(value, edit.path.field(), schema)
                        .unwrap_or_else(|_| edit.path.field().clone());
                    (resolved, edit.address)
                })
                .collect();
            resolved_overrides.sort_unstable_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(b.1)));
            for pair in resolved_overrides.windows(2) {
                let [(first_path, first_addr), (second_path, second_addr)] = pair else {
                    continue;
                };
                if paths_overlap(first_path, second_path) {
                    return Err(override_error(
                        instance_id,
                        second_addr,
                        PrefabOverrideError::OverlappingField((*first_addr).to_owned()),
                    ));
                }
            }
            let mut resolved_patches: Vec<(ComponentFieldPath, &str)> = patches
                .iter()
                .map(|edit| {
                    let resolved = value
                        .resolve_path_with_schema(edit.path.field(), schema)
                        .unwrap_or_else(|_| edit.path.field().clone());
                    (resolved, edit.address)
                })
                .collect();
            resolved_patches.sort_unstable_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(b.1)));
            for pair in resolved_patches.windows(2) {
                let [(first_path, first_addr), (second_path, second_addr)] = pair else {
                    continue;
                };
                if paths_overlap(first_path, second_path) {
                    return Err(override_error(
                        instance_id,
                        second_addr,
                        PrefabOverrideError::OverlappingField((*first_addr).to_owned()),
                    ));
                }
            }
            for (patch_path, patch_addr) in &resolved_patches {
                for (ov_path, ov_addr) in &resolved_overrides {
                    if paths_overlap(patch_path, ov_path) {
                        return Err(override_error(
                            instance_id,
                            patch_addr,
                            PrefabOverrideError::OverlappingKeyedListPatch {
                                patch: (*patch_addr).to_owned(),
                                override_address: (*ov_addr).to_owned(),
                            },
                        ));
                    }
                }
            }

            for edit in &mut overrides {
                let invalid = |source| override_error(instance_id, edit.address, source);
                let mut replacement = edit
                    .path
                    .decode_replacement(edit.raw, self.schemas, declaring_assets)
                    .map_err(invalid)?;
                let concrete_path = resolve_set_path(value, edit.path.field(), schema)
                    .map_err(|error| invalid(error.into()))?;
                #[cfg(feature = "cook")]
                let trace = self
                    .mount_bindings
                    .as_deref_mut()
                    .map(|bindings| (bindings.trace(target_id, &component), &concrete_path));
                enclosing.remap(
                    &mut replacement,
                    Some(prefab),
                    #[cfg(feature = "cook")]
                    trace,
                )?;
                edit.previous = value
                    .set_path(&concrete_path, replacement)
                    .map_err(|error| invalid(error.into()))?;
                *self.override_counts.entry(target_id).or_insert(0) += 1;
                if self.options.include_field_provenance {
                    let field_key = edit.path.field().to_string();
                    self.field_provenance
                        .entry(target_id)
                        .or_default()
                        .entry(component.clone())
                        .or_default()
                        .fields
                        .entry(field_key)
                        .or_default()
                        .push(FieldLayerContribution {
                            asset: layer_asset,
                            kind: layer_kind,
                            address: edit.address.to_owned(),
                            overridden: true,
                        });
                }
            }

            for edit in &patches {
                let invalid = |source| override_error(instance_id, edit.address, source);
                let (list_shape, mut decoded) = decode_keyed_list_patch(
                    &edit.path,
                    edit.address,
                    edit.raw,
                    self.schemas,
                    declaring_assets,
                )
                .map_err(invalid)?;
                let concrete_list_path = value
                    .resolve_path_with_schema(edit.path.field(), schema)
                    .map_err(|error| invalid(error.into()))?;

                #[cfg(feature = "cook")]
                let mut keyed_bindings: Vec<KeyedInsertBindings> = Vec::new();
                #[cfg(feature = "cook")]
                let mut patch_bindings: Vec<KeyedPatchBindings> = Vec::new();

                remap_keyed_list_patch(
                    &mut decoded,
                    &list_shape,
                    enclosing,
                    Some(prefab),
                    #[cfg(feature = "cook")]
                    self.mount_bindings.is_some(),
                    #[cfg(feature = "cook")]
                    &mut keyed_bindings,
                    #[cfg(feature = "cook")]
                    &mut patch_bindings,
                );

                let current_list = value
                    .read_path(&concrete_list_path)
                    .map_err(|error| invalid(error.into()))?;
                let patched = decoded
                    .validate_and_apply(&current_list, &list_shape)
                    .map_err(|error| {
                        invalid(PrefabOverrideError::KeyedListPatch(
                            edit.address.to_owned(),
                            Box::new(error),
                        ))
                    })?;

                #[cfg(feature = "cook")]
                if let Some(bindings) = self.mount_bindings.as_deref_mut() {
                    let mut trace = bindings.trace(target_id, &component);
                    record_keyed_list_bindings(
                        &mut trace,
                        &concrete_list_path,
                        &list_shape,
                        &current_list,
                        &patched,
                        &decoded,
                        &keyed_bindings,
                        &patch_bindings,
                    )?;
                }

                value
                    .set_path(&concrete_list_path, patched)
                    .map_err(|error| invalid(error.into()))?;
                *self.override_counts.entry(target_id).or_insert(0) += 1;
                if self.options.include_field_provenance {
                    let comp_prov = self
                        .field_provenance
                        .entry(target_id)
                        .or_default()
                        .entry(component.clone())
                        .or_default();
                    let list_key = edit.path.field().to_string();
                    comp_prov
                        .fields
                        .entry(list_key)
                        .or_default()
                        .push(FieldLayerContribution {
                            asset: layer_asset,
                            kind: layer_kind,
                            address: edit.address.to_owned(),
                            overridden: true,
                        });
                    for (item_key, rel_fields) in &decoded.patch {
                        for rel_path in rel_fields.keys() {
                            let mut segments = edit.path.field().segments().to_vec();
                            segments.push(ComponentFieldPathSegment::key(item_key.clone()));
                            segments.extend(rel_path.segments().iter().cloned());
                            let field_key = ComponentFieldPath::new(segments).to_string();
                            comp_prov.fields.entry(field_key).or_default().push(
                                FieldLayerContribution {
                                    asset: layer_asset,
                                    kind: layer_kind,
                                    address: edit.address.to_owned(),
                                    overridden: true,
                                },
                            );
                        }
                    }
                }
            }

            if let Err(source) = validate_component_value(schema, &*value) {
                if let Some(keys) = conflicting_list_keys(schema, value, &source)
                    && let Some(edit) = overrides
                        .iter()
                        .rev()
                        .find(|edit| keys.iter().any(|key| edit.changed_key(value, key)))
                {
                    return Err(override_error(instance_id, edit.address, source.into()));
                }
                return Err(PrefabError::invalid_document(
                    enclosing.document,
                    SceneDocumentError::InvalidComponentValue {
                        entity: target_id,
                        component,
                        source: source.into(),
                    },
                ));
            }
            if component.as_str() == AnimationSource::COMPONENT_ID {
                enclosing.bind_animation(&mut self.animation_targets, target_id, Some(prefab));
                #[cfg(feature = "cook")]
                if let Some(bindings) = self.mount_bindings.as_deref_mut() {
                    bindings.animation.insert(target_id);
                }
            }
        }
        Ok(())
    }
}

#[cfg(feature = "cook")]
type RelativeEntityBinding = (Vec<ComponentFieldPathSegment>, TemplateEntityBinding);
#[cfg(feature = "cook")]
type KeyedInsertBindings = (
    nara_reflect::ComponentPropertyKey,
    Vec<RelativeEntityBinding>,
);
#[cfg(feature = "cook")]
type KeyedPatchBindings = (
    nara_reflect::ComponentPropertyKey,
    ComponentFieldPath,
    Vec<RelativeEntityBinding>,
);

#[allow(clippy::too_many_arguments)]
fn remap_keyed_list_patch(
    patch: &mut KeyedListPatch,
    list_shape: &ComponentValueShape,
    enclosing: &Scope<'_>,
    fallback: Option<&Scope<'_>>,
    #[cfg(feature = "cook")] trace_bindings: bool,
    #[cfg(feature = "cook")] insert_bindings: &mut Vec<KeyedInsertBindings>,
    #[cfg(feature = "cook")] patch_bindings: &mut Vec<KeyedPatchBindings>,
) {
    #[cfg(feature = "cook")]
    let key_member_name = match list_shape {
        ComponentValueShape::KeyedList { item, key } => {
            if let ComponentValueShape::Record { members } = item.as_ref() {
                members
                    .iter()
                    .find(|m| m.id.as_ref() == Some(key))
                    .map(|m| m.name.as_str())
            } else {
                None
            }
        }
        _ => None,
    };
    #[cfg(not(feature = "cook"))]
    let _ = list_shape;

    for ins in &mut patch.insert {
        #[cfg(feature = "cook")]
        if trace_bindings {
            let mut collected = Vec::new();
            let mut path = Vec::new();
            collect_relative_bindings(
                &mut ins.value,
                enclosing,
                fallback,
                &mut path,
                &mut collected,
            );
            if !collected.is_empty()
                && let Some(member) = key_member_name
                && let Some(key) = ins
                    .value
                    .get(member)
                    .and_then(|v| nara_reflect::ComponentPropertyKey::from_value(v.into()))
            {
                insert_bindings.push((key, collected));
            }
            continue;
        }
        visit_entity_references_mut(&mut ins.value, |id| {
            if let Some(final_id) = enclosing
                .resolve(*id)
                .or_else(|| fallback.and_then(|scope| scope.ids.get(id).copied()))
            {
                *id = final_id;
            }
        });
    }
    for (item_key, fields) in &mut patch.patch {
        for (rel_path, value) in fields {
            #[cfg(feature = "cook")]
            if trace_bindings {
                let mut collected = Vec::new();
                let mut path = Vec::new();
                collect_relative_bindings(value, enclosing, fallback, &mut path, &mut collected);
                if !collected.is_empty() {
                    patch_bindings.push((item_key.clone(), rel_path.clone(), collected));
                }
                continue;
            }
            let _ = (item_key, rel_path);
            visit_entity_references_mut(value, |id| {
                if let Some(final_id) = enclosing
                    .resolve(*id)
                    .or_else(|| fallback.and_then(|scope| scope.ids.get(id).copied()))
                {
                    *id = final_id;
                }
            });
        }
    }
}

#[cfg(feature = "cook")]
#[allow(clippy::too_many_arguments)]
fn record_keyed_list_bindings(
    trace: &mut BindingTrace<'_>,
    list_path: &ComponentFieldPath,
    list_shape: &ComponentValueShape,
    current_list: &ComponentValue,
    patched_list: &ComponentValue,
    decoded: &KeyedListPatch,
    insert_bindings: &[KeyedInsertBindings],
    patch_bindings: &[KeyedPatchBindings],
) -> Result<(), PrefabError> {
    let ComponentValue::List(patched_items) = patched_list else {
        return Ok(());
    };
    let mut unwrapped = list_shape;
    while let ComponentValueShape::Optional { value } = unwrapped {
        unwrapped = value;
    }
    let ComponentValueShape::KeyedList { item, key } = unwrapped else {
        return Ok(());
    };
    let ComponentValueShape::Record { members } = item.as_ref() else {
        return Ok(());
    };
    let Some(member) = members.iter().find(|m| m.id.as_ref() == Some(key)) else {
        return Ok(());
    };
    let key_of = |val: &ComponentValue| {
        val.get(&member.name)
            .and_then(|v| nara_reflect::ComponentPropertyKey::from_value(v.into()))
    };
    let base: Vec<_> = list_path
        .segments()
        .iter()
        .map(|segment| match segment {
            ComponentFieldPathSegment::Variant(variant) => {
                ComponentFieldPathSegment::field(variant)
            }
            segment => segment.clone(),
        })
        .collect();

    // 1. Drain any existing bindings under `base` and key-track them against `current_list`.
    let old_keys: Vec<Option<nara_reflect::ComponentPropertyKey>> = match current_list {
        ComponentValue::List(items) => items.iter().map(key_of).collect(),
        _ => Vec::new(),
    };
    let mut kept = FieldBindings::new();
    let mut surviving_by_key: Vec<(
        nara_reflect::ComponentPropertyKey,
        Vec<ComponentFieldPathSegment>,
        TemplateEntityBinding,
    )> = Vec::new();
    for (old_path, binding) in std::mem::take(trace.fields) {
        if let Some(after_base) = old_path.segments().strip_prefix(base.as_slice()) {
            *trace.path_bytes = trace.path_bytes.saturating_sub(old_path.to_string().len());
            if let Some((ComponentFieldPathSegment::Index(old_idx), sub_tail)) =
                after_base.split_first()
                && let Some(Some(old_key)) = old_keys.get(*old_idx as usize)
            {
                surviving_by_key.push((old_key.clone(), sub_tail.to_vec(), binding));
            }
        } else {
            kept.insert(old_path, binding);
        }
    }
    *trace.fields = kept;

    // 2. Index surviving/inserted items in `patched_list` by key.
    let new_items_by_key: BTreeMap<nara_reflect::ComponentPropertyKey, (u32, &ComponentValue)> =
        patched_items
            .iter()
            .enumerate()
            .filter_map(|(idx, val)| Some((key_of(val)?, (idx as u32, val))))
            .collect();

    // 3. Resolve every `decoded.patch` relative field against the patched item shape so nested
    //    `Key(...)` segments never leak into cooked `PrefabRootField.path` and overwritten
    //    subtrees are pruned accurately even when `patch_bindings` is empty.
    let mut resolved_patch_paths: BTreeMap<
        (nara_reflect::ComponentPropertyKey, ComponentFieldPath),
        Vec<ComponentFieldPathSegment>,
    > = BTreeMap::new();
    let mut patched_prefixes: BTreeMap<
        nara_reflect::ComponentPropertyKey,
        Vec<Vec<ComponentFieldPathSegment>>,
    > = BTreeMap::new();
    for (item_key, rel_fields) in &decoded.patch {
        let Some(&(_, patched_item)) = new_items_by_key.get(item_key) else {
            continue;
        };
        for rel_field in rel_fields.keys() {
            let resolved = patched_item
                .resolve_path_with_shape(rel_field, item)
                .unwrap_or_else(|_| rel_field.clone());
            let concrete: Vec<ComponentFieldPathSegment> = resolved
                .segments()
                .iter()
                .map(|s| match s {
                    ComponentFieldPathSegment::Variant(v) => ComponentFieldPathSegment::field(v),
                    s => s.clone(),
                })
                .collect();
            patched_prefixes
                .entry(item_key.clone())
                .or_default()
                .push(concrete.clone());
            resolved_patch_paths.insert((item_key.clone(), rel_field.clone()), concrete);
        }
    }

    // 4. Re-index surviving bindings that were neither removed nor overwritten by `decoded.patch`.
    for (old_key, sub_tail, binding) in surviving_by_key {
        let Some(&(new_idx, _)) = new_items_by_key.get(&old_key) else {
            continue;
        };
        if patched_prefixes
            .get(&old_key)
            .is_some_and(|prefixes| prefixes.iter().any(|prefix| sub_tail.starts_with(prefix)))
        {
            continue;
        }
        let mut full = base.clone();
        full.push(ComponentFieldPathSegment::index(new_idx));
        full.extend(sub_tail);
        trace.record(&full, binding)?;
    }

    // 5. Record bindings from newly inserted items.
    for (item_key, bindings) in insert_bindings {
        let Some(&(idx, _)) = new_items_by_key.get(item_key) else {
            continue;
        };
        for (rel, binding) in bindings {
            let mut full = base.clone();
            full.push(ComponentFieldPathSegment::index(idx));
            full.extend(rel.iter().cloned());
            let cloned = match binding {
                TemplateEntityBinding::MountFallback(id) => {
                    TemplateEntityBinding::MountFallback(*id)
                }
                TemplateEntityBinding::Unresolved(id) => TemplateEntityBinding::Unresolved(*id),
            };
            trace.record(&full, cloned)?;
        }
    }

    // 6. Record bindings from patched fields using concrete resolved `rel_field` paths.
    for (item_key, rel_field, bindings) in patch_bindings {
        let Some(&(idx, _)) = new_items_by_key.get(item_key) else {
            continue;
        };
        let concrete_rel = resolved_patch_paths
            .get(&(item_key.clone(), rel_field.clone()))
            .cloned()
            .unwrap_or_else(|| {
                rel_field
                    .segments()
                    .iter()
                    .map(|s| match s {
                        ComponentFieldPathSegment::Variant(v) => {
                            ComponentFieldPathSegment::field(v)
                        }
                        s => s.clone(),
                    })
                    .collect()
            });
        for (rel, binding) in bindings {
            let mut full = base.clone();
            full.push(ComponentFieldPathSegment::index(idx));
            full.extend(concrete_rel.iter().cloned());
            full.extend(rel.iter().cloned());
            let cloned = match binding {
                TemplateEntityBinding::MountFallback(id) => {
                    TemplateEntityBinding::MountFallback(*id)
                }
                TemplateEntityBinding::Unresolved(id) => TemplateEntityBinding::Unresolved(*id),
            };
            trace.record(&full, cloned)?;
        }
    }
    Ok(())
}

struct Override<'a> {
    address: &'a str,
    raw: &'a RawRon,
    path: PrefabOverridePath,
    previous: Option<ComponentValue>,
}

struct ListPatchEdit<'a> {
    address: &'a str,
    raw: &'a RawKeyedListPatch,
    path: PrefabOverridePath,
}

impl Override<'_> {
    fn changed_key(&self, value: &ComponentValue, key: &ComponentFieldPath) -> bool {
        let Some(relative) = key.segments().strip_prefix(self.path.field().segments()) else {
            return false;
        };
        let relative = ComponentFieldPath::new(relative.iter().cloned());
        self.previous
            .as_ref()
            .and_then(|previous| previous.get_path(&relative).ok())
            != value.get_path(key).ok()
    }
}

fn conflicting_list_keys(
    schema: &ComponentSchema,
    value: &ComponentValue,
    source: &ComponentCodecError,
) -> Option<[ComponentFieldPath; 2]> {
    if !matches!(source, ComponentCodecError::InvalidField { .. }) {
        return None;
    }
    let (field, error) = schema.fields().iter().find_map(|field| {
        let error = field
            .validate_value(value.get_path(field.path()).ok()?)
            .err()?;
        Some((field, error))
    })?;
    if !matches!(error.kind, ComponentShapeErrorKind::DuplicateListKey(_)) {
        return None;
    }
    let (ComponentFieldPathSegment::Index(duplicate), relative) =
        error.path.segments().split_last()?
    else {
        return None;
    };
    let ValueShape::Declared(shape) = nested_shape(field.shape(), relative)? else {
        return None;
    };
    let mut list_shape = shape.as_ref();
    while let ComponentValueShape::Optional { value } = list_shape {
        list_shape = value;
    }
    let ComponentValueShape::KeyedList { item, key } = list_shape else {
        return None;
    };
    let ComponentValueShape::Record { members } = item.as_ref() else {
        return None;
    };
    let member = members
        .iter()
        .find(|member| member.id.as_ref() == Some(key))?;
    let list_path =
        ComponentFieldPath::new(field.path().segments().iter().chain(relative).cloned());
    let ComponentValue::List(items) = value.get_path(&list_path).ok()? else {
        return None;
    };
    let duplicate_index = usize::try_from(*duplicate).ok()?;
    let repeated_key = items.get(duplicate_index)?.get(&member.name)?;
    let first = items
        .iter()
        .take(duplicate_index)
        .position(|item| item.get(&member.name) == Some(repeated_key))?;
    Some([u32::try_from(first).ok()?, *duplicate].map(|index| {
        ComponentFieldPath::new(list_path.segments().iter().cloned().chain([
            ComponentFieldPathSegment::index(index),
            ComponentFieldPathSegment::field(&member.name),
        ]))
    }))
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
