//! Incremental, source-independent game delivery for the host and web.

mod archive_io;
mod assets;
#[cfg(feature = "3d")]
pub(crate) use assets::prove_material_3d;
mod contracts;
mod cook_flow;
mod export_flow;
mod failures;
mod font_delivery;
pub use font_delivery::{DeliveryPolicy, FontDeliveryError, FontDeliveryPlan, FontShardPlan};
mod freshness;
#[cfg(feature = "3d")]
pub mod impostor;
mod inspection;
mod planning;
pub(crate) mod product_graph;
pub(crate) mod product_validation;
mod schema_selection;
mod segments;
mod static_files;
#[cfg(all(test, feature = "2d", feature = "3d"))]
#[path = "../tests/unit/delivery/mod.rs"]
mod tests;
pub mod texture_package;
#[cfg(feature = "web-export")]
mod web;

pub use crate::project::{GAME_ARCHIVE, project_archive};
pub use assets::{CookPackLimits, DEFAULT_COOK_TOTAL_BYTES, DEFAULT_MAX_PACK_BYTES};
pub use contracts::{
    DeliveryImporters, DeliveryRequirement, ProductContract, ProductContractError,
    ProductContractRegistry, ProductContractTarget, ProductPayloadValidator,
    ProductValidationOutcome, TargetDeliveryError, verify_target_delivery,
};
#[cfg(feature = "baozi-importer")]
pub use freshness::import_bake_model;
pub use inspection::{PackInspectionError, inspect_manifest_metadata, inspect_pack_metadata};
pub use nara_asset::cook::{ImportCacheStats, SharedDdcConfig, SharedDdcMode};
pub use segments::with_cook_snapshot;
#[cfg(feature = "web-export")]
pub use segments::{WebIntegrityError, WebSegmentBudgetError, WebSegmentLimit};

pub use archive_io::{
    BakeArchive, open_bake_archive, open_project_archive, open_project_archive_interruptible,
    verify_bake_archive, verify_bake_archive_interruptible, verify_delivery_archive_interruptible,
};
pub use cook_flow::{
    cook_capture_archive, cook_project, cook_project_with_cache_stats, cook_project_with_importers,
    cook_project_with_limits, cook_project_with_options,
};
pub use export_flow::{
    export_project_for_target, export_project_for_target_with_importers,
    export_project_for_target_with_limits, export_project_with_shared_ddc,
};
pub use failures::DeliveryError;
pub(crate) use failures::dependency_chain;
pub(crate) use planning::ExportPlan;
pub use planning::{
    CookOptions, DeliveryReport, ExportBuildReport, ExportOptions, ExportTarget, PrecompressedWasm,
    SegmentedDeliveryReport, WebWasmReport,
};

use std::sync::OnceLock;

use nara_asset::{ImportError, ImporterRegistry};
use nara_manifest::ProjectDelivery;
use nara_reflect::ComponentSchemaCatalog;

use self::archive_io::write_archive;
use self::assets::Cooker;
use self::planning::{CookPolicy, SchemaPublication};
use self::schema_selection::{active_cook_schema_fingerprint, build_features, prepare};
use crate::baked_scene::DeliveryScene;

// The delivery fixtures share these names through their parent module.
#[cfg(all(test, feature = "2d", feature = "3d"))]
use fixture_imports::*;
#[cfg(all(test, feature = "2d", feature = "3d"))]
mod fixture_imports {
    #[cfg(feature = "web-export")]
    pub(super) use super::schema_selection::load_schemas;
    pub(super) use super::{cook_flow::cook_with_policy, schema_selection::schema_cache_path};
    #[cfg(feature = "web-export")]
    pub(super) use crate::project::AuthoringSession;
    pub(super) use crate::{
        process::ProjectTrust,
        project::{CargoPackage, ProjectCheckError},
        schema::{SCHEMA_BINARY, SchemaCacheError, read_schema_cache, scene_schemas},
    };
    pub(super) use nara_asset::{AssetProductRef, cook::hash};
    pub(super) use nara_core::{AssetId, ProjectWorkspaceLayout};
    pub(super) use nara_manifest::BitmaskLabelError;
    #[cfg(feature = "web-export")]
    pub(super) use nara_manifest::ProjectManifest;
    pub(super) use nara_scene::authoring::prefab::PrefabError;
    pub(super) use std::{
        fs,
        path::{Path, PathBuf},
    };
}

#[cfg(feature = "3d")]
use nara_pbr_shader::{PSO_MANIFEST, PSO_MANIFEST_COOKED};
// Reserve the 3D artifact names across profiles for publication and recovery.
#[cfg(not(feature = "3d"))]
const PSO_MANIFEST: &str = "pso_manifest.json";
#[cfg(not(feature = "3d"))]
const PSO_MANIFEST_COOKED: &str = "pso_manifest.npso";

// ADR-015 sets the AI product ceiling independently of the codec's wire limits.
const _: () = assert!(
    nara_asset::NpakEntryKind::AiBundle
        .default_max_product_bytes()
        .unwrap()
        == crate::AI_BUNDLE_MAX_BYTES
);
#[cfg(feature = "gameplay")]
const _: () = assert!(
    nara_asset::NpakEntryKind::Gameplay
        .default_max_product_bytes()
        .unwrap()
        == nara_gameplay::GameplayLimits::MAX.max_cooked_bytes
);

/// Format limits apply equally to external tools and cached imports.
pub(crate) fn product_byte_limit(kind: nara_asset::NpakEntryKind) -> Option<usize> {
    Some(product_validation::spec(kind).byte_limit)
}

fn raw_primary_forbidden(
    path: &nara_asset::AssetSourcePath,
    kind: nara_asset::NpakEntryKind,
) -> bool {
    kind == nara_asset::NpakEntryKind::Raw && nara_asset::requires_cooked_importer(path)
}

/// Builds the stock asset importer registry. A project host may register additional adapters.
pub fn default_importers() -> Result<ImporterRegistry, ImportError> {
    stock_importers().cloned()
}

pub(crate) fn stock_importers() -> Result<&'static ImporterRegistry, ImportError> {
    static STOCK: OnceLock<ImporterRegistry> = OnceLock::new();
    if let Some(registry) = STOCK.get() {
        return Ok(registry);
    }
    let registry = assets::importers::registry()?;
    #[cfg(feature = "spine2d")]
    let registry = {
        let mut registry = registry;
        registry.register(crate::import_spine2d::Spine2dImporter)?;
        registry
    };
    Ok(STOCK.get_or_init(|| registry))
}

pub(crate) fn inspect_delivery_closure(
    index: &crate::source::Inspection,
    profile: Option<&ProjectDelivery>,
    additional: &[crate::source::IndexedAsset<'_>],
    catalog: &ComponentSchemaCatalog,
    diagnostics: &mut Vec<crate::diagnostics::Diagnostic>,
    (mode, stop): (crate::source::InspectionMode, &mut dyn FnMut() -> bool),
) -> Result<Vec<DeliveryScene>, DeliveryError> {
    let pinned = profile.map_or(&[][..], |profile| profile.pinned_baked_scenes.as_slice());
    Cooker::for_inspection(index, catalog, pinned).inspect_closure(
        profile,
        additional,
        diagnostics,
        mode,
        stop,
    )
}

pub(crate) fn portable_bake_importer(importer: &dyn nara_asset::AssetImporter) -> bool {
    // Lighting consumes source geometry and shading inputs. Delivery block formats,
    // feature tags and audio profiles do not change these stock adapters' semantics.
    // Keep target equality mandatory for host overrides and external tools.
    matches!(
        importer.id(),
        nara_asset::MATERIAL_3D_IMPORTER
            | nara_asset::HDR_IMAGE_IMPORTER
            | nara_asset::IMAGE_IMPORTER
            | nara_asset::MODEL_IMPORTER
    ) && assets::importers::is_stock(importer).unwrap_or(false)
}

// Generated artifacts and build inputs must be regular children of their
// respective directories. Read and copy through the confined handle.
fn open_regular_child(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    use std::{ffi::OsStr, io};

    let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let name = path
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or(io::ErrorKind::InvalidInput)?;
    nara_core::fs::SafeDir::open_for_lookup(parent)?.open_file(name)
}

fn delivery_profile(
    manifest: &nara_manifest::ProjectManifest,
) -> Result<&ProjectDelivery, DeliveryError> {
    manifest
        .delivery
        .as_ref()
        .ok_or(DeliveryError::MissingDeliveryProfile)
}

fn check_stop(stop: &mut dyn FnMut() -> bool) -> Result<(), DeliveryError> {
    if stop() {
        Err(DeliveryError::Interrupted)
    } else {
        Ok(())
    }
}

fn check_export_stop(stop: &mut dyn FnMut() -> bool) -> Result<(), DeliveryError> {
    if stop() {
        Err(DeliveryError::ExportInterrupted)
    } else {
        Ok(())
    }
}
