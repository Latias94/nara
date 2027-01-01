use crate::delivery::product_validation::{Inspection, spec};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{Seek, Write},
};

use nara_asset::{
    AssetProductRef, AssetSourcePath, BAKED_SCENE_IMPORTER, ImportedProduct,
    cook::ImportCacheOptions,
    cooked::{
        MAX_NPAK_ENTRIES, NpakCompression, NpakEntryKind, NpakError, NpakInput,
        write_npak_with_paths,
    },
};
use nara_core::AssetId;

use super::{
    Cooker, DeliveryError, PSO_MANIFEST, PSO_MANIFEST_COOKED, links::ProductLinks, source::Source,
};
use crate::delivery::{check_stop, freshness::CookInputs, product_graph::find_product_cycle};
use crate::{diagnostics::Diagnostic, source::InspectionMode};

pub const DEFAULT_COOK_TOTAL_BYTES: usize = 4usize.saturating_mul(1024 * 1024 * 1024);
pub const DEFAULT_MAX_PACK_BYTES: usize = (nara_manifest::DEFAULT_SEGMENT_MIB as usize) << 20;
pub const MAX_PRODUCT_DEPENDENCIES: usize = 16_384;
pub const MAX_PACK_DEPENDENCY_EDGES: usize = 524_288;

/// Uncompressed product budgets. Each delivery segment (or standalone export)
/// includes its generated boot index. The local aggregate archive used by Cook
/// and the editor follows the project budget and the NPAK format's entry limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CookPackLimits {
    pub max_total_bytes: usize,
    pub max_pack_bytes: usize,
    pub max_entries: usize,
}

impl Default for CookPackLimits {
    fn default() -> Self {
        Self {
            max_total_bytes: DEFAULT_COOK_TOTAL_BYTES,
            max_pack_bytes: DEFAULT_MAX_PACK_BYTES,
            max_entries: MAX_NPAK_ENTRIES,
        }
    }
}

pub(super) struct PackBudget {
    bytes: usize,
    entries: usize,
    max_product_dependencies: usize,
    dependency_edges: usize,
}

impl PackBudget {
    fn project(limits: CookPackLimits) -> Self {
        // The manifest itself bounds the total number of products.
        Self {
            bytes: limits.max_total_bytes,
            entries: MAX_NPAK_ENTRIES,
            max_product_dependencies: MAX_PRODUCT_DEPENDENCIES,
            dependency_edges: MAX_PACK_DEPENDENCY_EDGES,
        }
    }

    fn reserve_dependencies(
        &mut self,
        source: Source<'_>,
        reference: AssetProductRef,
        count: usize,
    ) -> Result<(), DeliveryError> {
        if count > self.max_product_dependencies {
            return Err(source.error(format!(
                "product {reference} declares {count} dependencies, exceeding the per-product limit of {}",
                self.max_product_dependencies
            )));
        }
        self.dependency_edges = self.dependency_edges.checked_sub(count).ok_or_else(|| {
            source.error(format!(
                "cooked pack dependency edge budget exceeded at product {reference}"
            ))
        })?;
        Ok(())
    }
}

/// New edges always re-enter this ordering, including deferred scenes. Drain
/// document links before embedded textures, and resolved mask bindings before PNGs.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ImportPhase {
    Dependencies,
    Model,
    Raster,
}

/// Each product gets one predecessor on first discovery. This gives deterministic root paths
/// without keeping a copy of every prefix or looping over cycles.
#[derive(Default)]
struct DependencyWalk {
    pending: BTreeSet<(ImportPhase, AssetProductRef)>,
    parents: BTreeMap<AssetProductRef, Option<AssetProductRef>>,
}

impl DependencyWalk {
    fn schedule(
        &mut self,
        cooker: &Cooker,
        reference: AssetProductRef,
        parent: Option<AssetProductRef>,
    ) {
        if let std::collections::btree_map::Entry::Vacant(entry) = self.parents.entry(reference) {
            entry.insert(parent);
            let phase = match cooker
                .asset(reference.source_id())
                .ok()
                .map(|source| source.meta.importer())
            {
                Some(nara_asset::IMAGE_IMPORTER) => ImportPhase::Raster,
                Some(nara_asset::MODEL_IMPORTER) => ImportPhase::Model,
                _ => ImportPhase::Dependencies,
            };
            self.pending.insert((phase, reference));
        }
    }

    fn chain(&self, reference: AssetProductRef) -> Vec<AssetProductRef> {
        let mut chain = vec![reference];
        let mut current = reference;
        while let Some(&Some(parent)) = self.parents.get(&current) {
            chain.push(parent);
            current = parent;
        }
        chain.reverse();
        chain
    }

    fn locate(&self, error: DeliveryError, reference: AssetProductRef) -> DeliveryError {
        if matches!(
            error,
            DeliveryError::Dependency { .. }
                | DeliveryError::StaleBakedScene { .. }
                | DeliveryError::Interrupted
        ) {
            return error;
        }
        // These errors already describe the failing link. Add its path only when the owner
        // was reached transitively, even if the target was also selected as a delivery root.
        let link_owner = match &error {
            DeliveryError::MissingProduct { owner, .. } => *owner,
            DeliveryError::WrongProductKind { owner, .. } => Some(*owner),
            _ => None,
        };
        let chain = if let Some(owner) = link_owner.filter(|&owner| owner != reference) {
            let mut chain = self.chain(owner);
            if chain.len() == 1 {
                return error;
            }
            chain.push(reference);
            chain
        } else {
            self.chain(reference)
        };
        if chain.len() > 1 {
            DeliveryError::Dependency {
                chain,
                source: Box::new(error),
            }
        } else {
            error
        }
    }
}

impl PackBudget {
    fn reserve_entry(
        &mut self,
        source: Source<'_>,
        reference: AssetProductRef,
    ) -> Result<(), DeliveryError> {
        self.entries = self.entries.checked_sub(1).ok_or_else(|| {
            source.error(format!(
                "cooked pack entry budget exceeded at product {reference}"
            ))
        })?;
        Ok(())
    }

    fn reserve(
        &mut self,
        source: Source<'_>,
        product: &ImportedProduct,
    ) -> Result<(), DeliveryError> {
        self.reserve_bytes(source, product.reference, product.bytes.len())
    }

    fn reserve_bytes(
        &mut self,
        source: Source<'_>,
        reference: AssetProductRef,
        bytes: usize,
    ) -> Result<(), DeliveryError> {
        self.reserve_entry(source, reference)?;
        self.bytes = self.bytes.checked_sub(bytes).ok_or_else(|| {
            source.error(format!(
                "cooked pack payload byte budget exceeded at product {reference}"
            ))
        })?;
        Ok(())
    }
}

/// Resolve chunk ownership before consuming the bundle. A chunk can precede
/// its video in product order, and must remain range-readable in the archive.
fn video_chunks(
    source: Source<'_>,
    bundle: &nara_asset::ImportedBundle,
    stop: &mut dyn FnMut() -> bool,
) -> Result<BTreeSet<AssetProductRef>, DeliveryError> {
    let mut chunks = BTreeSet::new();
    for video in bundle.products().filter(|p| p.kind == NpakEntryKind::Video) {
        let layout = nara_asset::video::CookedVideoLayout::inspect_prefix(
            &video.bytes,
            video.bytes.len() as u64,
        )
        .map_err(|e| source.error(e))?;
        for segment in layout.segments {
            check_stop(stop)?;
            let chunk = bundle
                .get(segment.reference)
                .ok_or_else(|| source.error("missing video chunk"))?;
            if chunk.kind != NpakEntryKind::Raw
                || !chunk.dependencies.is_empty()
                || chunk.bytes.len() as u64 != segment.length
            {
                return Err(source.error("invalid video chunk"));
            }
            chunks.insert(segment.reference);
        }
        if let Some(audio) = layout.audio.and_then(|a| bundle.get(a))
            && !matches!(
                nara_audio::cooked_audio_codec(&audio.bytes),
                Ok(nara_audio::AudioCodec::Opus)
            )
        {
            return Err(source.error("video companion must be Ogg Opus"));
        }
    }
    Ok(chunks)
}

impl Cooker {
    pub(in crate::delivery) fn build_pack(
        &mut self,
        scenes: &[AssetId],
        assets: &[AssetId],
        stop: &mut dyn FnMut() -> bool,
    ) -> Result<Pack, DeliveryError> {
        self.build_pack_with_inputs(scenes, assets, None, stop)
    }

    pub(in crate::delivery) fn build_pack_with_inputs(
        &mut self,
        scenes: &[AssetId],
        assets: &[AssetId],
        inputs: Option<&mut CookInputs>,
        stop: &mut dyn FnMut() -> bool,
    ) -> Result<Pack, DeliveryError> {
        self.build_pack_with_budget(
            scenes,
            assets,
            inputs,
            stop,
            PackBudget::project(self.limits),
        )
    }

    fn build_pack_with_budget(
        &mut self,
        scenes: &[AssetId],
        assets: &[AssetId],
        inputs: Option<&mut CookInputs>,
        stop: &mut dyn FnMut() -> bool,
        budget: PackBudget,
    ) -> Result<Pack, DeliveryError> {
        let (pack, links, walk) = self.walk_products(scenes, assets, inputs, stop, budget, None)?;
        self.check_orphan_sidecars()?;
        self.required_textures = crate::delivery::texture_package::requirements(
            pack.keys()
                .filter_map(|id| links.image_meta.get(id).map(|&(format, _)| format)),
        );
        let mut pack = links.finish(self, pack, stop).map_err(|error| {
            let diagnostic = Diagnostic::from(&error);
            let reference = diagnostic
                .product_ref
                .or_else(|| diagnostic.asset_id.map(AssetProductRef::primary));
            if let Some(reference) = reference {
                walk.locate(error, reference)
            } else {
                error
            }
        })?;
        self.validate_final_pack_graph(&mut pack, &walk, stop)?;
        self.prune_caches();
        Ok(pack)
    }

    pub(super) fn inspect_products(
        &mut self,
        scenes: &[AssetId],
        assets: &[AssetId],
        diagnostics: &mut Vec<Diagnostic>,
        mode: InspectionMode,
        stop: &mut dyn FnMut() -> bool,
    ) -> Result<(), DeliveryError> {
        if let Err(error) = self.walk_products(
            scenes,
            assets,
            None,
            stop,
            PackBudget::project(self.limits),
            Some((mode, diagnostics)),
        ) {
            if matches!(error, DeliveryError::Interrupted) {
                return Err(error);
            }
            diagnostics.push(Diagnostic::from(&error));
        }
        Ok(())
    }

    /// Resolves the same immediate and deferred product closure for read-only inspection and Cook.
    /// Inspection has no import cache and keeps walking independent branches after a failure.
    fn walk_products(
        &mut self,
        scenes: &[AssetId],
        assets: &[AssetId],
        mut inputs: Option<&mut CookInputs>,
        stop: &mut dyn FnMut() -> bool,
        mut budget: PackBudget,
        inspection: Option<(InspectionMode, &mut Vec<Diagnostic>)>,
    ) -> Result<
        (
            BTreeMap<AssetProductRef, Payload>,
            ProductLinks,
            DependencyWalk,
        ),
        DeliveryError,
    > {
        let metadata_only = matches!(inspection, Some((InspectionMode::MetadataOnly, _)));
        let mut diagnostics = inspection.map(|(_, diagnostics)| diagnostics);
        let mut walk = DependencyWalk::default();
        for &id in scenes.iter().chain(assets) {
            check_stop(stop)?;
            walk.schedule(self, AssetProductRef::primary(id), None);
        }
        let mut imported = BTreeSet::new();
        let mut pack = BTreeMap::new();
        #[cfg(feature = "2d")]
        let mut materials = Vec::new();
        // Keep only the kind for cross-product checks after scheduling dependency edges.
        let mut inspected = BTreeMap::new();
        let mut skipped_external_sources = BTreeSet::new();
        let mut product_graph: BTreeMap<AssetProductRef, Vec<AssetProductRef>> = BTreeMap::new();
        let mut links = ProductLinks::default();
        links
            .policy
            .co_resident
            .clone_from(&self.font_delivery.co_resident);
        for &id in self.font_delivery.fonts.keys() {
            walk.schedule(self, AssetProductRef::primary(id), None);
        }
        for &id in scenes {
            check_stop(stop)?;
            links.require_primary(AssetProductRef::primary(id), id, NpakEntryKind::Scene);
        }
        let mut image_products = BTreeMap::new();
        while let Some((_, reference)) = walk.pending.pop_first() {
            check_stop(stop)?;
            let id = reference.source_id();
            let result = (|| {
                if nara_scene::cooked::boot::uses_boot_index_id(reference) {
                    return Err(NpakError::InvalidHeader(
                        "ordinary assets may not use the reserved scene boot index UUID",
                    )
                    .into());
                }
                let owner = walk.parents[&reference];
                if imported.insert(id) {
                    let source = self.asset(id).map_err(|error| match error {
                        DeliveryError::MissingAsset(_) if owner.is_some() => {
                            self.missing_product(reference, owner)
                        }
                        error => error,
                    })?;
                    if metadata_only && let Some((kind, bytes)) = self.inspect_leaf(source)? {
                        budget.reserve_bytes(source, AssetProductRef::primary(id), bytes)?;
                        inspected.insert(AssetProductRef::primary(id), kind);
                        if !reference.is_primary() {
                            return Err(self.missing_product(reference, owner));
                        }
                        return Ok(());
                    }
                    if metadata_only && self.inspect_external_tool(source)? {
                        budget.reserve_bytes(source, AssetProductRef::primary(id), 0)?;
                        skipped_external_sources.insert(id);
                        return Ok(());
                    }
                    if source.meta.importer() == BAKED_SCENE_IMPORTER {
                        let chain = walk.chain(reference);
                        self.record_delivery_scene(id, chain, stop)?;
                        self.check_baked_scene(id)?;
                    }
                    let source = self.asset(id)?;
                    let mut options =
                        ImportCacheOptions::bounded(budget.bytes, budget.entries, stop);
                    options.product_byte_limit = crate::delivery::product_byte_limit;
                    let (bundle, hit) = self.cook_asset(
                        source,
                        links.textures.get(&id),
                        inputs.as_deref_mut(),
                        &mut options,
                    )?;
                    check_stop(stop)?;
                    // Cache hits and fresh imports share the same mandatory G3 gate.
                    let bundle = if let Some(plan) = self.font_delivery.fonts.get(&id) {
                        plan.cook(
                            bundle,
                            &mut links.policy,
                            |fallback| {
                                let asset = self.asset(fallback)?;
                                if asset.meta.importer() != nara_asset::FONT_IMPORTER {
                                    return Err(crate::delivery::FontDeliveryError::Source(
                                        fallback,
                                    )
                                    .into());
                                }
                                self.read(
                                    asset,
                                    nara_asset_formats::font::MAX_FONT_CONTAINER_BYTES,
                                    inputs.as_deref_mut(),
                                )
                            },
                            stop,
                        )?
                    } else {
                        bundle
                    };
                    for product in bundle.products() {
                        check_stop(stop)?;
                        budget.reserve(source, product)?;
                    }
                    let chunks = video_chunks(source, &bundle, stop)?;
                    for mut product in bundle.into_products() {
                        if chunks.contains(&product.reference) {
                            product.compression = nara_asset::ProductCompression::None;
                        }
                        check_stop(stop)?;
                        let product_ref = product.reference;
                        if product_ref != reference {
                            walk.schedule(self, product_ref, Some(reference));
                        }
                        // Both cache hits and fresh imports pass here before metadata shortcuts.
                        if let Some(contracts) = &self.contracts
                            && matches!(product.kind, NpakEntryKind::Custom(_))
                        {
                            contracts
                                .validate_product(
                                    source.record.path().as_str(),
                                    product_ref,
                                    product.kind,
                                    (!metadata_only).then_some(product.bytes.as_slice()),
                                    self.target,
                                )
                                .map_err(|error| walk.locate(source.error(error), product_ref))?;
                        }
                        if product.dependencies.contains(&product_ref) {
                            return Err(walk.locate(
                                source.error(format!("product {product_ref} depends on itself")),
                                product_ref,
                            ));
                        }
                        let kind = product.kind;
                        let inspection = spec(kind).inspection;
                        // NIMG has no embedded edges. Defer validation and any delivery
                        // encoding of custom bundle images until all usages are known.
                        let (payload, edges) = if kind == NpakEntryKind::Image && !metadata_only {
                            normalize_product_dependencies(
                                source,
                                product_ref,
                                &mut product.dependencies,
                                &mut Vec::new(),
                                &mut budget,
                            )
                            .map_err(|error| walk.locate(error, product_ref))?;
                            let edges = product.dependencies.clone();
                            image_products.insert(product_ref, product);
                            (None, edges)
                        } else if metadata_only && inspection.can_skip_decode() {
                            let mut hard = product.dependencies;
                            #[cfg(feature = "3d")]
                            if inspection == Inspection::PoseClips
                                && let Ok(parsed) =
                                    nara_animation::PoseDatabaseAsset::from_cooked(&product.bytes)
                            {
                                hard.extend_from_slice(parsed.hot_clips());
                            }
                            normalize_product_dependencies(
                                source,
                                product_ref,
                                &mut hard,
                                &mut Vec::new(),
                                &mut budget,
                            )
                            .map_err(|error| walk.locate(error, product_ref))?;
                            (None, hard)
                        } else {
                            let mut payload = self
                                .pack_product(source, product, &mut links, stop)
                                .map_err(|error| walk.locate(error, product_ref))?;
                            if product_ref.is_primary() && kind == NpakEntryKind::Font {
                                payload.deferred_dependencies.extend(
                                    links
                                        .policy
                                        .isolated_fonts
                                        .keys()
                                        .filter(|key| key.source_id() == id)
                                        .copied(),
                                );
                            }
                            normalize_product_dependencies(
                                source,
                                product_ref,
                                &mut payload.dependencies,
                                &mut payload.deferred_dependencies,
                                &mut budget,
                            )
                            .map_err(|error| walk.locate(error, product_ref))?;
                            let edges = payload.all_dependencies().collect();
                            (Some(payload), edges)
                        };
                        for &dependency in &edges {
                            check_stop(stop)?;
                            walk.schedule(self, dependency, Some(product_ref));
                        }
                        product_graph.insert(product_ref, edges);
                        if diagnostics.is_some() {
                            inspected.insert(product_ref, kind);
                        }
                        let Some(payload) = payload else { continue };
                        if diagnostics.is_some() && inspection != Inspection::MaterialProof {
                            continue;
                        }
                        #[cfg(feature = "2d")]
                        if payload.kind == NpakEntryKind::Material2d {
                            budget.bytes = budget
                                .bytes
                                .checked_sub(nara_render_data::Material2dProof::ENCODED_LEN)
                                .ok_or_else(|| {
                                    source.error("material proof exceeds payload byte budget")
                                })?;
                            materials.push(product_ref);
                        }
                        pack.insert(product_ref, payload);
                    }
                    self.cache_hits += usize::from(hit);
                    self.cache_misses += usize::from(!hit);
                }
                if !pack.contains_key(&reference)
                    && !image_products.contains_key(&reference)
                    && !inspected.contains_key(&reference)
                    && !skipped_external_sources.contains(&id)
                {
                    return Err(self.missing_product(reference, owner));
                }
                Ok(())
            })();
            if let Err(error) = result {
                if matches!(error, DeliveryError::Interrupted) {
                    return Err(error);
                }
                let error = walk.locate(error, reference);
                if let Some(diagnostics) = diagnostics.as_deref_mut() {
                    if !matches!(error, DeliveryError::StaleBakedScene { .. }) {
                        diagnostics
                            .extend(crate::diagnostics::extract_delivery_diagnostics(&error));
                    }
                } else {
                    return Err(error);
                }
            }
        }
        for (reference, product) in image_products {
            check_stop(stop)?;
            let source = self.asset(reference.source_id())?;
            match self.pack_product(source, product, &mut links, stop) {
                Ok(payload) => {
                    if diagnostics.is_none() {
                        pack.insert(reference, payload);
                    }
                }
                Err(DeliveryError::Interrupted) => return Err(DeliveryError::Interrupted),
                Err(error) => {
                    let error = walk.locate(error, reference);
                    if let Some(diagnostics) = diagnostics.as_deref_mut() {
                        diagnostics.push(Diagnostic::from(&error));
                    } else {
                        return Err(error);
                    }
                }
            }
        }
        #[cfg(feature = "3d")]
        for (&reference, product) in &pack {
            if product.kind != NpakEntryKind::Material3d {
                continue;
            }
            check_stop(stop)?;
            if let Err(error) = self.prove_material_3d(reference, &pack, &mut links) {
                let error = walk.locate(error, reference);
                if let Some(diagnostics) = diagnostics.as_deref_mut() {
                    diagnostics.push(Diagnostic::from(&error));
                } else {
                    return Err(error);
                }
            }
        }
        #[cfg(feature = "2d")]
        for reference in materials {
            check_stop(stop)?;
            if let Err(error) = self.prove_material(reference, &mut pack) {
                let error = walk.locate(error, reference);
                if let Some(diagnostics) = diagnostics.as_deref_mut() {
                    diagnostics.push(Diagnostic::from(&error));
                } else {
                    return Err(error);
                }
            }
        }
        if let Some(cycle) = find_product_cycle(&product_graph, || check_stop(stop))? {
            let error = self.cycle_error(&cycle, &walk);
            if let Some(diagnostics) = diagnostics.as_deref_mut() {
                diagnostics.push(Diagnostic::from(&error));
            } else {
                return Err(error);
            }
        }
        if let Some(diagnostics) = diagnostics {
            diagnostics.extend(std::mem::take(&mut links.texture_warnings));
            links.check_mix_audio(self, stop, |error, reference| {
                diagnostics.push(Diagnostic::from(&walk.locate(error, reference)));
            })?;
            links.check_inspected_kinds(&inspected, stop, |error, reference| {
                diagnostics.push(Diagnostic::from(&walk.locate(error, reference)));
            })?;
        }
        check_stop(stop)?;
        Ok((pack, links, walk))
    }

    fn cycle_error(&self, cycle: &[AssetProductRef], walk: &DependencyWalk) -> DeliveryError {
        let owner = cycle[0];
        let chain = crate::delivery::dependency_chain(cycle);
        let error = match self.asset(owner.source_id()) {
            Ok(source) => source.error(format!("product dependency cycle: {chain}")),
            Err(_) => DeliveryError::Asset {
                id: owner.source_id(),
                path: owner.to_string(),
                message: format!("product dependency cycle: {chain}"),
            },
        };
        walk.locate(error, owner)
    }

    /// Re-validates final dependency edges after `ProductLinks::finish` attaches derived links
    /// (such as convex hull links) so hard-over-deferred precedence and acyclicity always hold.
    fn validate_final_pack_graph(
        &self,
        pack: &mut Pack,
        walk: &DependencyWalk,
        stop: &mut dyn FnMut() -> bool,
    ) -> Result<(), DeliveryError> {
        let mut graph = BTreeMap::new();
        let mut budget = PackBudget::project(pack.limits);
        for (&reference, payload) in &mut pack.products {
            check_stop(stop)?;
            let source = self.asset(reference.source_id())?;
            normalize_product_dependencies(
                source,
                reference,
                &mut payload.dependencies,
                &mut payload.deferred_dependencies,
                &mut budget,
            )
            .map_err(|error| walk.locate(error, reference))?;
            graph.insert(reference, payload.all_dependencies().collect());
        }
        if let Some(cycle) = find_product_cycle(&graph, || check_stop(stop))? {
            return Err(self.cycle_error(&cycle, walk));
        }
        Ok(())
    }
}

/// Validates and deduplicates one product's hard and deferred dependencies without sorting,
/// preserving positional order (for example, `PoseDatabase` hot clips). Hard dependencies
/// take deterministic precedence over deferred references to the same target.
fn dedup_preserve_order(
    source: Source<'_>,
    reference: AssetProductRef,
    dependencies: &mut Vec<AssetProductRef>,
    deferred_dependencies: &mut Vec<AssetProductRef>,
) -> Result<(), DeliveryError> {
    if dependencies.contains(&reference) || deferred_dependencies.contains(&reference) {
        return Err(source.error(format!("product {reference} depends on itself")));
    }
    let mut seen = BTreeSet::new();
    dependencies.retain(|&target| seen.insert(target));
    deferred_dependencies.retain(|&target| seen.insert(target));
    Ok(())
}

fn normalize_product_dependencies(
    source: Source<'_>,
    reference: AssetProductRef,
    dependencies: &mut Vec<AssetProductRef>,
    deferred_dependencies: &mut Vec<AssetProductRef>,
    budget: &mut PackBudget,
) -> Result<(), DeliveryError> {
    dedup_preserve_order(source, reference, dependencies, deferred_dependencies)?;
    budget.reserve_dependencies(
        source,
        reference,
        dependencies.len() + deferred_dependencies.len(),
    )
}

pub(in crate::delivery) struct Payload {
    pub(in crate::delivery) kind: NpakEntryKind,
    pub(in crate::delivery) bytes: Vec<u8>,
    pub(in crate::delivery) compression: NpakCompression,
    /// Immediate activation dependencies (used for segment grouping and manifest prefetch edges).
    pub(in crate::delivery) dependencies: Vec<AssetProductRef>,
    /// Deferred on-demand dependencies (packaged into archives without forcing boot residency).
    pub(in crate::delivery) deferred_dependencies: Vec<AssetProductRef>,
}

impl Payload {
    pub(in crate::delivery) fn all_dependencies(
        &self,
    ) -> impl Iterator<Item = AssetProductRef> + '_ {
        self.dependencies
            .iter()
            .chain(&self.deferred_dependencies)
            .copied()
    }
}

pub(in crate::delivery) struct Pack {
    pub(in crate::delivery) policy: crate::delivery::DeliveryPolicy,
    pub(in crate::delivery) limits: CookPackLimits,
    pub(in crate::delivery) products: BTreeMap<AssetProductRef, Payload>,
    pub(in crate::delivery) paths: BTreeMap<AssetId, AssetSourcePath>,
    pub(in crate::delivery) pso_manifest: Option<Vec<u8>>,
    pub(in crate::delivery) pso_manifest_cooked: Option<Vec<u8>>,
}

pub(in crate::delivery) enum ArchiveKind {
    Standalone,
    Project,
}

impl Pack {
    // NPAK falls back to raw bytes when compression expands. Round up the header,
    // TOC and path rows so the estimate never relies on a compression ratio.
    pub(in crate::delivery) fn archive_bound<'a>(
        &self,
        keys: impl Iterator<Item = &'a AssetProductRef>,
        boot: Option<&[u8]>,
    ) -> u64 {
        let header = 128u64.saturating_add(boot.map_or(0, |b| b.len() as u64));
        keys.fold(header, |total, key| {
            let path = self
                .paths
                .get(&key.source_id())
                .filter(|_| key.is_primary());
            total
                .saturating_add(self.products[key].bytes.len() as u64)
                .saturating_add(128)
                .saturating_add(path.map_or(0, |p| p.as_str().len() as u64))
        })
    }

    pub(in crate::delivery) fn pso_bytes(&self) -> u64 {
        self.pso_files().fold(0, |sum, (_, bytes)| {
            sum.saturating_add(crate::delivery::archive_io::allocation(bytes.len() as u64))
        })
    }

    pub(in crate::delivery) fn standalone_bytes(
        &self,
        scene: Option<AssetProductRef>,
        boot: &[AssetProductRef],
    ) -> Result<u64, NpakError> {
        Ok(self
            .archive_bytes(scene, boot)?
            .saturating_add(self.pso_bytes()))
    }

    pub(in crate::delivery) fn archive_bytes(
        &self,
        scene: Option<AssetProductRef>,
        boot: &[AssetProductRef],
    ) -> Result<u64, NpakError> {
        let index = (scene.is_some() || !boot.is_empty())
            .then(|| nara_scene::cooked::boot::encode_boot_index(scene, boot))
            .transpose()?;
        Ok(crate::delivery::archive_io::allocation(
            self.archive_bound(self.products.keys(), index.as_deref()),
        )
        .saturating_add(65536))
    }

    pub(in crate::delivery) fn len(&self) -> usize {
        self.products.len()
    }

    pub(in crate::delivery) fn pso_files(&self) -> impl Iterator<Item = (&'static str, &[u8])> {
        [
            (PSO_MANIFEST, self.pso_manifest.as_deref()),
            (PSO_MANIFEST_COOKED, self.pso_manifest_cooked.as_deref()),
        ]
        .into_iter()
        .filter_map(|(name, bytes)| Some((name, bytes?)))
    }

    // Imports reserve product bytes before the boot closure is known. Charge the
    // generated index once, using the actual contents of this delivery.
    pub(in crate::delivery) fn check_total(&self, index: Option<&[u8]>) -> Result<(), NpakError> {
        self.products
            .values()
            .map(|product| product.bytes.len())
            .chain(index.map(<[u8]>::len))
            .try_fold(self.limits.max_total_bytes, usize::checked_sub)
            .ok_or(NpakError::InvalidHeader(
                "cooked project payload byte budget exceeded",
            ))?;
        Ok(())
    }

    fn product_bytes(&self, key: AssetProductRef) -> Result<usize, NpakError> {
        self.products
            .get(&key)
            .map(|product| product.bytes.len())
            .ok_or(NpakError::NotFound(key))
    }

    pub(in crate::delivery) fn check_segment<'a>(
        &self,
        products: impl ExactSizeIterator<Item = &'a AssetProductRef>,
        index: Option<&[u8]>,
    ) -> Result<(), NpakError> {
        if products.len().saturating_add(usize::from(index.is_some()))
            > self.limits.max_entries.min(MAX_NPAK_ENTRIES)
        {
            return Err(NpakError::InvalidHeader(
                "cooked pack entry budget exceeded",
            ));
        }
        let over_budget = NpakError::InvalidHeader("cooked pack payload byte budget exceeded");
        let mut remaining = self.limits.max_pack_bytes;
        for &key in products {
            let bytes = self.product_bytes(key)?;
            if bytes > remaining {
                return Err(over_budget);
            }
            remaining -= bytes;
        }
        if index.is_some_and(|bytes| bytes.len() > remaining) {
            return Err(over_budget);
        }
        Ok(())
    }

    pub(in crate::delivery) fn write(
        &self,
        output: &mut (impl Seek + Write),
        entry_scene: Option<AssetProductRef>,
        boot: &[AssetProductRef],
        kind: ArchiveKind,
    ) -> Result<(), NpakError> {
        use nara_scene::cooked::boot::{
            MAX_BOOT_PRODUCT_BYTES, boot_index_entry, encode_boot_index, uses_boot_index_id,
        };

        if self.products.keys().copied().any(uses_boot_index_id) {
            return Err(NpakError::InvalidHeader(
                "ordinary assets may not use the reserved scene boot index UUID",
            ));
        }
        let mut remaining = MAX_BOOT_PRODUCT_BYTES;
        for &key in boot {
            remaining = remaining
                .checked_sub(self.product_bytes(key)? as u64)
                .ok_or(NpakError::InvalidHeader(
                    "scene boot products exceed the residency budget",
                ))?;
        }
        let index = (entry_scene.is_some() || !boot.is_empty())
            .then(|| encode_boot_index(entry_scene, boot))
            .transpose()?;
        self.check_total(index.as_deref())?;
        if matches!(kind, ArchiveKind::Standalone) {
            self.check_segment(self.products.keys(), index.as_deref())?;
        }
        let mut entries = self
            .products
            .iter()
            .map(|(&reference, payload)| {
                NpakInput::for_product(reference, payload.kind, &payload.bytes, payload.compression)
            })
            .collect::<Vec<_>>();
        if let Some(index) = &index {
            entries.push(boot_index_entry(index));
        }
        let paths = self
            .paths
            .iter()
            .map(|(&id, path)| (path, id))
            .collect::<Vec<_>>();
        write_npak_with_paths(output, &entries, &paths)
    }
}

#[cfg(test)]
mod tests;

#[cfg(all(test, feature = "3d"))]
#[path = "../../../tests/unit/delivery/graphs.rs"]
mod graph_tests;
