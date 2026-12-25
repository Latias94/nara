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
use crate::delivery::{check_stop, freshness::CookInputs};
use crate::{diagnostics::Diagnostic, source::InspectionMode};

pub const DEFAULT_COOK_TOTAL_BYTES: usize = 4usize.saturating_mul(1024 * 1024 * 1024);
pub const DEFAULT_MAX_PACK_BYTES: usize = (nara_manifest::DEFAULT_SEGMENT_MIB as usize) << 20;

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
}

impl PackBudget {
    fn project(limits: CookPackLimits) -> Self {
        // The manifest itself bounds the total number of products.
        Self {
            bytes: limits.max_total_bytes,
            entries: MAX_NPAK_ENTRIES,
        }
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
        links.finish(self, pack, stop).map_err(|error| {
            let diagnostic = Diagnostic::from(&error);
            let reference = diagnostic
                .product_ref
                .or_else(|| diagnostic.asset_id.map(AssetProductRef::primary));
            if let Some(reference) = reference {
                walk.locate(error, reference)
            } else {
                error
            }
        })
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
                    if source.meta.importer() == BAKED_SCENE_IMPORTER {
                        let chain = walk.chain(reference);
                        self.record_delivery_scene(id, chain, stop)?;
                        self.check_baked_scene(id)?;
                    }
                    let source = self.asset(id)?;
                    let (bundle, hit) = self.cook_asset(
                        source,
                        inputs.as_deref_mut(),
                        &mut ImportCacheOptions {
                            max_bytes: budget.bytes,
                            max_entries: budget.entries,
                            stop,
                        },
                    )?;
                    check_stop(stop)?;
                    for product in bundle.products() {
                        check_stop(stop)?;
                        budget.reserve(source, product)?;
                    }
                    for product in bundle.into_products() {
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
                            for dependency in product.dependencies {
                                check_stop(stop)?;
                                walk.schedule(dependency, Some(product_ref));
                            }
                            inspected.insert(product_ref, product.kind);
                            continue;
                        }
                        let payload = self
                            .pack_product(source, product, &mut links, stop)
                            .map_err(|error| walk.locate(error, product_ref))?;
                        for dependency in payload.all_dependencies() {
                            check_stop(stop)?;
                            walk.schedule(dependency, Some(product_ref));
                        }
                        if diagnostics.is_some() {
                            inspected.insert(product_ref, payload.kind);
                            if !matches!(
                                payload.kind,
                                NpakEntryKind::Material2d | NpakEntryKind::Shader2d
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
                if !pack.contains_key(&reference) && !inspected.contains_key(&reference) {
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
        if let Some(diagnostics) = diagnostics {
            links.check_inspected_kinds(&inspected, stop, |error, reference| {
                diagnostics.push(Diagnostic::from(&walk.locate(error, reference)));
            })?;
        }
        check_stop(stop)?;
        Ok((pack, links, walk))
    }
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
                PackBudget { bytes, entries },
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
            PackBudget { bytes, entries },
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
}
