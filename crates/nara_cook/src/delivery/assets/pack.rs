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

/// Each product gets one predecessor on first discovery. This gives deterministic root paths
/// without keeping a copy of every prefix or looping over cycles.
#[derive(Default)]
struct DependencyWalk {
    pending: BTreeSet<AssetProductRef>,
    parents: BTreeMap<AssetProductRef, Option<AssetProductRef>>,
}

impl DependencyWalk {
    fn schedule(&mut self, reference: AssetProductRef, parent: Option<AssetProductRef>) {
        if let std::collections::btree_map::Entry::Vacant(entry) = self.parents.entry(reference) {
            entry.insert(parent);
            self.pending.insert(reference);
        }
    }

    fn chain(&self, reference: AssetProductRef) -> Vec<AssetProductRef> {
        let mut chain = vec![reference];
        while let Some(Some(parent)) = self.parents.get(chain.last().unwrap()) {
            chain.push(*parent);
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

impl Cooker {
    pub(in crate::delivery) fn build_pack(
        &mut self,
        scenes: &[AssetId],
        assets: &[AssetId],
        stop: &mut impl FnMut() -> bool,
    ) -> Result<Pack, DeliveryError> {
        self.build_pack_with_inputs(scenes, assets, None, stop)
    }

    pub(in crate::delivery) fn build_pack_with_inputs(
        &mut self,
        scenes: &[AssetId],
        assets: &[AssetId],
        inputs: Option<&mut CookInputs>,
        stop: &mut impl FnMut() -> bool,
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
        stop: &mut impl FnMut() -> bool,
        budget: PackBudget,
    ) -> Result<Pack, DeliveryError> {
        let (pack, links, walk) = self.walk_products(scenes, assets, inputs, stop, budget, None)?;
        self.check_orphan_sidecars()?;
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
        Ok(pack)
    }

    pub(super) fn inspect_products(
        &mut self,
        scenes: &[AssetId],
        assets: &[AssetId],
        diagnostics: &mut Vec<Diagnostic>,
        mode: InspectionMode,
        stop: &mut impl FnMut() -> bool,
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
        stop: &mut impl FnMut() -> bool,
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
            walk.schedule(AssetProductRef::primary(id), None);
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
        for &id in scenes {
            check_stop(stop)?;
            links.require_primary(AssetProductRef::primary(id), id, NpakEntryKind::Scene);
        }
        while let Some(reference) = walk.pending.pop_first() {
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
                    let (bundle, hit) =
                        self.cook_asset(source, inputs.as_deref_mut(), &mut options)?;
                    check_stop(stop)?;
                    for product in bundle.products() {
                        check_stop(stop)?;
                        budget.reserve(source, product)?;
                    }
                    let mut chunks = BTreeSet::new();
                    for video in bundle.products().filter(|p| p.kind == NpakEntryKind::Video) {
                        let layout = nara_asset::video::CookedVideoLayout::inspect_prefix(
                            &video.bytes,
                            video.bytes.len() as u64,
                        )
                        .map_err(|e| source.error(e))?;
                        for segment in layout.segments {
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
                    for mut product in bundle.into_products() {
                        if chunks.contains(&product.reference) {
                            product.compression = nara_asset::ProductCompression::None;
                        }
                        check_stop(stop)?;
                        let product_ref = product.reference;
                        if product_ref != reference {
                            walk.schedule(product_ref, Some(reference));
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
                        // Gameplay must reach pack_product even in MetadataOnly. A warm
                        // bundle still needs both NGLY and dependency validation.
                        if metadata_only
                            && matches!(
                                product.kind,
                                NpakEntryKind::Image
                                    | NpakEntryKind::Audio
                                    | NpakEntryKind::Font
                                    | NpakEntryKind::Mesh
                                    | NpakEntryKind::Skeleton
                                    | NpakEntryKind::SkeletalClip
                                    | NpakEntryKind::PoseDatabase
                                    | NpakEntryKind::CharacterRig
                                    | NpakEntryKind::Raw
                                    | NpakEntryKind::Custom(_)
                            )
                        {
                            let mut hard = product.dependencies;
                            #[cfg(feature = "3d")]
                            if product.kind == NpakEntryKind::PoseDatabase
                                && let Ok(parsed) =
                                    nara_animation::PoseDatabaseAsset::from_cooked(&product.bytes)
                            {
                                hard.extend_from_slice(parsed.hot_clips());
                            }
                            let mut deferred = Vec::new();
                            normalize_product_dependencies(
                                source,
                                product_ref,
                                &mut hard,
                                &mut deferred,
                                &mut budget,
                            )
                            .map_err(|error| walk.locate(error, product_ref))?;
                            for &dependency in &hard {
                                check_stop(stop)?;
                                walk.schedule(dependency, Some(product_ref));
                            }
                            product_graph.insert(product_ref, hard);
                            inspected.insert(product_ref, product.kind);
                            continue;
                        }
                        let mut payload = self
                            .pack_product(source, product, &mut links, stop)
                            .map_err(|error| walk.locate(error, product_ref))?;
                        normalize_product_dependencies(
                            source,
                            product_ref,
                            &mut payload.dependencies,
                            &mut payload.deferred_dependencies,
                            &mut budget,
                        )
                        .map_err(|error| walk.locate(error, product_ref))?;
                        let edges: Vec<AssetProductRef> = payload.all_dependencies().collect();
                        for &dependency in &edges {
                            check_stop(stop)?;
                            walk.schedule(dependency, Some(product_ref));
                        }
                        product_graph.insert(product_ref, edges);
                        if diagnostics.is_some() {
                            inspected.insert(product_ref, payload.kind);
                            if !matches!(
                                payload.kind,
                                NpakEntryKind::Material2d
                                    | NpakEntryKind::Shader2d
                                    | NpakEntryKind::Material3d
                                    | NpakEntryKind::Shader3d
                            ) {
                                continue;
                            }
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
        stop: &mut impl FnMut() -> bool,
    ) -> Result<(), DeliveryError> {
        let mut graph = BTreeMap::new();
        let mut total_edges = 0usize;
        for (&reference, payload) in &mut pack.products {
            check_stop(stop)?;
            let source = self.asset(reference.source_id())?;
            dedup_preserve_order(
                source,
                reference,
                &mut payload.dependencies,
                &mut payload.deferred_dependencies,
            )
            .map_err(|error| walk.locate(error, reference))?;
            let count = payload.dependencies.len() + payload.deferred_dependencies.len();
            if count > MAX_PRODUCT_DEPENDENCIES {
                return Err(walk.locate(
                    source.error(format!(
                        "product {reference} declares {count} dependencies, exceeding the per-product limit of {MAX_PRODUCT_DEPENDENCIES}"
                    )),
                    reference,
                ));
            }
            total_edges = total_edges.checked_add(count).ok_or_else(|| {
                walk.locate(
                    source.error(format!(
                        "cooked pack dependency edge budget exceeded at product {reference}"
                    )),
                    reference,
                )
            })?;
            if total_edges > MAX_PACK_DEPENDENCY_EDGES {
                return Err(walk.locate(
                    source.error(format!(
                        "cooked pack dependency edge budget exceeded at product {reference}"
                    )),
                    reference,
                ));
            }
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
    let mut hard_seen = BTreeSet::new();
    let mut hard_out = Vec::with_capacity(dependencies.len());
    for &target in dependencies.iter() {
        if target == reference {
            return Err(source.error(format!("product {reference} depends on itself")));
        }
        if hard_seen.insert(target) {
            hard_out.push(target);
        }
    }
    *dependencies = hard_out;

    let mut deferred_seen = BTreeSet::new();
    let mut deferred_out = Vec::with_capacity(deferred_dependencies.len());
    for &target in deferred_dependencies.iter() {
        if target == reference {
            return Err(source.error(format!("product {reference} depends on itself")));
        }
        if !hard_seen.contains(&target) && deferred_seen.insert(target) {
            deferred_out.push(target);
        }
    }
    *deferred_dependencies = deferred_out;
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
        let mut remaining = self.limits.max_pack_bytes;
        for bytes in products
            .map(|key| self.products[key].bytes.len())
            .chain(index.map(<[u8]>::len))
        {
            remaining = remaining
                .checked_sub(bytes)
                .ok_or(NpakError::InvalidHeader(
                    "cooked pack payload byte budget exceeded",
                ))?;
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
        let boot_bytes: u64 = boot
            .iter()
            .map(|key| self.products[key].bytes.len() as u64)
            .sum();
        if boot_bytes > MAX_BOOT_PRODUCT_BYTES {
            return Err(NpakError::InvalidHeader(
                "scene boot products exceed the residency budget",
            ));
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
mod tests {
    use std::fs;

    use super::*;
    use crate::process::ProjectTrust;
    use crate::project::AuthoringSession;
    use nara_reflect::ComponentSchemaCatalog;

    #[test]
    fn external_and_cache_admission_agree_on_every_wire_kind() {
        use crate::external_importer::response::admit_payload;
        let root = tempfile::tempdir().unwrap();
        let assets = root.path().join("assets");
        fs::create_dir(&assets).unwrap();
        let id: AssetId = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
        fs::write(
            root.path().join("nara.toml"),
            "[project]\nname='Kinds'\nversion='1.0.0'\n",
        )
        .unwrap();
        fs::write(assets.join("test.bin"), b"bytes").unwrap();
        fs::write(
            assets.join("test.bin.meta"),
            format!(r#"AssetMeta(id:"{id}",importer:"nara.raw",settings:())"#),
        )
        .unwrap();
        let session = AuthoringSession::open(root.path()).unwrap();
        let cooker = Cooker::open(
            &session,
            None,
            ProjectTrust::Untrusted.into(),
            ComponentSchemaCatalog::default(),
        )
        .unwrap();
        let source = cooker.asset(id).unwrap();
        let reference = AssetProductRef::primary(id);
        let pack = |kind, bytes: &[u8]| {
            cooker.pack_product(
                source,
                ImportedProduct::new(reference, kind, bytes.to_vec(), vec![]),
                &mut ProductLinks::default(),
                &mut || false,
            )
        };
        let custom = NpakEntryKind::custom("studio.test").unwrap();
        let builtin = (1..=38).map(|tag| NpakEntryKind::from_wire(tag).unwrap());
        assert!(NpakEntryKind::from_wire(39).is_none());
        for kind in builtin.chain([custom, nara_asset::convex_hull::convex_collision_kind()]) {
            let corrupt = b"\xffinvalid";
            let external = admit_payload(reference, kind, corrupt, &[]);
            let cached = pack(kind, corrupt);
            assert_eq!(external.is_ok(), cached.is_ok(), "{kind:?}");
            assert_eq!(
                cached.is_ok(),
                kind == NpakEntryKind::Raw || kind == custom,
                "{kind:?}"
            );
        }
        // A deferred edge is still evidence for a pre-cache cycle, but cannot force boot residency.
        let target: AssetId = "0193a100-1111-7000-8000-000000000002".parse().unwrap();
        let table = nara_content::table::DataTableSource::from_ron(&format!(
            r#"(
            version:1,table_id:"links",primary_key:"id",
            columns:[(name:"id",kind:String),(name:"target",kind:AssetRef)],
            rows:[{{"id":"one","target":"{target}"}}],
        )"#
        ))
        .unwrap()
        .into_table()
        .encode_cooked()
        .unwrap();
        let external = admit_payload(reference, NpakEntryKind::DataTable, &table, &[]).unwrap();
        let cached = pack(NpakEntryKind::DataTable, &table).unwrap();
        assert!(cached.dependencies.is_empty());
        assert_eq!(
            cached.deferred_dependencies,
            [AssetProductRef::primary(target)]
        );
        assert_eq!(external.refs.deferred, cached.deferred_dependencies);
    }

    #[cfg(feature = "gameplay")]
    #[test]
    fn metadata_inspection_validates_gameplay_payloads_and_dependencies() {
        use nara_asset::{GAMEPLAY_IMPORTER, ImportedBundle, ImporterRegistry};

        let root = tempfile::tempdir().unwrap();
        let assets = root.path().join("assets");
        fs::create_dir(&assets).unwrap();
        let id: AssetId = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
        fs::write(
            root.path().join("nara.toml"),
            "[project]\nname='Game'\nversion='1.0.0'\n",
        )
        .unwrap();
        fs::write(assets.join("relay.gameplay.ron"), "()").unwrap();
        fs::write(
            assets.join("relay.gameplay.ron.meta"),
            format!(r#"AssetMeta(id:"{id}",importer:"{GAMEPLAY_IMPORTER}",settings:())"#),
        )
        .unwrap();
        let session = AuthoringSession::open(root.path()).unwrap();
        let bytes =
            nara_gameplay::encode_cooked(&nara_gameplay::fixture::sample_catalog_spec()).unwrap();
        for (bytes, dependencies, expected) in [
            (b"bad!".to_vec(), vec![], "magic"),
            (
                bytes,
                vec![AssetProductRef::named(id, "other").unwrap()],
                "forbids product dependencies",
            ),
        ] {
            let mut cooker = Cooker::open(
                &session,
                None,
                ProjectTrust::Untrusted.into(),
                ComponentSchemaCatalog::default(),
            )
            .unwrap();
            let mut registry = ImporterRegistry::new();
            registry
                .register_path_independent_adapter(GAMEPLAY_IMPORTER, expected, move |_, ctx| {
                    Ok(ImportedBundle::primary_only(
                        ctx.source_id(),
                        NpakEntryKind::Gameplay,
                        bytes.clone(),
                        dependencies.clone(),
                    ))
                })
                .unwrap();
            cooker.importers = std::sync::Arc::new(registry);
            let mut diagnostics = Vec::new();
            cooker
                .inspect_products(
                    &[],
                    &[id],
                    &mut diagnostics,
                    InspectionMode::MetadataOnly,
                    &mut || false,
                )
                .unwrap();
            assert!(
                diagnostics.iter().any(|d| d.message.contains(expected)),
                "{diagnostics:?}"
            );
        }
    }

    #[cfg(feature = "ai")]
    #[test]
    fn ai_pack_checks_cached_products_and_preserves_lints() {
        use crate::ai::{AiCookMode, FIXTURE};
        use nara_asset::{ImportedBundle, ImporterRegistry};
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("assets");
        fs::create_dir(&dir).unwrap();
        let id: AssetId = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
        fs::write(
            root.path().join("nara.toml"),
            "[project]\nname='AI'\nversion='1.0.0'\n",
        )
        .unwrap();
        fs::write(dir.join("guard.ai.ron"), FIXTURE).unwrap();
        fs::write(
            dir.join("guard.ai.ron.meta"),
            format!(r#"AssetMeta(id:"{id}",importer:"nara.ai",settings:())"#),
        )
        .unwrap();
        let session = AuthoringSession::open(root.path()).unwrap();
        let open = || {
            let mut policy: crate::delivery::CookPolicy = ProjectTrust::Untrusted.into();
            policy.use_import_cache = true;
            Cooker::open(&session, None, policy, ComponentSchemaCatalog::default()).unwrap()
        };
        for hits in [0, 1] {
            let mut cooker = open();
            let pack = cooker.build_pack(&[], &[id], &mut || false).unwrap();
            assert_eq!(
                pack.products[&AssetProductRef::primary(id)].kind,
                NpakEntryKind::AiBundle
            );
            assert_eq!(cooker.cache_hits, hits);
            assert!(
                cooker
                    .scene_diagnostics()
                    .iter()
                    .any(|d| d.code.ends_with("UnusedQuotaPool") && d.asset_id == Some(id))
            );
        }
        // A faulty adapter can populate the cache before the product check fails.
        // Its second invocation must hit that cache and still reject the symbols.
        for (version, kind, expected) in [
            ("fixture.tampered", NpakEntryKind::AiBundle, "DEBUG_SYMBOLS"),
            (
                "fixture.raw",
                NpakEntryKind::Raw,
                "must emit AiBundle, found Raw",
            ),
        ] {
            let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            for _ in 0..2 {
                let mut cooker = open();
                let mut registry = ImporterRegistry::new();
                let count = calls.clone();
                registry
                    .register_path_independent_adapter(
                        nara_asset::AI_IMPORTER,
                        version,
                        move |src, ctx| {
                            count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            let bytes = if kind == NpakEntryKind::Raw {
                                src.to_vec()
                            } else {
                                crate::ai::compile(src, AiCookMode::DevelopmentWithSymbols)
                                    .unwrap()
                                    .0
                            };
                            Ok(ImportedBundle::primary_only(
                                ctx.source_id(),
                                kind,
                                bytes,
                                vec![],
                            ))
                        },
                    )
                    .unwrap();
                cooker.importers = std::sync::Arc::new(registry);
                let err = cooker.build_pack(&[], &[id], &mut || false).err().unwrap();
                assert!(err.to_string().contains(expected), "{err}");
            }
            assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 1);
        }
    }

    fn check_budget(bytes: usize, entries: usize, expected: &str) {
        let project = tempfile::tempdir().unwrap();
        let assets = project.path().join("assets");
        fs::create_dir(&assets).unwrap();
        let ids = [
            "0193f300-657f-7000-8000-000000000101".parse().unwrap(),
            "0193f300-657f-7000-8000-000000000102".parse().unwrap(),
        ];
        for (index, id) in ids.iter().enumerate() {
            fs::write(assets.join(format!("{index}.bin")), b"raw").unwrap();
            fs::write(
                assets.join(format!("{index}.bin.meta")),
                format!("AssetMeta(id: \"{id}\", importer: \"nara.raw\", settings: ())"),
            )
            .unwrap();
        }
        fs::write(
            project.path().join("nara.toml"),
            "[project]\nname='Test'\nversion='1.0.0'\n",
        )
        .unwrap();
        let mut cooker = Cooker::open(
            &AuthoringSession::open(project.path()).unwrap(),
            None,
            ProjectTrust::Untrusted.into(),
            ComponentSchemaCatalog::default(),
        )
        .unwrap();
        cooker.limits = CookPackLimits {
            max_total_bytes: 6,
            max_pack_bytes: 3,
            max_entries: 1,
        };
        assert_eq!(
            cooker.build_pack(&[], &ids, &mut || false).unwrap().len(),
            2
        );
        let mut diagnostics = Vec::new();
        cooker
            .walk_products(
                &[],
                &ids,
                None,
                &mut || false,
                PackBudget {
                    bytes,
                    entries,
                    max_product_dependencies: MAX_PRODUCT_DEPENDENCIES,
                    dependency_edges: MAX_PACK_DEPENDENCY_EDGES,
                },
                Some((InspectionMode::MetadataOnly, &mut diagnostics)),
            )
            .unwrap();
        assert_eq!(diagnostics.len(), 1);
        assert!(diagnostics[0].message.contains(expected));
        let mut wrong = Vec::new();
        cooker
            .inspect_products(
                &ids[..1],
                &[],
                &mut wrong,
                InspectionMode::MetadataOnly,
                &mut || false,
            )
            .unwrap();
        assert!(
            wrong
                .iter()
                .any(|d| d.message.contains("Scene") && d.message.contains("Raw")),
            "{wrong:?}"
        );
        match cooker.build_pack_with_budget(
            &[],
            &ids,
            None,
            &mut || false,
            PackBudget {
                bytes,
                entries,
                max_product_dependencies: MAX_PRODUCT_DEPENDENCIES,
                dependency_edges: MAX_PACK_DEPENDENCY_EDGES,
            },
        ) {
            Err(DeliveryError::Asset { id, path, message }) => {
                assert_eq!(id, ids[1]);
                assert_eq!(path, "assets/1.bin");
                assert!(message.contains(expected), "{message}");
            }
            _ => panic!("expected a structured budget failure for the second asset"),
        }
    }

    #[test]
    fn metadata_checks_image_settings_before_opening_pixels() {
        let project = tempfile::tempdir().unwrap();
        let assets = project.path().join("assets");
        fs::create_dir(&assets).unwrap();
        let id = "0193f300-657f-7000-8000-000000000101".parse().unwrap();
        fs::write(assets.join("test.png"), b"invalid").unwrap();
        fs::write(assets.join("test.png.meta"), format!(r#"AssetMeta(id: "{id}", importer: "nara.image", settings: (srgb:true, normal_map:true))"#)).unwrap();
        fs::write(
            project.path().join("nara.toml"),
            "[project]\nname='Test'\nversion='1.0.0'\n",
        )
        .unwrap();
        let cooker = Cooker::open(
            &AuthoringSession::open(project.path()).unwrap(),
            None,
            ProjectTrust::Untrusted.into(),
            ComponentSchemaCatalog::default(),
        )
        .unwrap();
        let error = cooker.inspect_leaf(cooker.asset(id).unwrap()).unwrap_err();
        assert!(
            error.to_string().to_lowercase().contains("normal"),
            "{error}"
        );
    }

    #[test]
    fn cook_enforces_cumulative_payload_bytes() {
        check_budget(5, 2, "payload byte budget");
    }

    #[test]
    fn cook_enforces_cumulative_entry_count() {
        check_budget(6, 1, "entry budget");
    }

    #[test]
    fn metadata_only_shortcuts_character_products_while_traversing_pose_db_dependencies() {
        use nara_asset::{ImportedBundle, ImporterRegistry};

        let project = tempfile::tempdir().unwrap();
        let assets = project.path().join("assets");
        fs::create_dir(&assets).unwrap();
        let db_id: AssetId = "0193f300-657f-7000-8000-000000000201".parse().unwrap();
        let hot_id: AssetId = "0193f300-657f-7000-8000-000000000202".parse().unwrap();
        let rig_id: AssetId = "0193f300-657f-7000-8000-000000000203".parse().unwrap();
        let missing_hot: AssetId = "0193f300-657f-7000-8000-000000000204".parse().unwrap();

        for (name, id, importer) in [
            ("db.bin", db_id, "fixture.db"),
            ("hot.bin", hot_id, "fixture.hot"),
            ("rig.bin", rig_id, "fixture.rig"),
        ] {
            fs::write(assets.join(name), b"x").unwrap();
            fs::write(
                assets.join(format!("{name}.meta")),
                format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: ())"#),
            )
            .unwrap();
        }
        fs::write(
            project.path().join("nara.toml"),
            "[project]\nname='Test'\nversion='1.0.0'\n",
        )
        .unwrap();

        let make_importers = |version: &'static str, db_dep: AssetId| {
            let mut importers = ImporterRegistry::new();
            importers
                .register_path_independent_adapter("fixture.db", version, move |_, ctx| {
                    Ok(ImportedBundle::primary_only(
                        ctx.source_id(),
                        NpakEntryKind::PoseDatabase,
                        // Deliberately invalid PDB0 bytes prove MetadataOnly skips payload validation.
                        b"not-a-pdb0".to_vec(),
                        vec![AssetProductRef::primary(db_dep)],
                    ))
                })
                .unwrap();
            importers
                .register_path_independent_adapter("fixture.hot", version, |_, ctx| {
                    Ok(ImportedBundle::primary_only(
                        ctx.source_id(),
                        NpakEntryKind::SkeletalClip,
                        b"not-a-pclip".to_vec(),
                        Vec::new(),
                    ))
                })
                .unwrap();
            importers
                .register_path_independent_adapter("fixture.rig", version, |_, ctx| {
                    Ok(ImportedBundle::primary_only(
                        ctx.source_id(),
                        NpakEntryKind::CharacterRig,
                        b"not-an-nchr".to_vec(),
                        Vec::new(),
                    ))
                })
                .unwrap();
            importers
        };

        let session = AuthoringSession::open(project.path()).unwrap();
        let mut cooker = Cooker::open(
            &session,
            None,
            ProjectTrust::Untrusted.into(),
            ComponentSchemaCatalog::default(),
        )
        .unwrap();
        cooker.cache = None;
        cooker.importers = std::sync::Arc::new(make_importers("v1", hot_id));
        let mut diagnostics = Vec::new();
        cooker
            .inspect_products(
                &[],
                &[db_id, rig_id],
                &mut diagnostics,
                InspectionMode::MetadataOnly,
                &mut || false,
            )
            .unwrap();
        assert!(diagnostics.is_empty(), "{diagnostics:?}");

        cooker.importers = std::sync::Arc::new(make_importers("v2", missing_hot));
        let mut missing_diags = Vec::new();
        cooker
            .inspect_products(
                &[],
                &[db_id],
                &mut missing_diags,
                InspectionMode::MetadataOnly,
                &mut || false,
            )
            .unwrap();
        assert!(
            missing_diags
                .iter()
                .any(|d| d.message.contains(&missing_hot.to_string())),
            "expected missing hot clip dependency diagnostic, got {missing_diags:?}"
        );
    }

    #[cfg(feature = "baozi-importer")]
    #[test]
    fn metadata_only_extracts_pose_database_embedded_hot_clips() {
        use nara_asset::{AssetMeta, ImportContext, ImportedBundle, ImporterRegistry};

        let project = tempfile::tempdir().unwrap();
        let assets = project.path().join("assets");
        fs::create_dir(&assets).unwrap();
        let db_id: AssetId = "0193f300-657f-7000-8000-000000000211".parse().unwrap();
        let hot_id: AssetId = "0193f300-657f-7000-8000-000000000212".parse().unwrap();
        let missing_hot: AssetId = "0193f300-657f-7000-8000-000000000213".parse().unwrap();

        for (name, id, importer) in [
            ("db.bin", db_id, "fixture.db"),
            ("hot.bin", hot_id, "fixture.hot"),
        ] {
            fs::write(assets.join(name), b"x").unwrap();
            fs::write(
                assets.join(format!("{name}.meta")),
                format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: ())"#),
            )
            .unwrap();
        }
        fs::write(
            project.path().join("nara.toml"),
            "[project]\nname='PoseDbEmbedded'\nversion='1.0.0'\n",
        )
        .unwrap();

        let glb =
            include_bytes!("../../../tests/fixtures/baozi_extended/RiggedSimple/RiggedSimple.glb");
        let baozi_meta = AssetMeta::from_ron(format!(
            r#"AssetMeta(id: "{db_id}", importer: "nara.baozi", settings: ())"#
        ))
        .unwrap();
        let baozi_path = AssetSourcePath::new("assets/rigged.glb").unwrap();
        let baozi_ctx = ImportContext::new(&baozi_meta, "test").with_source_path(&baozi_path);
        let cooked_pose = nara_import_baozi::cook_pose_database(glb, &baozi_ctx, None).unwrap();
        let base_db =
            nara_animation::PoseDatabaseAsset::from_bytes(cooked_pose.database_product.bytes)
                .unwrap();

        let make_importers = |hot_target: AssetId| {
            let npdb_bytes = base_db
                .clone()
                .with_hot_clips(vec![AssetProductRef::primary(hot_target)])
                .unwrap()
                .encode_cooked()
                .unwrap();
            let mut importers = ImporterRegistry::new();
            importers
                .register_path_independent_adapter("fixture.db", "v1", move |_, ctx| {
                    // Empty product.dependencies: hot clip ref exists ONLY inside embedded NPDB!
                    Ok(ImportedBundle::primary_only(
                        ctx.source_id(),
                        NpakEntryKind::PoseDatabase,
                        npdb_bytes.clone(),
                        Vec::new(),
                    ))
                })
                .unwrap();
            importers
                .register_path_independent_adapter("fixture.hot", "v1", |_, ctx| {
                    Ok(ImportedBundle::primary_only(
                        ctx.source_id(),
                        NpakEntryKind::SkeletalClip,
                        b"not-checked-in-metadata-only".to_vec(),
                        Vec::new(),
                    ))
                })
                .unwrap();
            importers
        };

        let session = AuthoringSession::open(project.path()).unwrap();
        let mut cooker = Cooker::open(
            &session,
            None,
            ProjectTrust::Untrusted.into(),
            ComponentSchemaCatalog::default(),
        )
        .unwrap();
        cooker.cache = None;
        cooker.importers = std::sync::Arc::new(make_importers(hot_id));
        let mut ok_diags = Vec::new();
        cooker
            .inspect_products(
                &[],
                &[db_id],
                &mut ok_diags,
                InspectionMode::MetadataOnly,
                &mut || false,
            )
            .unwrap();
        assert!(ok_diags.is_empty(), "{ok_diags:?}");

        cooker.importers = std::sync::Arc::new(make_importers(missing_hot));
        let mut missing_diags = Vec::new();
        cooker
            .inspect_products(
                &[],
                &[db_id],
                &mut missing_diags,
                InspectionMode::MetadataOnly,
                &mut || false,
            )
            .unwrap();
        assert!(
            missing_diags
                .iter()
                .any(|d| d.message.contains(&missing_hot.to_string())),
            "MetadataOnly must traverse embedded NPDB hot_clips, got {missing_diags:?}"
        );
    }

    #[test]
    fn rejects_self_ref_cycles_budgets_and_validates_on_nic1_cache_hits() {
        use nara_asset::{ImportedBundle, ImportedProduct, ImporterRegistry};
        use nara_content::table::DataTableSource;

        let project = tempfile::tempdir().unwrap();
        let assets = project.path().join("assets");
        fs::create_dir(&assets).unwrap();
        let id_a: AssetId = "0193f300-657f-7000-8000-000000000301".parse().unwrap();
        let id_b: AssetId = "0193f300-657f-7000-8000-000000000302".parse().unwrap();
        let id_c: AssetId = "0193f300-657f-7000-8000-000000000303".parse().unwrap();
        let id_d: AssetId = "0193f300-657f-7000-8000-000000000304".parse().unwrap();
        for (name, id, importer) in [
            ("a.bin", id_a, "fixture.a"),
            ("b.bin", id_b, "fixture.b"),
            ("c.bin", id_c, "fixture.c"),
            ("d.bin", id_d, "fixture.d"),
        ] {
            fs::write(assets.join(name), name.as_bytes()).unwrap();
            fs::write(
                assets.join(format!("{name}.meta")),
                format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: ())"#),
            )
            .unwrap();
        }
        fs::write(
            project.path().join("nara.toml"),
            "[project]\nname='GraphTest'\nversion='1.0.0'\n",
        )
        .unwrap();

        let ref_a = AssetProductRef::primary(id_a);
        let ref_b = AssetProductRef::primary(id_b);
        let ref_c = AssetProductRef::primary(id_c);
        let ref_d = AssetProductRef::primary(id_d);
        let sub_a = AssetProductRef::named(id_a, "sub").unwrap();

        let open_cooker = |importers: ImporterRegistry, use_cache: bool| {
            let session = AuthoringSession::open(project.path()).unwrap();
            let mut policy: crate::delivery::CookPolicy = ProjectTrust::Untrusted.into();
            policy.use_import_cache = use_cache;
            let mut cooker =
                Cooker::open(&session, None, policy, ComponentSchemaCatalog::default()).unwrap();
            cooker.importers = std::sync::Arc::new(importers);
            cooker
        };

        // 1. Self-reference on ImportedProduct.dependencies (both Cook and MetadataOnly).
        let mut self_ref_importers = ImporterRegistry::new();
        self_ref_importers
            .register_path_independent_adapter("fixture.a", "v-self", move |_, ctx| {
                Ok(ImportedBundle::primary_only(
                    ctx.source_id(),
                    NpakEntryKind::Raw,
                    b"a".to_vec(),
                    vec![ref_a],
                ))
            })
            .unwrap();
        let mut cooker = open_cooker(self_ref_importers, false);
        let err = cooker
            .build_pack(&[], &[id_a], &mut || false)
            .err()
            .unwrap();
        assert!(
            err.to_string().contains("depends on itself"),
            "expected self-ref error, got {err}"
        );
        let mut diags = Vec::new();
        cooker
            .inspect_products(
                &[],
                &[id_a],
                &mut diags,
                InspectionMode::MetadataOnly,
                &mut || false,
            )
            .unwrap();
        assert!(
            diags
                .iter()
                .any(|d| d.message.contains("depends on itself")),
            "expected self-ref diagnostic in MetadataOnly, got {diags:?}"
        );

        // 2. Same-bundle cycle (A -> A#sub -> A).
        let mut same_bundle_importers = ImporterRegistry::new();
        same_bundle_importers
            .register_path_independent_adapter("fixture.a", "v-bundle-cycle", move |_, ctx| {
                let primary = ImportedProduct::new(
                    AssetProductRef::primary(ctx.source_id()),
                    NpakEntryKind::Raw,
                    b"primary".to_vec(),
                    vec![sub_a],
                );
                let sub =
                    ImportedProduct::new(sub_a, NpakEntryKind::Raw, b"sub".to_vec(), vec![ref_a]);
                ImportedBundle::new(primary, vec![sub])
            })
            .unwrap();
        let mut cooker = open_cooker(same_bundle_importers, false);
        let err = cooker
            .build_pack(&[], &[id_a], &mut || false)
            .err()
            .unwrap();
        let msg = err.to_string();
        assert!(
            msg.contains("product dependency cycle")
                && msg.contains(&ref_a.to_string())
                && msg.contains(&sub_a.to_string()),
            "expected same-bundle cycle error, got {msg}"
        );

        // 3. Cross-source cycle (A -> B -> C -> A) AND NIC1 cache hit validation!
        // First cook A -> B -> C (acyclic) into NIC1 so A and B are warm cache entries.
        let build_chain_importers = |c_version: &'static str, c_deps: Vec<AssetProductRef>| {
            let mut reg = ImporterRegistry::new();
            reg.register_path_independent_adapter("fixture.a", "v-cache-1", move |_, ctx| {
                Ok(ImportedBundle::primary_only(
                    ctx.source_id(),
                    NpakEntryKind::Raw,
                    b"a".to_vec(),
                    vec![ref_b],
                ))
            })
            .unwrap();
            reg.register_path_independent_adapter("fixture.b", "v-cache-1", move |_, ctx| {
                Ok(ImportedBundle::primary_only(
                    ctx.source_id(),
                    NpakEntryKind::Raw,
                    b"b".to_vec(),
                    vec![ref_c],
                ))
            })
            .unwrap();
            reg.register_path_independent_adapter("fixture.c", c_version, move |_, ctx| {
                Ok(ImportedBundle::primary_only(
                    ctx.source_id(),
                    NpakEntryKind::Raw,
                    b"c".to_vec(),
                    c_deps.clone(),
                ))
            })
            .unwrap();
            reg
        };
        let mut cooker = open_cooker(build_chain_importers("v-acyclic", vec![]), true);
        assert_eq!(
            cooker
                .build_pack(&[], &[id_a], &mut || false)
                .unwrap()
                .len(),
            3
        );
        assert_eq!((cooker.cache_hits, cooker.cache_misses), (0, 3));

        // Now C introduces a back-edge C -> A while A and B come straight from NIC1 cache hits.
        let mut cooker = open_cooker(build_chain_importers("v-cyclic", vec![ref_a]), true);
        let err = cooker
            .build_pack(&[], &[id_a], &mut || false)
            .err()
            .unwrap();
        assert_eq!(cooker.cache_hits, 2, "A and B must have hit NIC1");
        assert_eq!(cooker.cache_misses, 1, "only C should have missed NIC1");
        let msg = err.to_string();
        assert!(
            msg.contains("product dependency cycle")
                && msg.contains(&ref_a.to_string())
                && msg.contains(&ref_b.to_string())
                && msg.contains(&ref_c.to_string()),
            "expected cross-source cycle on NIC1 hit, got {msg}"
        );

        // 4. Mixed hard + deferred cycle (DataTable A --deferred--> B --hard--> A).
        let table = DataTableSource::from_ron(&format!(
            r#"(
                version: 1,
                table_id: "links",
                primary_key: "id",
                columns: [(name: "id", kind: String), (name: "target", kind: AssetRef)],
                rows: [{{"id": "row1", "target": "{id_b}"}}],
            )"#
        ))
        .unwrap()
        .into_table();
        let table_bytes = table.encode_cooked().unwrap();
        let mut deferred_cycle = ImporterRegistry::new();
        deferred_cycle
            .register_path_independent_adapter("fixture.a", "v-def-1", move |_, ctx| {
                Ok(ImportedBundle::primary_only(
                    ctx.source_id(),
                    NpakEntryKind::DataTable,
                    table_bytes.clone(),
                    vec![],
                ))
            })
            .unwrap();
        deferred_cycle
            .register_path_independent_adapter("fixture.b", "v-def-1", move |_, ctx| {
                Ok(ImportedBundle::primary_only(
                    ctx.source_id(),
                    NpakEntryKind::Raw,
                    b"b".to_vec(),
                    vec![ref_a],
                ))
            })
            .unwrap();
        let mut cooker = open_cooker(deferred_cycle, false);
        let err = cooker
            .build_pack(&[], &[id_a], &mut || false)
            .err()
            .unwrap();
        assert!(
            err.to_string().contains("product dependency cycle"),
            "expected deferred+hard cycle error, got {err}"
        );

        // 5. Order-preserving deduplication + hard-over-deferred precedence + budgets.
        let mut order_importers = ImporterRegistry::new();
        order_importers
            .register_path_independent_adapter("fixture.a", "v-order", move |_, ctx| {
                Ok(ImportedBundle::primary_only(
                    ctx.source_id(),
                    NpakEntryKind::Raw,
                    b"a".to_vec(),
                    vec![ref_d, ref_b, ref_d, ref_c, ref_b],
                ))
            })
            .unwrap();
        for (importer, byte) in [
            ("fixture.b", b"b"),
            ("fixture.c", b"c"),
            ("fixture.d", b"d"),
        ] {
            order_importers
                .register_path_independent_adapter(importer, "v-order", move |_, ctx| {
                    Ok(ImportedBundle::primary_only(
                        ctx.source_id(),
                        NpakEntryKind::Raw,
                        byte.to_vec(),
                        vec![],
                    ))
                })
                .unwrap();
        }
        let mut cooker = open_cooker(order_importers.clone(), false);
        let pack = cooker.build_pack(&[], &[id_a], &mut || false).unwrap();
        assert_eq!(
            pack.products[&ref_a].dependencies,
            vec![ref_d, ref_b, ref_c],
            "deduplication must preserve positional order without sorting"
        );

        // Hard-over-deferred precedence check.
        let mut hard = vec![ref_c, ref_b, ref_c];
        let mut deferred = vec![ref_b, ref_d, ref_d];
        dedup_preserve_order(cooker.asset(id_a).unwrap(), ref_a, &mut hard, &mut deferred).unwrap();
        assert_eq!(hard, vec![ref_c, ref_b]);
        assert_eq!(deferred, vec![ref_d]);

        // Per-product dependency budget check.
        let mut cooker = open_cooker(order_importers.clone(), false);
        let err = cooker
            .build_pack_with_budget(
                &[],
                &[id_a],
                None,
                &mut || false,
                PackBudget {
                    bytes: DEFAULT_COOK_TOTAL_BYTES,
                    entries: MAX_NPAK_ENTRIES,
                    max_product_dependencies: 2,
                    dependency_edges: MAX_PACK_DEPENDENCY_EDGES,
                },
            )
            .err()
            .unwrap();
        assert!(
            err.to_string().contains("per-product limit"),
            "expected per-product budget error, got {err}"
        );

        // Per-pack dependency edge budget check.
        let mut cooker = open_cooker(order_importers, false);
        let err = cooker
            .build_pack_with_budget(
                &[],
                &[id_a],
                None,
                &mut || false,
                PackBudget {
                    bytes: DEFAULT_COOK_TOTAL_BYTES,
                    entries: MAX_NPAK_ENTRIES,
                    max_product_dependencies: MAX_PRODUCT_DEPENDENCIES,
                    dependency_edges: 2,
                },
            )
            .err()
            .unwrap();
        assert!(
            err.to_string().contains("dependency edge budget"),
            "expected per-pack dependency edge budget error, got {err}"
        );
    }
}

#[cfg(all(test, feature = "3d"))]
#[path = "../../../tests/unit/delivery/graphs.rs"]
mod graph_tests;
