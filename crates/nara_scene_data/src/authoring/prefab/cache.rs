use super::*;
#[derive(Debug, Clone)]
struct CachedEntry {
    bytes: usize,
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
    raw_documents: RawDocuments,
    resolved_bytes: usize,
    resolved: BTreeMap<AssetId, CachedEntry>,
    hits: usize,
    misses: usize,
}

#[derive(Debug, Default)]
pub(super) struct RawDocuments {
    pub(super) budget: budget::Budget,
    live: Option<(AssetId, Rc<SceneDocument>)>,
    entries: BTreeMap<AssetId, (usize, Rc<SceneDocument>)>,
    bytes: usize,
}
impl RawDocuments {
    pub(super) fn with_live(asset: AssetId, source: &SceneDocument) -> Result<Self, PrefabError> {
        let mut raw = Self::default();
        raw.budget.charge(budget::document(source))?;
        let mut source = source.clone();
        source.entities.sort_unstable_by_key(|row| row.id);
        raw.live = Some((asset, Rc::new(source)));
        Ok(raw)
    }
    fn admit(&mut self, asset: AssetId, doc: Rc<SceneDocument>, bytes: usize) {
        if bytes > budget::CACHE_TIER_BYTES {
            return;
        }
        if let Some((old, _)) = self.entries.remove(&asset) {
            self.bytes -= old;
        }
        if self.bytes + bytes > budget::CACHE_TIER_BYTES {
            self.entries.clear();
            self.bytes = 0;
        }
        self.entries.insert(asset, (bytes, doc));
        self.bytes += bytes;
    }
}
impl PrefabResolverCache {
    pub(in super::super) fn begin_request(&mut self) {
        self.raw_documents.budget = budget::Budget::default();
    }
    pub(in super::super) fn budget(&self) -> budget::Budget {
        self.raw_documents.budget.clone()
    }
    /// Share immutable disk inputs, shadow the live asset, and discard the entire derived graph
    /// when the request returns (including errors). Never invalidate the caller's disk entries.
    pub(in super::super) fn overlay(
        &self,
        asset: AssetId,
        source: &SceneDocument,
        schemas: &ComponentSchemaCatalog,
    ) -> Result<Self, PrefabError> {
        let mut request = Self::new();
        request.scope_to_schemas(schemas);
        request.raw_documents = RawDocuments::with_live(asset, source)?;
        if self.schema_fingerprint == request.schema_fingerprint {
            for (&id, (bytes, doc)) in &self.raw_documents.entries {
                if id != asset {
                    request.raw_documents.admit(id, Rc::clone(doc), *bytes);
                }
            }
        }
        Ok(request)
    }
    /// Estimated retained logical content, counting shared documents conservatively in both tiers.
    #[must_use]
    pub fn retained_bytes(&self) -> usize {
        self.raw_documents.bytes + self.resolved_bytes
    }

    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Clears all cached documents and resolved variants.
    pub fn clear(&mut self) {
        self.raw_documents.live = None;
        self.raw_documents.entries.clear();
        self.raw_documents.bytes = 0;
        self.resolved_bytes = 0;
        self.resolved.clear();
    }

    /// Invalidates `asset` and every cached prefab that transitively depends on `asset`.
    pub fn invalidate(&mut self, asset: AssetId) {
        if let Some((bytes, _)) = self.raw_documents.entries.remove(&asset) {
            self.raw_documents.bytes -= bytes;
        }
        self.resolved
            .retain(|&key, entry| key != asset && !entry.transitive_dependencies.contains(&asset));
        self.resolved_bytes = self.resolved.values().map(|entry| entry.bytes).sum();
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

    pub(in super::super) fn record_transitive_dependencies(
        &mut self,
        asset: AssetId,
        dependencies: &BTreeSet<AssetId>,
    ) -> Result<(), PrefabError> {
        if let Some(entry) = self.resolved.get_mut(&asset) {
            let added = dependencies
                .difference(&entry.transitive_dependencies)
                .count()
                * 32;
            if self.resolved_bytes + added > budget::CACHE_TIER_BYTES {
                self.resolved.clear();
                self.resolved_bytes = 0;
                return Ok(());
            }
            self.raw_documents.budget.charge(added)?;
            entry
                .transitive_dependencies
                .extend(dependencies.iter().copied());
            entry.bytes += added;
            self.resolved_bytes += added;
        }
        Ok(())
    }

    pub(in super::super) fn resolve<E: Display>(
        &mut self,
        asset: AssetId,
        schemas: &ComponentSchemaCatalog,
        (mode, options): (Mode, ExpandOptions),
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
                self.raw_documents
                    .budget
                    .charge(entry.transitive_dependencies.len() * 64)?;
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
        self.raw_documents
            .budget
            .charge(32 * (resolved.variant_dependencies.len() + 1))?;
        let mut transitive_dependencies = resolved.variant_dependencies.clone();
        transitive_dependencies.insert(asset);
        let bytes = budget::resolved(&resolved) + transitive_dependencies.len() * 32;
        if let Some(previous) = self.resolved.remove(&asset) {
            self.resolved_bytes -= previous.bytes;
        }
        if bytes > budget::CACHE_TIER_BYTES {
            return Ok(resolved);
        }
        if self.resolved_bytes + bytes > budget::CACHE_TIER_BYTES {
            self.resolved.clear();
            self.resolved_bytes = 0;
        }
        self.resolved_bytes += bytes;
        self.resolved.insert(
            asset,
            CachedEntry {
                bytes,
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

pub(super) fn read_raw<E: Display>(
    asset: AssetId,
    raw_documents: &mut RawDocuments,
    load: &mut impl FnMut(AssetId) -> Result<SceneDocument, E>,
    on_dependency: &mut impl FnMut(AssetId),
) -> Result<Rc<SceneDocument>, PrefabError> {
    on_dependency(asset);
    if let Some((live, doc)) = &raw_documents.live
        && *live == asset
    {
        return Ok(Rc::clone(doc));
    }
    if let Some((_, doc)) = raw_documents.entries.get(&asset) {
        return Ok(Rc::clone(doc));
    }
    let mut doc = load(asset).map_err(|e| PrefabError::Load {
        asset,
        message: e.to_string(),
    })?;
    doc.entities.sort_unstable_by_key(|row| row.id);
    let bytes = budget::document(&doc);
    raw_documents.budget.charge(bytes)?;
    let doc = Rc::new(doc);
    raw_documents.admit(asset, Rc::clone(&doc), bytes);
    Ok(doc)
}

#[test]
fn raw_tier_evicts_before_admission_and_skips_oversized_documents() {
    let id = |n| AssetId::try_from_uuid(uuid::Uuid::from_u128(n)).unwrap();
    let doc = Rc::new(SceneDocument::new(
        DocumentId::try_from_uuid(uuid::Uuid::from_u128(1)).unwrap(),
    ));
    let mut raw = RawDocuments::default();
    raw.admit(id(1), doc.clone(), budget::CACHE_TIER_BYTES);
    raw.admit(id(2), doc.clone(), 128);
    raw.admit(id(3), doc, budget::CACHE_TIER_BYTES + 1);
    assert_eq!(raw.bytes, 128);
    assert_eq!(raw.entries.keys().copied().collect::<Vec<_>>(), [id(2)]);
}

#[test]
fn a_variant_layer_shares_its_declarations_across_forwarded_mounts() {
    use crate::authoring::PrefabInstance;
    let entity = |n| EntityUuid::try_from_uuid(uuid::Uuid::from_u128(n)).unwrap();
    let asset = |n| AssetId::try_from_uuid(uuid::Uuid::from_u128(n)).unwrap();
    let doc = |n| SceneDocument::new(DocumentId::try_from_uuid(uuid::Uuid::from_u128(n)).unwrap());
    let mut base = doc(1);
    base.entities.push(SceneEntity::new(entity(1), "root"));
    let mut live = doc(2);
    let mut layer = PrefabVariant::new(asset(1));
    live.assets.insert(
        "icon".into(),
        SceneAssetRecord {
            id: asset(7),
            hint: nara_core::vfs::VfsPath::new("icon.png").unwrap(),
        },
    );
    for n in 2..=10 {
        let mut row = SceneEntity::new(entity(n), "");
        row.parent = Some(entity(1));
        row.prefab = Some(PrefabInstance::new(asset(3)));
        layer.overrides.insert(
            format!("child:{}/game.Icon.id", row.id),
            RawRon::from_ron("1").unwrap(),
        );
        base.entities.push(row);
    }
    live.variant = Some(layer);
    let schemas = ComponentSchemaCatalog::default();
    let mut cache = PrefabResolverCache::new()
        .overlay(asset(2), &live, &schemas)
        .unwrap();
    let resolved = cache
        .resolve(
            asset(2),
            &schemas,
            (Mode::Strict, ExpandOptions::default()),
            &PrefabGraphStack::default(),
            &mut |_| Ok::<_, &str>(base.clone()),
            &mut |_| {},
        )
        .unwrap();
    assert_eq!(resolved.mount_layers.len(), 9);
    let first = &resolved.mount_layers[&entity(2)][0].assets;
    assert_eq!(first["icon"].id, asset(7));
    assert!(
        resolved
            .mount_layers
            .values()
            .flatten()
            .all(|layer| Arc::ptr_eq(first, &layer.assets))
    );
}
