use super::budget;
use std::sync::Arc;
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
        compose_keyed_list_patches, decode_budgeted_patch, encode_keyed_list_patch,
        encode_override_value, find_schema, format_child_address, keyed_list::KeyedListDescriptor,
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
    #[error("prefab content exceeds {limit} bytes")]
    ContentByteLimit { limit: usize },
    #[error(transparent)]
    Mounted(Box<PrefabError>),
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
    pub(super) assets: Arc<BTreeMap<String, SceneAssetRecord>>,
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

#[path = "cache.rs"]
mod cache;
pub use cache::PrefabResolverCache;
use cache::{RawDocuments, read_raw};

#[allow(clippy::too_many_arguments)]
fn resolve_with_stack<E: Display>(
    prefab: AssetId,
    schemas: &ComponentSchemaCatalog,
    mode: Mode,
    options: ExpandOptions,
    active_stack: &PrefabGraphStack,
    materialize_forwarded: bool,
    raw_documents: &mut RawDocuments,
    load: &mut impl FnMut(AssetId) -> Result<SceneDocument, E>,
    on_dependency: &mut impl FnMut(AssetId),
) -> Result<ResolvedPrefabVariant, PrefabError> {
    let budget = raw_documents.budget.clone();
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

    budget.charge(64 * doc.entities.len())?;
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
                &budget,
            )?;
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

    budget.charge(budget::document(&doc))?;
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
        budget.charge(budget::document(&layer_doc))?;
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
                &budget,
                &mut |asset, path| {
                    let mut nested = stack.clone();
                    // Keep only the active prefix ending at the layer that declared this edit.
                    if let Some(pos) = nested.assets.iter().position(|&id| id == layer_asset) {
                        nested.restore((pos + 1, pos));
                    }
                    nested
                        .check_edge(layer_asset, asset, PrefabEdgeKind::Mount)
                        .map_err(variant_error)?;
                    if nested
                        .edges
                        .iter()
                        .filter(|e| e.kind == PrefabEdgeKind::Mount)
                        .count()
                        >= super::MAX_PREFAB_DEPTH
                    {
                        return Err(variant_error(PrefabError::DepthLimit {
                            asset,
                            limit: super::MAX_PREFAB_DEPTH,
                        }));
                    }
                    nested.push_edge(PrefabGraphEdge {
                        from: layer_asset,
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
                    .map_err(variant_error)?;
                    let target = match path.child_path() {
                        [] => source.root,
                        [id] => *id,
                        _ => return Ok(None),
                    };
                    let Some(value) = source
                        .document
                        .entities
                        .binary_search_by_key(&target, |e| e.id)
                        .ok()
                        .and_then(|i| source.document.entities[i].components.get(path.component()))
                        .and_then(SceneComponent::value)
                    else {
                        return Ok(None);
                    };
                    let Some(schema) = find_schema(schemas, path.component()) else {
                        return Ok(None);
                    };
                    raw_documents
                        .budget
                        .charge(value.retained_bytes())
                        .map_err(variant_error)?;
                    Ok(value.read_path_with_schema(path.field(), schema).ok())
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
    budget: &budget::Budget,
) -> Result<(), PrefabError> {
    for (comp_id, record) in &row.components {
        let Some(value) = record.value() else {
            continue;
        };
        budget.charge(192 + comp_id.as_str().len())?;
        let entry = out
            .entry(row.id)
            .or_default()
            .entry(comp_id.clone())
            .or_default();
        if let Some(schema) = find_schema(schemas, comp_id) {
            for field in schema.fields() {
                if value.get_path(field.path()).is_ok() || field.default_value().is_some() {
                    let field_key = field.path().to_string();
                    budget.charge(128 + field_key.len() * 2)?;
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
    Ok(())
}

/// Resolve only inheritance, preserving prefab-local references for normal expansion.
/// The result carries the leaf document ID and is independent of prior resolutions.
pub fn resolve_prefab_variant_chain<E: Display>(
    prefab: AssetId,
    source: &SceneDocument,
    schemas: &ComponentSchemaCatalog,
    mut load: impl FnMut(AssetId) -> Result<SceneDocument, E>,
) -> Result<SceneDocument, PrefabVariantError> {
    let mut documents = RawDocuments::with_live(prefab, source).map_err(variant_error)?;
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
    .map_err(variant_error)?;
    drop(documents);
    Ok(Rc::unwrap_or_clone(resolved.document))
}

fn variant_error(err: PrefabError) -> PrefabVariantError {
    match err {
        PrefabError::Variant(error) => *error,
        PrefabError::GraphCycle { edges } => match edges.last() {
            Some(edge) if edges.iter().all(|e| e.kind == PrefabEdgeKind::Variant) => {
                PrefabVariantError::InheritanceCycle { asset: edge.to }
            }
            _ => PrefabVariantError::Mounted(Box::new(PrefabError::GraphCycle { edges })),
        },
        PrefabError::Load { asset, message } => PrefabVariantError::Load { asset, message },
        PrefabError::InvalidDocument(error) => PrefabVariantError::Document(error.source),
        PrefabError::EntityLimit { .. } => PrefabVariantError::EntityLimit,
        PrefabError::ContentByteLimit { limit } => PrefabVariantError::ContentByteLimit { limit },
        other => PrefabVariantError::Mounted(Box::new(other)),
    }
}

type MountedValue<'a> = dyn FnMut(AssetId, &PrefabOverridePath) -> Result<Option<ComponentValue>, PrefabVariantError>
    + 'a;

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
        budget: &budget::Budget,
        mounted_value: &mut MountedValue<'_>,
    ) -> Result<(), PrefabVariantError> {
        budget
            .charge(128 * doc.entities.len())
            .map_err(variant_error)?;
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
            budget,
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
                    budget,
                )
                .map_err(variant_error)?;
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
        budget: &budget::Budget,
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
        let mut originals = BTreeMap::<_, &str>::new();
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
                    let canonical = PrefabOverridePath::parse(&sub_address, schemas)
                        .map(|p| p.canonical_key(schemas))
                        .unwrap_or_else(|_| sub_address.clone());
                    match originals.entry((mount_id, canonical)) {
                        std::collections::btree_map::Entry::Occupied(first) => {
                            return Err(invalid(PrefabOverrideError::OverlappingField(
                                (*first.get()).to_owned(),
                            )));
                        }
                        std::collections::btree_map::Entry::Vacant(slot) => {
                            slot.insert(address);
                        }
                    }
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
                budget,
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

        if !forwarded_by_mount.is_empty() && !materialize_forwarded_into_doc {
            budget
                .charge(budget::assets(&doc.assets))
                .map_err(variant_error)?;
        }
        let mut shared_assets = None;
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
                        budget,
                        mounted_value,
                    )?;
                    // Inherited baselines take precedence, regardless of the delimiter used
                    // by the derived layer. Never revive a baseline for a folded-away edit.
                    for sub in overrides.keys().chain(keyed_list_patches.keys()) {
                        if !mount.overrides.contains_key(sub)
                            && !mount.keyed_list_patches.contains_key(sub)
                        {
                            continue;
                        }
                        let canonical = PrefabOverridePath::parse(sub, schemas)
                            .map_err(|e| PrefabVariantError::field(sub, e))?
                            .canonical_key(schemas);
                        if let Some(original) = originals.get(&(mount_id, canonical))
                            && let Some(baseline) = self.override_baselines.get(*original)
                        {
                            mount
                                .override_baselines
                                .entry(sub.clone())
                                .or_insert_with(|| baseline.clone());
                        }
                    }
                }
            } else {
                mount_layers
                    .entry(mount_id)
                    .or_default()
                    .push(VariantMountLayer {
                        asset: layer_asset,
                        assets: Arc::clone(
                            shared_assets.get_or_insert_with(|| Arc::new(doc.assets.clone())),
                        ),
                        overrides,
                        keyed_list_patches,
                    });
            }
        }
        Ok(())
    }
}

#[path = "materialize.rs"]
mod materialize;
use materialize::materialize_forwarded_edits;
