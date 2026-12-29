use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Display,
    rc::Rc,
};

use nara_core::{AssetId, DocumentId, EntityUuid};
use nara_reflect::{
    CatalogFingerprint, ComponentFieldPath, ComponentFieldPathSegment, ComponentPropertyKey,
    ComponentSchemaCatalog, ComponentTypeId, ComponentValue, ComponentValueShape, KeyedListPatch,
};
use thiserror::Error;

use super::{
    super::{
        OverrideBaseline, RawKeyedListPatch, RawRon, SceneAssetRecord, SceneComponent,
        SceneDocument, SceneDocumentError, SceneEntity,
    },
    ExpandOptions, FieldLayerContribution, MAX_EXPANDED_ENTITIES, PrefabEdgeKind, PrefabError,
    PrefabGraphEdge, PrefabOverrideError, PrefabOverridePath,
    address::{
        compose_keyed_list_patches, decode_keyed_list_patch, decode_override_value,
        encode_keyed_list_patch, encode_override_value, find_schema, format_child_address,
        paths_overlap, split_target,
    },
    expansion::{
        Mode, PrefabGraphStack,
        edit_layer::{LayerContext, RawEdit, SparseEditLayerRef},
    },
};

/// Number of inheritance edges, independent of nested prefab mounts.
pub const MAX_PREFAB_VARIANT_DEPTH: usize = 16;

/// Sparse edits in the base prefab's local UUID namespace. Use the existing
/// `component.field` or `child:<uuid>/...` syntax. Nested mounts retain their
/// own namespaces and are expanded after inheritance.
#[derive(Debug, Clone, PartialEq)]
pub struct PrefabVariant {
    pub base_prefab: AssetId,
    pub added_children: Vec<SceneEntity>,
    pub removed_children: BTreeSet<EntityUuid>,
    pub overrides: BTreeMap<String, RawRon>,
    pub override_baselines: BTreeMap<String, OverrideBaseline>,
    pub keyed_list_patches: BTreeMap<String, RawKeyedListPatch>,
}

impl PrefabVariant {
    #[must_use]
    pub fn new(base_prefab: AssetId) -> Self {
        Self {
            base_prefab,
            added_children: Vec::new(),
            removed_children: BTreeSet::new(),
            overrides: BTreeMap::new(),
            override_baselines: BTreeMap::new(),
            keyed_list_patches: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Error)]
pub enum PrefabVariantError {
    #[error("prefab inheritance cycle through {asset}")]
    InheritanceCycle { asset: AssetId },
    #[error("prefab inheritance exceeds {MAX_PREFAB_VARIANT_DEPTH} levels")]
    DepthExceeded,
    #[error("could not load base prefab {asset}: {message}")]
    Load { asset: AssetId, message: String },
    #[error(transparent)]
    Document(#[from] SceneDocumentError),
    #[error("expected an authored prefab with one root")]
    InvalidBase,
    #[error("cannot remove missing child or root {0}")]
    InvalidRemoval(EntityUuid),
    #[error("added child {0} requires a parent and a fresh UUID")]
    InvalidAddition(EntityUuid),
    #[error("conflicting inherited asset alias {0}")]
    AliasConflict(String),
    #[error("variant exceeds {MAX_EXPANDED_ENTITIES} entities")]
    EntityLimit,
    #[error("invalid variant override '{address}': {source}")]
    Override {
        address: String,
        #[source]
        source: Box<PrefabOverrideError>,
    },
}

impl PrefabVariantError {
    fn field(address: &str, source: PrefabOverrideError) -> Self {
        Self::Override {
            address: address.to_owned(),
            source: Box::new(source),
        }
    }
}

/// Forwarded variant edits targeting a nested mount inside the resolved variant document.
#[derive(Debug, Clone)]
pub(super) struct VariantMountLayer {
    pub(super) asset: AssetId,
    pub(super) assets: BTreeMap<String, SceneAssetRecord>,
    pub(super) overrides: BTreeMap<String, RawRon>,
    pub(super) keyed_list_patches: BTreeMap<String, RawKeyedListPatch>,
}

/// Deferred opaque override collected while resolving a variant in editor mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct VariantDeferredOverride {
    pub(super) local_target: EntityUuid,
    pub(super) address: String,
    pub(super) component: ComponentTypeId,
}

/// Instance-independent resolved prefab (with any `PrefabVariant` chain applied).
#[derive(Debug, Clone)]
pub(super) struct ResolvedPrefabVariant {
    pub(super) document: Rc<SceneDocument>,
    pub(super) root: EntityUuid,
    /// Inheritance edges from this asset down to its concrete base (`self -> base1 -> ...`).
    pub(super) variant_edges: Vec<PrefabGraphEdge>,
    /// Which asset in the variant chain declared each entity row in `document`.
    pub(super) declaring_assets: BTreeMap<EntityUuid, AssetId>,
    /// Document ID for each asset in the variant inheritance chain (including the concrete base).
    pub(super) declaring_documents: BTreeMap<AssetId, DocumentId>,
    /// All assets read while resolving this variant chain (including self and all base variants).
    pub(super) variant_dependencies: BTreeSet<AssetId>,
    /// Forwarded mount overrides/patches keyed by mount entity UUID, in base -> derived order.
    pub(super) mount_layers: BTreeMap<EntityUuid, Vec<VariantMountLayer>>,
    /// Number of variant overrides/patches directly targeting each local entity UUID.
    pub(super) variant_override_counts: BTreeMap<EntityUuid, u32>,
    /// Per-entity, per-component field layer contributions recorded when field provenance is enabled.
    pub(super) variant_field_layers: BTreeMap<
        EntityUuid,
        BTreeMap<ComponentTypeId, BTreeMap<String, Vec<FieldLayerContribution>>>,
    >,
    /// Opaque overrides deferred when resolving in editor mode.
    pub(super) deferred_overrides: Vec<VariantDeferredOverride>,
    /// Whether `variant_field_layers` was populated for this entry.
    pub(super) has_field_provenance: bool,
    /// Whether this entry was resolved in strict mode.
    pub(super) strict: bool,
}

impl ResolvedPrefabVariant {
    /// Returns the prefix of `variant_edges` leading from the outermost variant asset down to
    /// `declaring_asset` (empty when `declaring_asset` is the outermost asset itself).
    pub(super) fn edges_to_declaring(&self, declaring_asset: AssetId) -> &[PrefabGraphEdge] {
        if self.variant_edges.is_empty() || self.variant_edges[0].from == declaring_asset {
            return &[];
        }
        if let Some(pos) = self
            .variant_edges
            .iter()
            .position(|edge| edge.to == declaring_asset)
        {
            &self.variant_edges[..=pos]
        } else {
            &self.variant_edges
        }
    }
}

#[derive(Debug, Clone)]
struct CachedEntry {
    resolved: Rc<ResolvedPrefabVariant>,
    /// Transitive dependencies across BOTH variant inheritance and nested mounts discovered during
    /// expansion. Re-notified on every cache hit so Cook fingerprints never miss deep edits.
    transitive_dependencies: BTreeSet<AssetId>,
}

/// Scoped, instance-independent memoization cache for prefab variant resolution and transitive
/// dependency propagation.
///
/// The cache is automatically invalidated if the [`ComponentSchemaCatalog`] fingerprint changes.
/// Active cycle stacks are ALWAYS verified before serving any cache hit, and every cache hit
/// re-notifies all transitive dependencies so incremental Cook fingerprints remain sound.
#[derive(Debug, Default)]
pub struct PrefabResolverCache {
    schema_fingerprint: Option<CatalogFingerprint>,
    raw_documents: BTreeMap<AssetId, Rc<SceneDocument>>,
    resolved: BTreeMap<AssetId, CachedEntry>,
    hits: usize,
    misses: usize,
}

impl PrefabResolverCache {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Clears all cached documents and resolved variants.
    pub fn clear(&mut self) {
        self.raw_documents.clear();
        self.resolved.clear();
    }

    /// Invalidates `asset` and every cached prefab that transitively depends on `asset`.
    pub fn invalidate(&mut self, asset: AssetId) {
        self.raw_documents.remove(&asset);
        self.resolved
            .retain(|&key, entry| key != asset && !entry.transitive_dependencies.contains(&asset));
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.resolved.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.resolved.is_empty()
    }

    #[must_use]
    pub fn hits(&self) -> usize {
        self.hits
    }

    #[must_use]
    pub fn misses(&self) -> usize {
        self.misses
    }

    #[must_use]
    pub fn cached_dependencies(&self, asset: AssetId) -> Option<&BTreeSet<AssetId>> {
        self.resolved
            .get(&asset)
            .map(|entry| &entry.transitive_dependencies)
    }

    pub(super) fn scope_to_schemas(&mut self, schemas: &ComponentSchemaCatalog) {
        let fingerprint = schemas.fingerprint();
        if self.schema_fingerprint != Some(fingerprint) {
            self.clear();
            self.schema_fingerprint = Some(fingerprint);
        }
    }

    pub(super) fn record_transitive_dependencies(
        &mut self,
        asset: AssetId,
        dependencies: &BTreeSet<AssetId>,
    ) {
        if let Some(entry) = self.resolved.get_mut(&asset) {
            entry
                .transitive_dependencies
                .extend(dependencies.iter().copied());
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn resolve<E: Display>(
        &mut self,
        asset: AssetId,
        schemas: &ComponentSchemaCatalog,
        mode: Mode,
        options: ExpandOptions,
        active_stack: &PrefabGraphStack,
        load: &mut impl FnMut(AssetId) -> Result<SceneDocument, E>,
        on_dependency: &mut impl FnMut(AssetId),
    ) -> Result<Rc<ResolvedPrefabVariant>, PrefabError> {
        self.scope_to_schemas(schemas);

        // ALWAYS check the active edge stack BEFORE serving any cache hit!
        if let Some(entry) = self.resolved.get(&asset) {
            let compatible = (!options.include_field_provenance
                || entry.resolved.has_field_provenance)
                && (mode != Mode::Strict || entry.resolved.strict);
            if compatible {
                check_cached_variant_cycles(active_stack, &entry.resolved.variant_edges)?;
                self.hits += 1;
                for &dep in &entry.transitive_dependencies {
                    on_dependency(dep);
                }
                return Ok(Rc::clone(&entry.resolved));
            }
        }

        self.misses += 1;
        let resolved = resolve_with_stack(
            asset,
            schemas,
            mode,
            options,
            active_stack,
            false,
            &mut self.raw_documents,
            load,
            on_dependency,
        )?;
        let resolved = Rc::new(resolved);
        let mut transitive_dependencies = resolved.variant_dependencies.clone();
        transitive_dependencies.insert(asset);
        self.resolved.insert(
            asset,
            CachedEntry {
                resolved: Rc::clone(&resolved),
                transitive_dependencies,
            },
        );
        Ok(resolved)
    }
}

fn check_cached_variant_cycles(
    active_stack: &PrefabGraphStack,
    variant_edges: &[PrefabGraphEdge],
) -> Result<(), PrefabError> {
    let mut temp_stack = active_stack.clone();
    for &edge in variant_edges {
        temp_stack.check_edge(edge.from, edge.to, edge.kind)?;
        temp_stack.push_edge(edge);
    }
    Ok(())
}

fn read_raw<E: Display>(
    asset: AssetId,
    raw_documents: &mut BTreeMap<AssetId, Rc<SceneDocument>>,
    load: &mut impl FnMut(AssetId) -> Result<SceneDocument, E>,
    on_dependency: &mut impl FnMut(AssetId),
) -> Result<Rc<SceneDocument>, PrefabError> {
    on_dependency(asset);
    if let Some(doc) = raw_documents.get(&asset) {
        return Ok(Rc::clone(doc));
    }
    let mut doc = load(asset).map_err(|e| PrefabError::Load {
        asset,
        message: e.to_string(),
    })?;
    doc.entities.sort_unstable_by_key(|row| row.id);
    let doc = Rc::new(doc);
    raw_documents.insert(asset, Rc::clone(&doc));
    Ok(doc)
}

#[allow(clippy::too_many_arguments)]
fn resolve_with_stack<E: Display>(
    prefab: AssetId,
    schemas: &ComponentSchemaCatalog,
    mode: Mode,
    options: ExpandOptions,
    active_stack: &PrefabGraphStack,
    materialize_forwarded: bool,
    raw_documents: &mut BTreeMap<AssetId, Rc<SceneDocument>>,
    load: &mut impl FnMut(AssetId) -> Result<SceneDocument, E>,
    on_dependency: &mut impl FnMut(AssetId),
) -> Result<ResolvedPrefabVariant, PrefabError> {
    let mut doc = read_raw(prefab, raw_documents, load, on_dependency)?;
    let mut stack = active_stack.clone();
    if stack.assets.last().copied() != Some(prefab) {
        stack.push_root(prefab);
    }

    let mut variant_edges = Vec::new();
    let mut variant_dependencies = BTreeSet::from([prefab]);
    let mut declaring_documents = BTreeMap::new();
    let mut layers: Vec<(AssetId, Rc<SceneDocument>)> = Vec::new();
    let mut current_asset = prefab;

    while let Some(variant) = &doc.variant {
        declaring_documents.insert(current_asset, doc.id);
        let base_asset = variant.base_prefab;
        stack.check_edge(current_asset, base_asset, PrefabEdgeKind::Variant)?;
        if layers.len() == MAX_PREFAB_VARIANT_DEPTH {
            return Err(PrefabError::Variant(Box::new(
                PrefabVariantError::DepthExceeded,
            )));
        }
        doc.validate()
            .map_err(|e| PrefabError::Variant(Box::new(PrefabVariantError::Document(e))))?;
        let edge = PrefabGraphEdge {
            from: current_asset,
            to: base_asset,
            kind: PrefabEdgeKind::Variant,
        };
        stack.push_edge(edge);
        variant_edges.push(edge);
        variant_dependencies.insert(base_asset);
        layers.push((current_asset, doc));
        current_asset = base_asset;
        doc = read_raw(base_asset, raw_documents, load, on_dependency)?;
    }

    if doc.entities.len() > MAX_EXPANDED_ENTITIES {
        return Err(if layers.is_empty() {
            PrefabError::EntityLimit {
                limit: MAX_EXPANDED_ENTITIES,
            }
        } else {
            PrefabError::Variant(Box::new(PrefabVariantError::EntityLimit))
        });
    }
    doc.validate().map_err(|source| {
        if layers.is_empty() {
            PrefabError::invalid_document(doc.id, source)
        } else {
            PrefabError::Variant(Box::new(PrefabVariantError::Document(source)))
        }
    })?;
    if !doc.animation_targets.is_empty() {
        return Err(if layers.is_empty() {
            PrefabError::FlattenedPrefab {
                asset: current_asset,
            }
        } else {
            PrefabError::Variant(Box::new(PrefabVariantError::InvalidBase))
        });
    }
    let root = {
        let mut roots = doc.entities.iter().filter(|e| e.parent.is_none());
        let first = roots.next().map(|e| e.id);
        let remaining = roots.count();
        match first {
            Some(id) if remaining == 0 => id,
            _ => {
                return Err(if layers.is_empty() {
                    PrefabError::InvalidRootCount {
                        asset: current_asset,
                        roots: remaining + usize::from(first.is_some()),
                    }
                } else {
                    PrefabError::Variant(Box::new(PrefabVariantError::InvalidBase))
                });
            }
        }
    };

    declaring_documents.insert(current_asset, doc.id);
    let mut declaring_assets = BTreeMap::new();
    let mut variant_field_layers: BTreeMap<
        EntityUuid,
        BTreeMap<ComponentTypeId, BTreeMap<String, Vec<FieldLayerContribution>>>,
    > = BTreeMap::new();
    for row in &doc.entities {
        declaring_assets.insert(row.id, current_asset);
        if options.include_field_provenance {
            record_base_component_provenance(
                &mut variant_field_layers,
                row,
                current_asset,
                PrefabEdgeKind::Mount,
                schemas,
            );
        }
    }

    if layers.is_empty() {
        return Ok(ResolvedPrefabVariant {
            document: doc,
            root,
            variant_edges,
            declaring_assets,
            declaring_documents,
            variant_dependencies,
            mount_layers: BTreeMap::new(),
            variant_override_counts: BTreeMap::new(),
            variant_field_layers,
            deferred_overrides: Vec::new(),
            has_field_provenance: options.include_field_provenance,
            strict: mode == Mode::Strict,
        });
    }

    let mut result = Rc::unwrap_or_clone(doc);
    result.entities.sort_unstable_by_key(|row| row.id);
    let mut mount_layers: BTreeMap<EntityUuid, Vec<VariantMountLayer>> = BTreeMap::new();
    let mut variant_override_counts: BTreeMap<EntityUuid, u32> = BTreeMap::new();
    let mut deferred_overrides = Vec::new();

    for (layer_asset, layer_doc) in layers.into_iter().rev() {
        let edits = layer_doc
            .variant
            .as_ref()
            .ok_or_else(|| PrefabError::Variant(Box::new(PrefabVariantError::InvalidBase)))?;
        result.id = layer_doc.id;
        for (name, record) in &layer_doc.assets {
            if result
                .assets
                .get(name)
                .is_some_and(|old| old.id != record.id)
            {
                return Err(PrefabError::Variant(Box::new(
                    PrefabVariantError::AliasConflict(name.clone()),
                )));
            }
            result.assets.insert(name.clone(), record.clone());
        }
        edits
            .apply_layered(
                &mut result,
                root,
                layer_asset,
                schemas,
                mode,
                options,
                &mut declaring_assets,
                &mut mount_layers,
                &mut variant_override_counts,
                &mut variant_field_layers,
                &mut deferred_overrides,
                materialize_forwarded,
                &mut |asset, path| {
                    let mut nested = stack.clone();
                    if nested
                        .edges
                        .iter()
                        .filter(|e| e.kind == PrefabEdgeKind::Mount)
                        .count()
                        >= super::MAX_PREFAB_DEPTH
                    {
                        return None;
                    }
                    nested
                        .check_edge(current_asset, asset, PrefabEdgeKind::Mount)
                        .ok()?;
                    nested.push_edge(PrefabGraphEdge {
                        from: current_asset,
                        to: asset,
                        kind: PrefabEdgeKind::Mount,
                    });
                    let source = resolve_with_stack(
                        asset,
                        schemas,
                        mode,
                        options,
                        &nested,
                        true,
                        raw_documents,
                        load,
                        on_dependency,
                    )
                    .ok()?;
                    let target = match path.child_path() {
                        [] => source.root,
                        [id] => *id,
                        _ => return None,
                    };
                    let row = source.document.entities.iter().find(|e| e.id == target)?;
                    row.components
                        .get(path.component())?
                        .value()?
                        .read_path_with_schema(
                            path.field(),
                            find_schema(schemas, path.component())?,
                        )
                        .ok()
                },
            )
            .map_err(|e| PrefabError::Variant(Box::new(e)))?;
    }

    Ok(ResolvedPrefabVariant {
        document: Rc::new(result),
        root,
        variant_edges,
        declaring_assets,
        declaring_documents,
        variant_dependencies,
        mount_layers,
        variant_override_counts,
        variant_field_layers,
        deferred_overrides,
        has_field_provenance: options.include_field_provenance,
        strict: mode == Mode::Strict,
    })
}

pub(super) fn record_base_component_provenance(
    out: &mut BTreeMap<
        EntityUuid,
        BTreeMap<ComponentTypeId, BTreeMap<String, Vec<FieldLayerContribution>>>,
    >,
    row: &SceneEntity,
    asset: AssetId,
    kind: PrefabEdgeKind,
    schemas: &ComponentSchemaCatalog,
) {
    for (comp_id, record) in &row.components {
        let Some(value) = record.value() else {
            continue;
        };
        let entry = out
            .entry(row.id)
            .or_default()
            .entry(comp_id.clone())
            .or_default();
        if let Some(schema) = find_schema(schemas, comp_id) {
            for field in schema.fields() {
                if value.get_path(field.path()).is_ok() || field.default_value().is_some() {
                    let field_key = field.path().to_string();
                    entry
                        .entry(field_key.clone())
                        .or_default()
                        .push(FieldLayerContribution {
                            asset: Some(asset),
                            kind,
                            address: field_key,
                            overridden: false,
                        });
                }
            }
        } else {
            entry
                .entry(String::new())
                .or_default()
                .push(FieldLayerContribution {
                    asset: Some(asset),
                    kind,
                    address: String::new(),
                    overridden: false,
                });
        }
    }
}

/// Resolve only inheritance, preserving prefab-local references for normal expansion.
/// The result carries the leaf document ID and is independent of prior resolutions.
pub fn resolve_prefab_variant_chain<E: Display>(
    prefab: AssetId,
    source: &SceneDocument,
    schemas: &ComponentSchemaCatalog,
    mut load: impl FnMut(AssetId) -> Result<SceneDocument, E>,
) -> Result<SceneDocument, PrefabVariantError> {
    let mut source = source.clone();
    source.entities.sort_unstable_by_key(|row| row.id);
    let mut documents = BTreeMap::from([(prefab, Rc::new(source))]);
    let resolved = resolve_with_stack(
        prefab,
        schemas,
        Mode::Strict,
        ExpandOptions::default(),
        &PrefabGraphStack::default(),
        true,
        &mut documents,
        &mut load,
        &mut |_| {},
    )
    .map_err(|err| match err {
        PrefabError::Variant(error) => *error,
        PrefabError::GraphCycle { edges } => PrefabVariantError::InheritanceCycle {
            asset: edges.last().map_or(prefab, |e| e.to),
        },
        PrefabError::Load { asset, message } => PrefabVariantError::Load { asset, message },
        PrefabError::InvalidDocument(error) => PrefabVariantError::Document(error.source),
        PrefabError::EntityLimit { .. } => PrefabVariantError::EntityLimit,
        _ => PrefabVariantError::InvalidBase,
    })?;
    drop(documents);
    Ok(Rc::unwrap_or_clone(resolved.document))
}

type MountedValue<'a> = dyn FnMut(AssetId, &PrefabOverridePath) -> Option<ComponentValue> + 'a;

enum VariantEditTarget {
    Direct {
        row_index: usize,
    },
    ForwardedMount {
        mount_index: usize,
        mount_id: EntityUuid,
        sub_address: String,
    },
}

impl PrefabVariant {
    #[allow(clippy::too_many_arguments)]
    fn apply_layered(
        &self,
        doc: &mut SceneDocument,
        root: EntityUuid,
        layer_asset: AssetId,
        schemas: &ComponentSchemaCatalog,
        mode: Mode,
        options: ExpandOptions,
        declaring_assets: &mut BTreeMap<EntityUuid, AssetId>,
        mount_layers: &mut BTreeMap<EntityUuid, Vec<VariantMountLayer>>,
        variant_override_counts: &mut BTreeMap<EntityUuid, u32>,
        variant_field_layers: &mut BTreeMap<
            EntityUuid,
            BTreeMap<ComponentTypeId, BTreeMap<String, Vec<FieldLayerContribution>>>,
        >,
        deferred_overrides: &mut Vec<VariantDeferredOverride>,
        materialize_forwarded_into_doc: bool,
        mounted_value: &mut MountedValue<'_>,
    ) -> Result<(), PrefabVariantError> {
        let mut children = BTreeMap::<_, Vec<_>>::new();
        let mut inherited = BTreeSet::new();
        for row in &doc.entities {
            inherited.insert(row.id);
            if let Some(parent) = row.parent {
                children.entry(parent).or_default().push(row.id);
            }
        }
        let mut pending = Vec::new();
        for &id in &self.removed_children {
            if id == root || !inherited.contains(&id) {
                return Err(PrefabVariantError::InvalidRemoval(id));
            }
            pending.push(id);
        }
        let mut removed = BTreeSet::new();
        while let Some(id) = pending.pop() {
            if removed.insert(id)
                && let Some(rows) = children.remove(&id)
            {
                pending.extend(rows);
            }
        }
        doc.entities.retain(|row| !removed.contains(&row.id));
        deferred_overrides.retain(|edit| !removed.contains(&edit.local_target));
        for id in &removed {
            declaring_assets.remove(id);
            mount_layers.remove(id);
            variant_override_counts.remove(id);
            variant_field_layers.remove(id);
        }
        if self.added_children.len() > MAX_EXPANDED_ENTITIES - doc.entities.len() {
            return Err(PrefabVariantError::EntityLimit);
        }
        for child in &self.added_children {
            if child.parent.is_none() || inherited.contains(&child.id) {
                return Err(PrefabVariantError::InvalidAddition(child.id));
            }
        }
        self.apply_fields_layered(
            doc,
            root,
            layer_asset,
            schemas,
            mode,
            options,
            mount_layers,
            variant_override_counts,
            variant_field_layers,
            deferred_overrides,
            materialize_forwarded_into_doc,
            mounted_value,
        )?;
        for child in &self.added_children {
            declaring_assets.insert(child.id, layer_asset);
            if options.include_field_provenance {
                record_base_component_provenance(
                    variant_field_layers,
                    child,
                    layer_asset,
                    PrefabEdgeKind::Variant,
                    schemas,
                );
            }
        }
        doc.entities.extend_from_slice(&self.added_children);
        doc.entities.sort_unstable_by_key(|row| row.id);
        doc.validate()?;
        Ok(())
    }

    fn resolve_target_row(
        doc: &SceneDocument,
        root: EntityUuid,
        ids: &[EntityUuid],
        tail: &str,
        schemas: &ComponentSchemaCatalog,
    ) -> Result<VariantEditTarget, PrefabOverrideError> {
        let root_index = doc
            .entities
            .binary_search_by_key(&root, |e| e.id)
            .map_err(|_| PrefabOverrideError::MissingTarget)?;
        let root_row = &doc.entities[root_index];

        match ids {
            [] => {
                if root_row.prefab.is_some()
                    && PrefabOverridePath::parse_target(Vec::new(), tail, schemas, root_row)
                        .is_err()
                {
                    Ok(VariantEditTarget::ForwardedMount {
                        mount_index: root_index,
                        mount_id: root,
                        sub_address: tail.to_owned(),
                    })
                } else {
                    Ok(VariantEditTarget::Direct {
                        row_index: root_index,
                    })
                }
            }
            [first, rest @ ..] => {
                if let Ok(index) = doc.entities.binary_search_by_key(first, |e| e.id) {
                    let row = &doc.entities[index];
                    if rest.is_empty() {
                        if row.prefab.is_some()
                            && PrefabOverridePath::parse_target(Vec::new(), tail, schemas, row)
                                .is_err()
                        {
                            Ok(VariantEditTarget::ForwardedMount {
                                mount_index: index,
                                mount_id: *first,
                                sub_address: tail.to_owned(),
                            })
                        } else {
                            Ok(VariantEditTarget::Direct { row_index: index })
                        }
                    } else if row.prefab.is_some() {
                        // Nested mount consumes one segment (`first`); remaining segments route
                        // into the mounted prefab's namespace.
                        Ok(VariantEditTarget::ForwardedMount {
                            mount_index: index,
                            mount_id: *first,
                            sub_address: format_child_address(rest, tail),
                        })
                    } else {
                        // Ordinary parent/child rows NEVER consume `child:` segments.
                        Err(PrefabOverrideError::InvalidPath)
                    }
                } else if root_row.prefab.is_some() {
                    // Delegated root shares its mount namespace and consumes 0 segments.
                    Ok(VariantEditTarget::ForwardedMount {
                        mount_index: root_index,
                        mount_id: root,
                        sub_address: format_child_address(ids, tail),
                    })
                } else {
                    Err(PrefabOverrideError::MissingTarget)
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_fields_layered(
        &self,
        doc: &mut SceneDocument,
        root: EntityUuid,
        layer_asset: AssetId,
        schemas: &ComponentSchemaCatalog,
        mode: Mode,
        options: ExpandOptions,
        mount_layers: &mut BTreeMap<EntityUuid, Vec<VariantMountLayer>>,
        variant_override_counts: &mut BTreeMap<EntityUuid, u32>,
        variant_field_layers: &mut BTreeMap<
            EntityUuid,
            BTreeMap<ComponentTypeId, BTreeMap<String, Vec<FieldLayerContribution>>>,
        >,
        deferred_overrides: &mut Vec<VariantDeferredOverride>,
        materialize_forwarded_into_doc: bool,
        mounted_value: &mut MountedValue<'_>,
    ) -> Result<(), PrefabVariantError> {
        type ForwardedMountMaps = BTreeMap<
            (usize, EntityUuid),
            (
                BTreeMap<String, RawRon>,
                BTreeMap<String, RawKeyedListPatch>,
            ),
        >;
        let mut forwarded_by_mount: ForwardedMountMaps = BTreeMap::new();
        let groups = SparseEditLayerRef::from(self).group(|address, edit| {
            let invalid = |e| PrefabVariantError::field(address, e);
            let (ids, tail) = split_target(address).map_err(invalid)?;
            match Self::resolve_target_row(doc, root, &ids, tail, schemas).map_err(invalid)? {
                VariantEditTarget::Direct { row_index } => {
                    let path = PrefabOverridePath::parse_target(
                        Vec::new(),
                        tail,
                        schemas,
                        &doc.entities[row_index],
                    )
                    .map_err(invalid)?;
                    Ok::<_, PrefabVariantError>(Some((row_index, path)))
                }
                VariantEditTarget::ForwardedMount {
                    mount_index,
                    mount_id,
                    sub_address,
                } => {
                    let (fields, patches) = forwarded_by_mount
                        .entry((mount_index, mount_id))
                        .or_default();
                    match edit {
                        RawEdit::Scalar(raw) => {
                            fields.insert(sub_address, raw.clone());
                        }
                        RawEdit::Patch(raw) => {
                            patches.insert(sub_address, raw.clone());
                        }
                    }
                    Ok(None)
                }
            }
        })?;
        for ((index, component), group) in groups {
            let row = &mut doc.entities[index];
            let entity_id = row.id;
            let record = row.components.get_mut(&component).ok_or_else(|| {
                PrefabVariantError::field(
                    group.first(),
                    PrefabOverrideError::MissingComponent(component.clone()),
                )
            })?;
            if matches!(record, SceneComponent::Unknown(_)) && mode != Mode::Strict {
                group
                    .check_declared_paths()
                    .map_err(|(a, e)| PrefabVariantError::field(a, e))?;
                deferred_overrides.extend(group.addresses().map(|address| {
                    VariantDeferredOverride {
                        local_target: entity_id,
                        address: address.to_owned(),
                        component: component.clone(),
                    }
                }));
                continue;
            }
            let context = LayerContext {
                schemas,
                assets: &doc.assets,
                asset: Some(layer_asset),
                kind: PrefabEdgeKind::Variant,
                mount_semantics: false,
                provenance: options.include_field_provenance.then(|| {
                    variant_field_layers
                        .entry(entity_id)
                        .or_default()
                        .entry(component.clone())
                        .or_default()
                }),
            };
            let count = group
                .apply(entity_id, &component, record, context)
                .map_err(|(a, e)| PrefabVariantError::field(&a, e))?;
            *variant_override_counts.entry(entity_id).or_default() += count;
        }

        for ((mount_index, mount_id), (overrides, keyed_list_patches)) in forwarded_by_mount {
            if materialize_forwarded_into_doc {
                // Expansion checks concrete aliases against the mounted value. Standalone
                // materialization must reject overlapping edits before folding layers.
                let layer = SparseEditLayerRef {
                    overrides: &overrides,
                    override_baselines: &self.override_baselines,
                    keyed_list_patches: &keyed_list_patches,
                };
                let groups = layer.group(|address, _| {
                    let path = PrefabOverridePath::parse(address, schemas)
                        .map_err(|e| PrefabVariantError::field(address, e))?;
                    Ok::<_, PrefabVariantError>(Some((path.child_path().to_vec(), path)))
                })?;
                for group in groups.values() {
                    group
                        .check_declared_paths()
                        .map_err(|(a, e)| PrefabVariantError::field(a, e))?;
                }
                if let Some(mount) = doc.entities[mount_index].prefab.as_mut() {
                    materialize_forwarded_edits(
                        mount,
                        &overrides,
                        &keyed_list_patches,
                        schemas,
                        &doc.assets,
                        mounted_value,
                    )?;
                }
            } else {
                mount_layers
                    .entry(mount_id)
                    .or_default()
                    .push(VariantMountLayer {
                        asset: layer_asset,
                        assets: doc.assets.clone(),
                        overrides,
                        keyed_list_patches,
                    });
            }
        }
        Ok(())
    }
}

fn same_target_and_overlap(left: &PrefabOverridePath, right: &PrefabOverridePath) -> bool {
    left.child_path() == right.child_path()
        && left.component() == right.component()
        && paths_overlap(left.field(), right.field())
}

fn build_single_key_patch(
    list_shape: &ComponentValueShape,
    item_key: ComponentPropertyKey,
    field_tail: &[ComponentFieldPathSegment],
    value: ComponentValue,
) -> Option<KeyedListPatch> {
    let mut unwrapped = list_shape;
    while let ComponentValueShape::Optional { value } = unwrapped {
        unwrapped = value;
    }
    let ComponentValueShape::KeyedList { item, key } = unwrapped else {
        return None;
    };
    let ComponentValueShape::Record { members } = item.as_ref() else {
        return None;
    };
    let key_member = members.iter().find(|m| m.id.as_ref() == Some(key))?;
    let mut patch = KeyedListPatch::default();
    let fields = patch.patch.entry(item_key).or_default();
    if field_tail.is_empty() {
        for member in members {
            if member.name == key_member.name {
                continue;
            }
            let fp = ComponentFieldPath::from_fields([member.name.as_str()]);
            if let Some(v) = value.get(&member.name) {
                fields.insert(fp, v.clone());
            } else if matches!(member.shape, ComponentValueShape::Optional { .. }) {
                fields.insert(fp, ComponentValue::Null);
            }
        }
    } else {
        fields.insert(ComponentFieldPath::new(field_tail.iter().cloned()), value);
    }
    Some(patch)
}

fn materialize_forwarded_edits(
    mount: &mut super::super::PrefabInstance,
    overrides: &BTreeMap<String, RawRon>,
    keyed_list_patches: &BTreeMap<String, RawKeyedListPatch>,
    schemas: &ComponentSchemaCatalog,
    assets: &BTreeMap<String, SceneAssetRecord>,
    mounted_value: &mut MountedValue<'_>,
) -> Result<(), PrefabVariantError> {
    // 1. Materialize scalar/field overrides cleanly, respecting prefix overlaps, ancestor folding,
    //    and existing keyed_list_patches on the base mount.
    for (sub_addr, raw) in overrides {
        let invalid = |err| PrefabVariantError::field(sub_addr, err);
        let sub_path = PrefabOverridePath::parse(sub_addr, schemas).ok();

        // Check if an existing base-mount keyed_list_patch is a strict ancestor of `sub_addr`.
        if let Some(ref sp) = sub_path {
            let ancestor_patch = mount.keyed_list_patches.iter().find_map(|(p_addr, p_raw)| {
                let pp = PrefabOverridePath::parse(p_addr, schemas).ok()?;
                if pp.child_path() == sp.child_path() && pp.component() == sp.component() {
                    let rest = sp.field().segments().strip_prefix(pp.field().segments())?;
                    if !rest.is_empty() {
                        return Some((p_addr.clone(), pp, p_raw.clone(), rest.to_vec()));
                    }
                }
                None
            });
            if let Some((p_addr, pp, p_raw, rest)) = ancestor_patch {
                let Some((ComponentFieldPathSegment::Key(item_key), field_tail)) =
                    rest.split_first()
                else {
                    return Err(invalid(PrefabOverrideError::OverlappingKeyedListPatch {
                        patch: p_addr,
                        override_address: sub_addr.clone(),
                    }));
                };
                let (list_shape, base_patch) =
                    decode_keyed_list_patch(&pp, &p_addr, &p_raw, schemas, assets)
                        .map_err(invalid)?;
                let child_val = decode_override_value(sp, raw, schemas, assets).map_err(invalid)?;
                if let Some(delta) =
                    build_single_key_patch(&list_shape, item_key.clone(), field_tail, child_val)
                {
                    let composed =
                        compose_keyed_list_patches(&base_patch, &delta, &list_shape, None, None)
                            .map_err(|err| {
                                invalid(PrefabOverrideError::KeyedListPatch(
                                    p_addr.clone(),
                                    Box::new(err),
                                ))
                            })?;
                    let encoded = encode_keyed_list_patch(&pp, &p_addr, &composed, schemas, assets)
                        .map_err(invalid)?;
                    mount.keyed_list_patches.insert(p_addr, encoded);
                    continue;
                }
            }

            // Check if an existing base-mount override is a strict ancestor of `sub_addr`.
            let ancestor_ov = mount.overrides.iter().find_map(|(ov_addr, ov_raw)| {
                let op = PrefabOverridePath::parse(ov_addr, schemas).ok()?;
                if op.child_path() == sp.child_path() && op.component() == sp.component() {
                    let rest = sp.field().segments().strip_prefix(op.field().segments())?;
                    if !rest.is_empty() {
                        return Some((ov_addr.clone(), op, ov_raw.clone(), rest.to_vec()));
                    }
                }
                None
            });
            if let Some((ov_addr, op, ov_raw, rest)) = ancestor_ov {
                let mut parent_val =
                    decode_override_value(&op, &ov_raw, schemas, assets).map_err(invalid)?;
                let child_val = decode_override_value(sp, raw, schemas, assets).map_err(invalid)?;
                let rest_path = ComponentFieldPath::new(rest);
                if let Ok(Some(parent_shape)) = op.value_shape(schemas) {
                    let resolved = parent_val
                        .resolve_set_path_with_shape(&rest_path, &parent_shape)
                        .map_err(|e| invalid(e.into()))?;
                    parent_val
                        .set_path(&resolved, child_val)
                        .map_err(|e| invalid(e.into()))?;
                } else {
                    parent_val
                        .set_path(&rest_path, child_val)
                        .map_err(|e| invalid(e.into()))?;
                }
                let encoded =
                    encode_override_value(&op, &parent_val, schemas, assets).map_err(invalid)?;
                mount.overrides.insert(ov_addr, encoded);
                continue;
            }
        }

        // Remove any prefix-overlapping base overrides and keyed_list_patches before inserting.
        let rm_patches: Vec<String> = mount
            .keyed_list_patches
            .keys()
            .filter(|addr| {
                *addr == sub_addr
                    || sub_path.as_ref().is_some_and(|sp| {
                        PrefabOverridePath::parse(addr, schemas)
                            .ok()
                            .is_some_and(|pp| same_target_and_overlap(sp, &pp))
                    })
            })
            .cloned()
            .collect();
        for k in rm_patches {
            mount.keyed_list_patches.remove(&k);
            mount.override_baselines.remove(&k);
        }
        let rm_overrides: Vec<String> = mount
            .overrides
            .keys()
            .filter(|addr| {
                *addr == sub_addr
                    || sub_path.as_ref().is_some_and(|sp| {
                        PrefabOverridePath::parse(addr, schemas)
                            .ok()
                            .is_some_and(|op| same_target_and_overlap(sp, &op))
                    })
            })
            .cloned()
            .collect();
        for k in rm_overrides {
            mount.overrides.remove(&k);
            mount.override_baselines.remove(&k);
        }
        mount.overrides.insert(sub_addr.clone(), raw.clone());
    }

    // 2. Materialize keyed_list_patches, composing with existing base mount patches and folding
    //    overlapping base mount overrides cleanly instead of overwriting or leaving conflicts.
    for (sub_addr, raw_patch) in keyed_list_patches {
        let invalid = |err| PrefabVariantError::field(sub_addr, err);
        let sub_path = PrefabOverridePath::parse(sub_addr, schemas).ok();

        if let Some(ref sp) = sub_path {
            let (list_shape, variant_patch) =
                decode_keyed_list_patch(sp, sub_addr, raw_patch, schemas, assets)
                    .map_err(invalid)?;

            // Check if base mount already owns a whole-list or ancestor override covering `sp`.
            let covering_ov = mount.overrides.iter().find_map(|(ov_addr, ov_raw)| {
                let op = PrefabOverridePath::parse(ov_addr, schemas).ok()?;
                if op.child_path() == sp.child_path() && op.component() == sp.component() {
                    let rest = sp.field().segments().strip_prefix(op.field().segments())?;
                    return Some((ov_addr.clone(), op, ov_raw.clone(), rest.to_vec()));
                }
                None
            });
            if let Some((ov_addr, op, ov_raw, rest)) = covering_ov {
                let mut parent_val =
                    decode_override_value(&op, &ov_raw, schemas, assets).map_err(invalid)?;
                if rest.is_empty() {
                    let patched = variant_patch
                        .validate_and_apply(&parent_val, &list_shape)
                        .map_err(|err| {
                            invalid(PrefabOverrideError::KeyedListPatch(
                                sub_addr.clone(),
                                Box::new(err),
                            ))
                        })?;
                    let encoded =
                        encode_override_value(&op, &patched, schemas, assets).map_err(invalid)?;
                    mount.overrides.insert(ov_addr, encoded);
                } else {
                    let rest_path = ComponentFieldPath::new(rest);
                    let resolved = if let Ok(Some(parent_shape)) = op.value_shape(schemas) {
                        parent_val
                            .resolve_path_with_shape(&rest_path, &parent_shape)
                            .map_err(|e| invalid(e.into()))?
                    } else {
                        rest_path
                    };
                    let current_list = parent_val
                        .read_path(&resolved)
                        .map_err(|e| invalid(e.into()))?;
                    let patched = variant_patch
                        .validate_and_apply(&current_list, &list_shape)
                        .map_err(|err| {
                            invalid(PrefabOverrideError::KeyedListPatch(
                                sub_addr.clone(),
                                Box::new(err),
                            ))
                        })?;
                    parent_val
                        .set_path(&resolved, patched)
                        .map_err(|e| invalid(e.into()))?;
                    let encoded = encode_override_value(&op, &parent_val, schemas, assets)
                        .map_err(invalid)?;
                    mount.overrides.insert(ov_addr, encoded);
                }
                continue;
            }

            // Replay inherited descendant patches in the mounted namespace. Feed their
            // results into the same keyed field composer as ordinary child overrides.
            let overlaps: Vec<_> = mount
                .keyed_list_patches
                .keys()
                .filter_map(|addr| {
                    let pp = PrefabOverridePath::parse(addr, schemas).ok()?;
                    (pp != *sp && same_target_and_overlap(sp, &pp)).then(|| (addr.clone(), pp))
                })
                .collect();
            for (addr, pp) in overlaps {
                let conflict = || {
                    invalid(PrefabOverrideError::OverlappingKeyedListPatch {
                        patch: sub_addr.clone(),
                        override_address: addr.clone(),
                    })
                };
                let Some([ComponentFieldPathSegment::Key(_), ..]) =
                    pp.field().segments().strip_prefix(sp.field().segments())
                else {
                    return Err(conflict());
                };
                let base = mounted_value(mount.asset, &pp).ok_or_else(conflict)?;
                let (shape, patch) = decode_keyed_list_patch(
                    &pp,
                    &addr,
                    &mount.keyed_list_patches[&addr],
                    schemas,
                    assets,
                )
                .map_err(invalid)?;
                let result = patch.validate_and_apply(&base, &shape).map_err(|e| {
                    invalid(PrefabOverrideError::KeyedListPatch(
                        addr.clone(),
                        Box::new(e),
                    ))
                })?;
                let raw = encode_override_value(&pp, &result, schemas, assets).map_err(invalid)?;
                mount.keyed_list_patches.remove(&addr);
                mount.overrides.insert(addr, raw);
            }

            // Absorb any strict child overrides under `sp` from `mount.overrides` into a seed patch.
            let mut seed_patch = KeyedListPatch::default();
            let child_ovs: Vec<(
                String,
                PrefabOverridePath,
                RawRon,
                Vec<ComponentFieldPathSegment>,
            )> = mount
                .overrides
                .iter()
                .filter_map(|(ov_addr, ov_raw)| {
                    let op = PrefabOverridePath::parse(ov_addr, schemas).ok()?;
                    if op.child_path() == sp.child_path() && op.component() == sp.component() {
                        let rest = op
                            .field()
                            .segments()
                            .strip_prefix(sp.field().segments())?
                            .to_vec();
                        if !rest.is_empty() {
                            return Some((ov_addr.clone(), op, ov_raw.clone(), rest));
                        }
                    }
                    None
                })
                .collect();
            for (ov_addr, op, ov_raw, rest) in child_ovs {
                mount.overrides.remove(&ov_addr);
                mount.override_baselines.remove(&ov_addr);
                if let Some((ComponentFieldPathSegment::Key(item_key), field_tail)) =
                    rest.split_first()
                {
                    let val =
                        decode_override_value(&op, &ov_raw, schemas, assets).map_err(invalid)?;
                    let delta =
                        build_single_key_patch(&list_shape, item_key.clone(), field_tail, val)
                            .ok_or_else(|| invalid(PrefabOverrideError::InvalidPath))?;
                    seed_patch =
                        compose_keyed_list_patches(&seed_patch, &delta, &list_shape, None, None)
                            .map_err(|err| {
                                invalid(PrefabOverrideError::KeyedListPatch(
                                    sub_addr.clone(),
                                    Box::new(err),
                                ))
                            })?;
                } else {
                    // A standalone chain has no mounted list from which to resolve an index.
                    return Err(invalid(PrefabOverrideError::OverlappingKeyedListPatch {
                        patch: sub_addr.clone(),
                        override_address: ov_addr,
                    }));
                }
            }

            // Check if base mount already has a keyed_list_patch at the same address/path.
            let existing_same = mount.keyed_list_patches.iter().find_map(|(p_addr, p_raw)| {
                let pp = PrefabOverridePath::parse(p_addr, schemas).ok()?;
                (pp == *sp).then(|| (p_addr.clone(), p_raw.clone()))
            });
            let mut base_patch = if let Some((existing_addr, existing_raw)) = existing_same {
                mount.keyed_list_patches.remove(&existing_addr);
                decode_keyed_list_patch(sp, &existing_addr, &existing_raw, schemas, assets)
                    .map_err(invalid)?
                    .1
            } else {
                KeyedListPatch::default()
            };

            if !seed_patch.is_empty() {
                base_patch =
                    compose_keyed_list_patches(&base_patch, &seed_patch, &list_shape, None, None)
                        .map_err(|err| {
                        invalid(PrefabOverrideError::KeyedListPatch(
                            sub_addr.clone(),
                            Box::new(err),
                        ))
                    })?;
            }
            let composed = if base_patch.is_empty() {
                variant_patch
            } else {
                compose_keyed_list_patches(&base_patch, &variant_patch, &list_shape, None, None)
                    .map_err(|err| {
                        invalid(PrefabOverrideError::KeyedListPatch(
                            sub_addr.clone(),
                            Box::new(err),
                        ))
                    })?
            };
            if composed.is_empty() {
                mount.keyed_list_patches.remove(sub_addr);
                mount.override_baselines.remove(sub_addr);
            } else {
                let encoded = encode_keyed_list_patch(sp, sub_addr, &composed, schemas, assets)
                    .map_err(invalid)?;
                mount.keyed_list_patches.insert(sub_addr.clone(), encoded);
            }
        } else {
            mount.overrides.remove(sub_addr);
            mount
                .keyed_list_patches
                .insert(sub_addr.clone(), raw_patch.clone());
        }
    }
    Ok(())
}
