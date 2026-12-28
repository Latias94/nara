//! Incremental, source-independent game delivery for the host and web.

mod assets;
#[cfg(feature = "3d")]
pub(crate) use assets::prove_material_3d;
mod contracts;
mod freshness;
mod inspection;
pub(crate) mod product_graph;
pub(crate) mod product_validation;
mod segments;
mod static_files;
#[cfg(all(test, feature = "2d", feature = "3d"))]
#[path = "../tests/unit/delivery/mod.rs"]
mod tests;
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

use nara_asset::cook::hash;
use std::{
    collections::BTreeSet,
    fs,
    io::{self, Write as _},
    path::{self, Path, PathBuf},
    process::ExitStatus,
    sync::OnceLock,
};

use nara_asset::{
    AssetProductRef, AssetScanError, ImportError, ImporterRegistry,
    cooked::{AssetBuildManifestError, NpakArchive, NpakError},
};
use nara_core::{AssetId, ProjectWorkspaceLayout};
#[cfg(feature = "3d")]
use nara_pbr_shader::PsoManifestError;
use nara_reflect::{ComponentCodecError, ComponentRegistryError, ComponentSchemaCatalog};
use nara_scene::authoring::prefab::PrefabError;
use thiserror::Error;

use self::assets::Cooker;
use self::freshness::{CookInputs, CookReceipt};
use nara_manifest::{
    BitmaskLabelError, DeliveryAsset, ManifestError, ProjectDelivery, ProjectManifest,
    ResolvedExportProfile, TargetProfileId,
};

use crate::{
    baked_scene::{BakeDependencies, DeliveryScene, SceneFreshness, StaleBakedScene},
    cargo::{
        BuildError, BuildEvent, BuildRequest, LockfilePolicy, build_interruptible_in_profile,
        cargo_executable, rustc_version, workspace_metadata,
    },
    process::ProjectTrust,
    project::{AuthoringSession, CargoPackage, ProjectCheckError, read_manifest_config},
    schema::{
        SCHEMA_BINARY, SCHEMA_CACHE_PATH, SchemaCacheError, produce_schema, read_at,
        read_schema_cache, scene_schemas,
    },
};

#[cfg(feature = "3d")]
use nara_pbr_shader::{PSO_MANIFEST, PSO_MANIFEST_COOKED};
// Reserve the 3D artifact names across profiles for publication and recovery.
#[cfg(not(feature = "3d"))]
const PSO_MANIFEST: &str = "pso_manifest.json";
#[cfg(not(feature = "3d"))]
const PSO_MANIFEST_COOKED: &str = "pso_manifest.npso";

pub fn open_project_archive(project: &Path) -> std::io::Result<std::fs::File> {
    with_cook_snapshot(project, |state| state.open_file(GAME_ARCHIVE))
}

pub fn open_project_archive_interruptible(
    project: &Path,
    stop: impl FnMut() -> bool,
) -> io::Result<std::fs::File> {
    segments::read_snapshot(project, stop, |state| state.open_file(GAME_ARCHIVE))
}

/// Verifies the complete Cook receipt and returns the same open archive for product reads.
pub fn verify_bake_archive(
    project: &Path,
    asset_root: &Path,
) -> Result<NpakArchive, DeliveryError> {
    verify_bake_archive_interruptible(project, asset_root, || false)
}

pub fn verify_bake_archive_interruptible(
    project: &Path,
    asset_root: &Path,
    mut stop: impl FnMut() -> bool,
) -> Result<NpakArchive, DeliveryError> {
    let verified = open_bake_archive(project, asset_root, &mut stop)?;
    verified
        .receipt
        .verify_inputs(project, &verified.archive)
        .map_err(DeliveryError::RecookRequired)?;
    check_stop(&mut stop)?;
    Ok(verified.archive)
}

/// Returns the current delivery archive, its verified size and its receipt's BLAKE3 digest.
/// A project that has yet to publish a Cook generation returns `None`.
pub fn verify_delivery_archive_interruptible(
    project: &Path,
    asset_root: &Path,
    mut stop: impl FnMut() -> bool,
) -> Result<Option<(NpakArchive, u64, String)>, DeliveryError> {
    let Some(verified) = open_receipted_archive(project, asset_root, &mut stop)? else {
        return Ok(None);
    };
    verified
        .receipt
        .verify_delivery(project, &verified.archive)
        .map_err(DeliveryError::RecookRequired)?;
    check_stop(&mut stop)?;
    Ok(Some((
        verified.archive,
        verified.size_bytes,
        verified.blake3,
    )))
}

/// A byte-verified archive and the import observations from the same Cook generation.
pub struct BakeArchive {
    archive: NpakArchive,
    receipt: CookReceipt,
    size_bytes: u64,
    blake3: String,
}

impl BakeArchive {
    pub fn archive(&self) -> &NpakArchive {
        &self.archive
    }

    /// Verifies and records the inputs of a source whose products were used by the bake.
    pub fn record_dependencies(
        &self,
        index: &crate::source::Inspection,
        id: AssetId,
        bake: &mut BakeDependencies,
    ) -> Result<(), DeliveryError> {
        self.receipt
            .record_bake_dependencies(index, id, &self.archive, bake)
            .map_err(DeliveryError::RecookRequired)
    }
}

pub fn open_bake_archive(
    project: &Path,
    asset_root: &Path,
    mut stop: impl FnMut() -> bool,
) -> Result<BakeArchive, DeliveryError> {
    open_receipted_archive(project, asset_root, &mut stop)?.ok_or_else(|| {
        DeliveryError::RecookRequired(io::Error::new(io::ErrorKind::NotFound, "no Cook archive"))
    })
}

fn open_receipted_archive(
    project: &Path,
    asset_root: &Path,
    stop: &mut impl FnMut() -> bool,
) -> Result<Option<BakeArchive>, DeliveryError> {
    let (receipt, archive) = match segments::read_snapshot(project, &mut *stop, freshness::open) {
        Ok(files) => files,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) if error.kind() == io::ErrorKind::Interrupted => {
            return Err(DeliveryError::Interrupted);
        }
        Err(error) => return Err(DeliveryError::RecookRequired(error)),
    };
    check_stop(stop)?;
    let (file, receipt, size_bytes, blake3) =
        freshness::verify(project, asset_root, receipt, archive)
            .map_err(DeliveryError::RecookRequired)?;
    check_stop(stop)?;
    let archive = NpakArchive::from_file(file)?;
    #[cfg(not(feature = "gameplay"))]
    if archive
        .entries()
        .iter()
        .any(|entry| entry.kind == nara_asset::NpakEntryKind::Gameplay)
    {
        return Err(DeliveryError::RecookRequired(io::Error::new(
            io::ErrorKind::InvalidData,
            "Gameplay catalogs require the gameplay Cook feature",
        )));
    }
    Ok(Some(BakeArchive {
        archive,
        receipt,
        size_bytes,
        blake3,
    }))
}

/// Explicit options controlling Cook payload limits, cache usage, and L2 Shared DDC.
#[derive(Debug, Clone)]
pub struct CookOptions {
    pub limits: CookPackLimits,
    pub shared_ddc: Option<SharedDdcConfig>,
    pub use_import_cache: bool,
}

impl Default for CookOptions {
    fn default() -> Self {
        Self {
            limits: CookPackLimits::default(),
            shared_ddc: None,
            use_import_cache: true,
        }
    }
}

impl CookOptions {
    /// Configures an explicit L2 Shared DDC for this Cook invocation.
    #[must_use]
    pub fn with_shared_ddc(mut self, config: SharedDdcConfig) -> Self {
        self.shared_ddc = Some(config);
        self
    }

    /// Configures an optional L2 Shared DDC for this Cook invocation.
    #[must_use]
    pub fn with_optional_shared_ddc(mut self, config: Option<SharedDdcConfig>) -> Self {
        self.shared_ddc = config;
        self
    }

    /// Configures L2 Shared DDC from environment variables (`SharedDdcConfig::from_env()`).
    #[must_use]
    pub fn with_env_shared_ddc(mut self) -> Self {
        self.shared_ddc = SharedDdcConfig::from_env();
        self
    }

    /// Overrides Cook pack payload limits.
    #[must_use]
    pub fn with_limits(mut self, limits: CookPackLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Disables reading from or writing to the L1/L2 import cache when `true`.
    #[must_use]
    pub fn with_bypass_cache(mut self, bypass: bool) -> Self {
        self.use_import_cache = !bypass;
        self
    }
}

#[derive(Clone)]
struct CookPolicy {
    limits: CookPackLimits,
    trust: ProjectTrust,
    lockfile: LockfilePolicy,
    use_import_cache: bool,
    shared_ddc: Option<SharedDdcConfig>,
    schema_publication: SchemaPublication,
}

#[derive(Clone, Copy)]
enum SchemaPublication {
    None,
    Delivery,
    DeliveryAndAuthoring,
}

impl From<ProjectTrust> for CookPolicy {
    fn from(trust: ProjectTrust) -> Self {
        Self {
            trust,
            limits: CookPackLimits::default(),
            lockfile: LockfilePolicy::Unlocked,
            use_import_cache: true,
            shared_ddc: None,
            schema_publication: SchemaPublication::DeliveryAndAuthoring,
        }
    }
}

/// The platform for a standalone game export.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ExportTarget {
    #[default]
    Host,
    #[cfg(feature = "web-export")]
    Web,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ExportOptions {
    /// None lets the selected preset supply the platform.
    pub target: Option<ExportTarget>,
    pub preset: Option<String>,
    /// Reimport every source without reading or updating the incremental import cache.
    pub force: bool,
    pub lockfile: LockfilePolicy,
}

impl ExportTarget {
    /// Platform key passed to importers and used for delivery caches.
    #[must_use]
    pub fn platform(self) -> String {
        match self {
            Self::Host => assets::host_platform(),
            #[cfg(feature = "web-export")]
            Self::Web => web::TARGET.to_owned(),
        }
    }

    fn id(self) -> TargetProfileId {
        TargetProfileId::new(match self {
            Self::Host => "host",
            #[cfg(feature = "web-export")]
            Self::Web => "web",
        })
        .expect("static target slug")
    }
}

pub(crate) struct ExportPlan {
    pub(crate) profile: ResolvedExportProfile,
    target: ExportTarget,
    import_target: String,
}

impl ExportPlan {
    pub(crate) fn resolve(
        delivery: &ProjectDelivery,
        preset: Option<&str>,
        explicit: Option<ExportTarget>,
    ) -> Result<Self, DeliveryError> {
        let profile = delivery.resolve_export_profile(preset, explicit.map(ExportTarget::id))?;
        let target = match profile.target.as_str() {
            "host" => ExportTarget::Host,
            #[cfg(feature = "web-export")]
            "web" => ExportTarget::Web,
            other => return Err(ManifestError::UnsupportedTarget(other.into()).into()),
        };
        let mut import_target = target.platform();
        // The importer protocol and cache share this key. Preserve plain platform
        // keys for base exports. JSON escaping keeps arbitrary tag lists distinct.
        if !profile.feature_tags.is_empty()
            || profile.texture_profile.is_some()
            || profile.audio_profile.is_some()
        {
            import_target.push('#');
            let settings = serde_json::json!({
                "audio_profile": profile.audio_profile,
                "feature_tags": profile.feature_tags,
                "texture_profile": profile.texture_profile,
            });
            import_target.push_str(&settings.to_string());
            if import_target.len() > 256 {
                return Err(DeliveryError::ImportTargetLimit);
            }
        }
        Ok(Self {
            profile,
            target,
            import_target,
        })
    }

    fn limits(&self, mut limits: CookPackLimits) -> CookPackLimits {
        if self.profile.target.as_str() == "web"
            && let Some(mib) = self.profile.max_segment_mib
        {
            limits.max_pack_bytes = limits.max_pack_bytes.min((mib as usize) << 20);
        }
        limits
    }
}

#[derive(Debug)]
pub struct DeliveryReport {
    /// The manifest selection used by both schema discovery and the game build.
    pub export_profile: Option<ResolvedExportProfile>,
    /// Primary asset entry point. Cook and host export report `game.npak`. Web export reports `assets.manifest`.
    pub archive: PathBuf,
    /// JSON description of logical render pipelines for the delivered products.
    pub pso_manifest: Option<PathBuf>,
    /// Cooked logical render pipelines for runtime prewarming.
    pub pso_manifest_cooked: Option<PathBuf>,
    /// Segmented asset artifacts, present for Cook and Web export.
    pub segmented: Option<SegmentedDeliveryReport>,
    /// The native executable for a host export or `game_bg.wasm` for a web export.
    pub executable: Option<PathBuf>,
    /// Transfer sizes and precompressed variants of the web executable.
    pub web_wasm: Option<WebWasmReport>,
    /// Cargo inputs observed during export.
    pub build: Option<ExportBuildReport>,
    /// Size of the desktop archive, or the combined manifest and packs for a Web export.
    pub bytes: u64,
    pub assets: usize,
    pub cache_hits: usize,
    pub cache_misses: usize,
    pub delivery_scenes: Vec<DeliveryScene>,
    pub diagnostics: Vec<crate::diagnostics::Diagnostic>,
}

#[derive(Debug, serde::Serialize)]
pub struct ExportBuildReport {
    pub toolchain: String,
    pub lockfile_policy: LockfilePolicy,
    pub lockfile_blake3: String,
    pub features: Vec<String>,
}

#[derive(Debug)]
pub struct SegmentedDeliveryReport {
    pub manifest: PathBuf,
    pub packs: PathBuf,
    pub bytes: u64,
}

#[derive(Debug, serde::Serialize)]
pub struct WebWasmReport {
    pub bytes: u64,
    pub optimized: bool,
    pub wasm_opt_version: Option<String>,
    pub brotli: PrecompressedWasm,
    pub gzip: PrecompressedWasm,
}

/// A precompressed representation of `game_bg.wasm`. Static hosts negotiate `br`, `gzip`, or
/// identity for the Wasm URL and return `Vary: Accept-Encoding` and `Content-Type: application/wasm`.
#[derive(Debug, serde::Serialize)]
pub struct PrecompressedWasm {
    pub path: PathBuf,
    pub bytes: u64,
}

#[derive(Debug, Error)]
pub enum DeliveryError {
    #[error(transparent)]
    ExportProfile(#[from] ManifestError),
    #[error("export profile exceeds the importer target limit of 256 bytes")]
    ImportTargetLimit,
    #[error(transparent)]
    AssetBuildManifest(#[from] AssetBuildManifestError),
    #[cfg(feature = "3d")]
    #[error(transparent)]
    PsoManifest(#[from] PsoManifestError),
    #[error("declare the stable entry scene IDs in [delivery] in nara.toml")]
    MissingDeliveryProfile,
    #[error(
        "the {id} asset at {path} has no matching Schema for '{component}' version {version}. Verify that `nara_schema` registers the component for this delivery profile and rerun Cook or Export with `--trusted`"
    )]
    MissingComponentSchema {
        id: AssetId,
        path: String,
        component: String,
        version: u32,
    },
    #[error(
        "could not cook asset {id} at {path}: {source}. Verify that nara_schema registers '{component}' and rerun Cook or Export with --trusted"
    )]
    MissingPrefabSchema {
        id: AssetId,
        path: String,
        component: String,
        #[source]
        source: Box<PrefabError>,
    },
    #[error("building a standalone game requires a trusted project")]
    UntrustedProject,
    #[error("delivery was interrupted")]
    Interrupted,
    #[error("export was interrupted")]
    ExportInterrupted,
    #[error("the export directory already exists: {}", .0.display())]
    DestinationExists(PathBuf),
    #[error(
        "Web BOOT needs {bytes} resident bytes, exceeding the {limit}-byte budget by {excess} bytes. Largest products: {largest}. Move nonessential assets out of BOOT or reduce their cooked sizes"
    )]
    WebBootBudget {
        bytes: u64,
        limit: u64,
        excess: u64,
        largest: String,
    },
    #[error(
        "the exported game must have a filename distinct from {GAME_ARCHIVE}, {PSO_MANIFEST}, and {PSO_MANIFEST_COOKED}"
    )]
    InvalidExecutableName,
    #[error(
        "the active Rust toolchain is missing {target}. Run `rustup target add {target}` in the project directory",
        target = "wasm32-unknown-unknown"
    )]
    MissingWebTarget,
    #[error(
        "expected one wasm-bindgen version in the selected game's web dependencies, found {found}"
    )]
    WasmBindgenDependency { found: String },
    #[error(
        "wasm-bindgen was not found on PATH. Run `cargo install --locked wasm-bindgen-cli --version {required}`"
    )]
    MissingWasmBindgen { required: String },
    #[error(
        "the game uses wasm-bindgen {required}, but the CLI reports {installed:?}. Run `cargo install --locked wasm-bindgen-cli --version {required} --force` or put a matching CLI on PATH"
    )]
    WasmBindgenVersion { required: String, installed: String },
    #[error("could not run {tool} for web export: {source}")]
    WebToolIo {
        tool: &'static str,
        #[source]
        source: io::Error,
    },
    #[error("{tool} failed during web export ({status}). See its diagnostics")]
    WebToolFailed {
        tool: &'static str,
        status: ExitStatus,
    },
    #[error("Cargo did not report a .wasm artifact for web export: {}", .0.display())]
    InvalidWasmArtifact(PathBuf),
    #[error("wasm-bindgen did not produce a nonempty file at {}", .0.display())]
    IncompleteWebBundle(PathBuf),
    #[error("Web startup requires {entry} in {}", .path.display())]
    MissingWebEntryPoint { path: PathBuf, entry: &'static str },
    #[error("invalid WebAssembly bundle {}: {message}", .path.display())]
    InvalidWebBundle { path: PathBuf, message: String },
    #[error("locked export requires {}. Generate and commit Cargo.lock, or pass --unlocked", .0.display())]
    MissingLockfile(PathBuf),
    #[error("Cargo.lock changed during locked export: {}", .0.display())]
    LockfileChanged(PathBuf),
    #[error("could not stage web_static_dir entry '{}': {source}", path.display())]
    WebStatic {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("could not stage extra_files entry '{}': {source}", path.display())]
    ExtraFile {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("web_boot_module requires [delivery].web_static_dir to supply the module file")]
    WebBootRequiresStaticDir,
    #[error(
        "web_boot_module {0:?} was not found in the web_static_dir contents. Check the path and letter casing"
    )]
    MissingWebBootModule(String),
    #[error(transparent)]
    Project(#[from] ProjectCheckError),
    #[error(transparent)]
    Build(#[from] BuildError),
    #[error(transparent)]
    SchemaCache(#[from] SchemaCacheError),
    #[error(transparent)]
    Schema(#[from] ComponentCodecError),
    #[error(transparent)]
    Catalog(#[from] ComponentRegistryError),
    #[error(transparent)]
    BitmaskLabels(#[from] BitmaskLabelError),
    #[error(transparent)]
    AssetScan(#[from] AssetScanError),
    #[error("asset {0} is not in the project asset database")]
    MissingAsset(AssetId),
    #[error("{}", StaleBakedScene { id: *id, authored_scene_path, first_changed_dependency, reason })]
    StaleBakedScene {
        id: AssetId,
        authored_scene_path: String,
        first_changed_dependency: String,
        reason: String,
        delivery_scenes: Vec<DeliveryScene>,
    },
    #[error("{source}. Delivery dependency chain: {}", dependency_chain(.chain))]
    Dependency {
        chain: Vec<AssetProductRef>,
        #[source]
        source: Box<DeliveryError>,
    },
    #[error(
        "missing product {reference}{source_asset}{requested_by}. Check the source and update any stale product reference",
        source_asset = .source_path.as_ref().map(|path| format!(" from '{path}'")).unwrap_or_default(),
        requested_by = product_owner(*.owner, .owner_path.as_deref()),
    )]
    MissingProduct {
        reference: AssetProductRef,
        source_path: Option<String>,
        owner: Option<AssetProductRef>,
        owner_path: Option<String>,
    },
    #[error("expected {expected} for asset {id} at {path}, found {importer}")]
    AssetImporter {
        id: AssetId,
        path: String,
        expected: &'static str,
        importer: String,
    },
    #[error("product {owner} expects {reference} to have kind {expected:?}, found {actual:?}")]
    WrongProductKind {
        owner: AssetProductRef,
        reference: AssetProductRef,
        expected: nara_asset::NpakEntryKind,
        actual: nara_asset::NpakEntryKind,
    },
    #[error("could not cook asset {id} at {path}: {message}")]
    Asset {
        id: AssetId,
        path: String,
        message: String,
    },
    #[error("could not access asset {id} at {path}: {source}")]
    AssetIo {
        id: AssetId,
        path: String,
        source: io::Error,
    },
    #[error("could not import asset {id} at {path}: {source}")]
    AssetImport {
        id: AssetId,
        path: String,
        source: Box<ImportError>,
    },
    #[error(transparent)]
    Prefab(Box<PrefabError>),
    #[error(transparent)]
    Archive(#[from] NpakError),
    #[error(
        "recook required for .nara/derived/cook/game.npak ({0}). Run `nara build cook` with the project's importers"
    )]
    RecookRequired(#[source] io::Error),
    #[error(transparent)]
    Import(#[from] ImportError),
    #[error(transparent)]
    Io(#[from] io::Error),
}

fn product_owner(owner: Option<AssetProductRef>, path: Option<&str>) -> String {
    match (owner, path) {
        (Some(owner), Some(path)) => format!(", referenced by '{path}' ({owner})"),
        (Some(owner), None) => format!(", referenced by {owner}"),
        (None, _) => String::new(),
    }
}

pub(crate) fn dependency_chain(chain: &[AssetProductRef]) -> String {
    chain
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(" -> ")
}

impl From<PrefabError> for DeliveryError {
    fn from(error: PrefabError) -> Self {
        Self::Prefab(Box::new(error))
    }
}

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
    kind.default_max_product_bytes()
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
    Ok(STOCK.get_or_init(|| registry))
}

pub(crate) fn inspect_delivery_closure(
    index: &crate::source::Inspection,
    profile: Option<&ProjectDelivery>,
    additional: &[crate::source::IndexedAsset<'_>],
    catalog: &ComponentSchemaCatalog,
    diagnostics: &mut Vec<crate::diagnostics::Diagnostic>,
    (mode, stop): (crate::source::InspectionMode, &mut impl FnMut() -> bool),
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
    // These stock geometry, material, and image adapters ignore ImportContext::target().
    matches!(
        importer.id(),
        nara_asset::MODEL_IMPORTER
            | nara_asset::MATERIAL_3D_IMPORTER
            | nara_asset::IMAGE_IMPORTER
            | nara_asset::HDR_IMAGE_IMPORTER
    ) && stock_importers()
        .ok()
        .and_then(|registry| registry.get(importer.id()))
        .is_some_and(|stock| std::ptr::addr_eq(stock, importer))
}

impl DeliveryError {
    /// Returns the underlying error when a delivery dependency adds its path to the failure.
    pub fn root_error(&self) -> &Self {
        match self {
            Self::Dependency { source, .. } => source.root_error(),
            error => error,
        }
    }

    fn check_baked_scenes(delivery_scenes: &[DeliveryScene]) -> Result<(), Self> {
        delivery_scenes
            .iter()
            .find_map(|scene| Self::stale_baked_scene(scene, delivery_scenes))
            .map_or(Ok(()), Err)
    }

    fn stale_baked_scene(scene: &DeliveryScene, delivery_scenes: &[DeliveryScene]) -> Option<Self> {
        let SceneFreshness::Stale {
            first_changed_dependency,
            reason,
        } = &scene.freshness
        else {
            return None;
        };
        Some(Self::StaleBakedScene {
            id: scene.entry_uuid,
            authored_scene_path: scene.authored_scene_path.clone(),
            first_changed_dependency: first_changed_dependency.clone(),
            reason: reason.clone(),
            delivery_scenes: delivery_scenes.to_vec(),
        })
    }

    #[must_use]
    pub fn is_interrupted(&self) -> bool {
        matches!(
            self,
            Self::Interrupted
                | Self::ExportInterrupted
                | Self::Build(BuildError::Interrupted)
                | Self::SchemaCache(
                    SchemaCacheError::Interrupted
                        | SchemaCacheError::Build(BuildError::Interrupted)
                )
        )
    }
}

/// Bakes entry scenes and dependencies into `.nara/derived/cook/game.npak`,
/// `.nara/derived/cook/assets.manifest`, packs, `.nara/derived/cook/pso_manifest.json`, and
/// `.nara/derived/cook/pso_manifest.npso`.
/// Cook reads existing sidecars and writes derived project state. Trusted Cook may also
/// build and run the project's Schema exporter.
pub fn cook_project(
    project: &Path,
    trust: ProjectTrust,
    stop: impl FnMut() -> bool,
    emit: impl FnMut(BuildEvent),
) -> Result<DeliveryReport, DeliveryError> {
    cook_project_with_importers(project, trust, default_importers()?, stop, emit)
}

/// Bakes the project with explicit aggregate and per-segment payload budgets.
pub fn cook_project_with_limits(
    project: &Path,
    trust: ProjectTrust,
    limits: CookPackLimits,
    stop: impl FnMut() -> bool,
    emit: impl FnMut(BuildEvent),
) -> Result<DeliveryReport, DeliveryError> {
    cook_with_policy(
        project,
        CookPolicy {
            limits,
            ..trust.into()
        },
        default_importers()?.into(),
        stop,
        emit,
    )
    .map(|(report, _)| report)
}

/// Bakes a project with the supplied stock and project-specific source importers.
pub fn cook_project_with_importers(
    project: &Path,
    trust: ProjectTrust,
    importers: impl Into<DeliveryImporters>,
    stop: impl FnMut() -> bool,
    emit: impl FnMut(BuildEvent),
) -> Result<DeliveryReport, DeliveryError> {
    cook_with_policy(project, trust.into(), importers.into(), stop, emit).map(|(report, _)| report)
}

/// Bakes a project with explicit [`CookOptions`] (including optional L2 Shared DDC) and importers.
pub fn cook_project_with_options(
    project: &Path,
    trust: ProjectTrust,
    options: CookOptions,
    importers: impl Into<DeliveryImporters>,
    stop: impl FnMut() -> bool,
    emit: impl FnMut(BuildEvent),
) -> Result<DeliveryReport, DeliveryError> {
    cook_project_with_cache_stats(project, trust, options, importers, stop, emit)
        .map(|(report, _)| report)
}

/// Like [`cook_project_with_options`], also returning L1/L2 [`ImportCacheStats`] telemetry.
pub fn cook_project_with_cache_stats(
    project: &Path,
    trust: ProjectTrust,
    options: CookOptions,
    importers: impl Into<DeliveryImporters>,
    stop: impl FnMut() -> bool,
    emit: impl FnMut(BuildEvent),
) -> Result<(DeliveryReport, ImportCacheStats), DeliveryError> {
    cook_with_policy(
        project,
        CookPolicy {
            limits: options.limits,
            use_import_cache: options.use_import_cache,
            shared_ddc: options.shared_ddc,
            ..trust.into()
        },
        importers.into(),
        stop,
        emit,
    )
}

/// Builds one capture archive without publishing delivery products or caches.
pub fn cook_capture_archive(
    project: &Path,
    mut manifest: ProjectManifest,
    scene: AssetId,
    trust: ProjectTrust,
    mut stop: impl FnMut() -> bool,
    mut emit: impl FnMut(BuildEvent),
) -> Result<(tempfile::TempPath, Vec<crate::diagnostics::Diagnostic>), DeliveryError> {
    let project = project.canonicalize()?;
    let profile = manifest
        .delivery
        .get_or_insert_with(ProjectDelivery::default);
    profile.scenes = vec![DeliveryAsset::Id(scene)];
    let session = AuthoringSession::with_policy(&project, manifest, default_importers()?, trust)?;
    let manifest = session.manifest();
    let mut cooker = prepare(
        &session,
        None,
        CookPolicy {
            trust,
            limits: CookPackLimits::default(),
            lockfile: LockfilePolicy::Unlocked,
            use_import_cache: false,
            shared_ddc: None,
            schema_publication: SchemaPublication::None,
        },
        &mut stop,
        &mut emit,
    )?;
    let profile = manifest
        .delivery
        .as_ref()
        .ok_or(DeliveryError::MissingDeliveryProfile)?;
    let roots = cooker.resolve_roots(profile, &mut stop)?;
    let pack = cooker.build_pack(&roots.scenes, &roots.assets, &mut stop)?;
    check_stop(&mut stop)?;
    let archive = tempfile::Builder::new()
        .prefix("nara-shot-")
        .suffix(".npak")
        .tempfile()?;
    write_archive(
        &pack,
        Some(AssetProductRef::primary(scene)),
        &[],
        archive.as_file(),
        assets::ArchiveKind::Standalone,
    )?;
    Ok((archive.into_temp_path(), cooker.scene_diagnostics()))
}

fn cook_with_policy(
    project: &Path,
    policy: CookPolicy,
    importers: DeliveryImporters,
    mut stop: impl FnMut() -> bool,
    mut emit: impl FnMut(BuildEvent),
) -> Result<(DeliveryReport, ImportCacheStats), DeliveryError> {
    let project = project.canonicalize()?;
    check_stop(&mut stop)?;
    let session = AuthoringSession::with_policy(
        &project,
        read_manifest_config(&project)?,
        importers.importers,
        policy.trust,
    )?;
    let manifest = session.manifest();
    let profile = manifest
        .delivery
        .as_ref()
        .ok_or(DeliveryError::MissingDeliveryProfile)?;
    let mut cooker = prepare(&session, None, policy, &mut stop, &mut emit)?;
    cooker.contracts = importers.contracts;
    let roots = cooker.resolve_roots(profile, &mut stop)?;
    let mut inputs = CookInputs::default();
    let pack = cooker.build_pack_with_inputs(
        &roots.scenes,
        &roots.assets,
        Some(&mut inputs),
        &mut stop,
    )?;
    let state = ProjectWorkspaceLayout::new(&project).cook_dir();
    let archive = project_archive(&project);
    let (packs, bytes) = segments::cook(
        &pack,
        &roots.scenes,
        &roots.boot_assets,
        &project,
        CookReceipt::new(
            &manifest.paths.assets,
            Some(profile),
            cooker.catalog_fingerprint(),
            cooker.external_importer_fingerprints(),
            inputs,
        )?,
        &mut stop,
    )?;
    let cache_stats = cooker.cache_stats();
    let mut report = cooker.report(archive, None, bytes, pack.len());
    report.segmented = Some(packs.report(&state));
    Ok((report, cache_stats))
}

/// Builds and publishes a release for the host or for a static WebGPU site.
/// Both targets use the same Cook pipeline. The destination must not exist.
pub fn export_project_for_target(
    project: &Path,
    output: &Path,
    options: ExportOptions,
    trust: ProjectTrust,
    stop: impl FnMut() -> bool,
    emit: impl FnMut(BuildEvent),
) -> Result<DeliveryReport, DeliveryError> {
    export_project_for_target_with_importers(
        project,
        output,
        options,
        trust,
        default_importers()?,
        stop,
        emit,
    )
}

/// Exports a host executable or static WebGPU site using the supplied source importers.
pub fn export_project_for_target_with_importers(
    project: &Path,
    output: &Path,
    options: ExportOptions,
    trust: ProjectTrust,
    importers: impl Into<DeliveryImporters>,
    stop: impl FnMut() -> bool,
    emit: impl FnMut(BuildEvent),
) -> Result<DeliveryReport, DeliveryError> {
    export_with_policy(
        project,
        output,
        options,
        trust.into(),
        importers.into(),
        stop,
        emit,
    )
}

/// Exports with explicit project and delivery pack limits.
pub fn export_project_for_target_with_limits(
    project: &Path,
    output: &Path,
    options: ExportOptions,
    trust: ProjectTrust,
    limits: CookPackLimits,
    stop: impl FnMut() -> bool,
    emit: impl FnMut(BuildEvent),
) -> Result<DeliveryReport, DeliveryError> {
    export_with_policy(
        project,
        output,
        options,
        CookPolicy {
            limits,
            ..trust.into()
        },
        default_importers()?.into(),
        stop,
        emit,
    )
}

/// Exports a host executable or static WebGPU site with explicit optional L2 Shared DDC.
#[allow(clippy::too_many_arguments)]
pub fn export_project_with_shared_ddc(
    project: &Path,
    output: &Path,
    options: ExportOptions,
    shared_ddc: Option<SharedDdcConfig>,
    trust: ProjectTrust,
    importers: impl Into<DeliveryImporters>,
    stop: impl FnMut() -> bool,
    emit: impl FnMut(BuildEvent),
) -> Result<DeliveryReport, DeliveryError> {
    export_with_policy(
        project,
        output,
        options,
        CookPolicy {
            shared_ddc,
            ..trust.into()
        },
        importers.into(),
        stop,
        emit,
    )
}

fn export_with_policy(
    project: &Path,
    output: &Path,
    options: ExportOptions,
    policy: CookPolicy,
    importers: DeliveryImporters,
    mut stop: impl FnMut() -> bool,
    mut emit: impl FnMut(BuildEvent),
) -> Result<DeliveryReport, DeliveryError> {
    let trust = policy.trust;
    let ExportOptions {
        preset,
        target: explicit,
        force,
        lockfile,
    } = options;
    if trust != ProjectTrust::Trusted {
        return Err(DeliveryError::UntrustedProject);
    }
    let output = path::absolute(output)?;
    let invalid_destination = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected an export directory name",
        )
    };
    let name = output.file_name().ok_or_else(invalid_destination)?;
    let parent = output.parent().ok_or_else(invalid_destination)?;
    ensure_new_destination(&output)?;
    let parent = nara_core::fs::CanonicalPath::resolve_existing(parent)?;
    let output = parent.join_portable(name);
    let project = project.canonicalize()?;
    check_export_stop(&mut stop)?;
    let config = read_manifest_config(&project)?;
    let plan = ExportPlan::resolve(
        config
            .delivery
            .as_ref()
            .ok_or(DeliveryError::MissingDeliveryProfile)?,
        preset.as_deref(),
        explicit,
    )?;
    let session = AuthoringSession::with_policy(&project, config, importers.importers, trust)?;
    let manifest = session.manifest();
    let profile = manifest
        .delivery
        .as_ref()
        .ok_or(DeliveryError::MissingDeliveryProfile)?;
    let target = plan.target;
    let package = CargoPackage::read(&project)?;
    let binary = package.default_binary();
    let features = build_features(&package, binary, &plan.profile.features);
    let request = BuildRequest {
        features: &features,
        lockfile,
        release: true,
        no_default_features: true,
        #[cfg(feature = "web-export")]
        target: (target == ExportTarget::Web).then_some(web::TARGET),
        ..BuildRequest::new(&project, package.name(), binary)
    };
    let temporary = crate::process::private_tempdir_in(&parent, ".nara-export-")?;
    #[cfg(feature = "web-export")]
    if target == ExportTarget::Web {
        let title = manifest
            .window
            .as_ref()
            .and_then(|window| window.title.as_deref())
            .unwrap_or(&manifest.project.name);
        web::stage_page(&project, temporary.path(), profile, title, &mut stop)?;
    }
    let cargo = cargo_executable().map_err(BuildError::Io)?;
    let package_manifest = request.canonical_manifest(&project)?;
    let workspace = workspace_metadata(
        &project,
        &package_manifest,
        &cargo,
        lockfile,
        &mut stop,
        &mut emit,
    )?;
    let lockfile_path = workspace.workspace_root.join("Cargo.lock");
    let locked_hash = (lockfile == LockfilePolicy::Locked)
        .then(|| lockfile_hash(&lockfile_path))
        .transpose()?;
    let toolchain = rustc_version(&project, &mut stop, &mut emit)?;
    #[cfg(feature = "web-export")]
    let bindgen = (target == ExportTarget::Web)
        .then(|| web::preflight(&request, &mut stop, &mut emit))
        .transpose()?;
    let mut cooker = prepare(
        &session,
        Some(&plan),
        CookPolicy {
            lockfile,
            use_import_cache: !force,
            schema_publication: SchemaPublication::Delivery,
            ..policy
        },
        &mut stop,
        &mut emit,
    )?;
    cooker.contracts = importers.contracts;
    let roots = cooker.resolve_roots(profile, &mut stop)?;
    let pack = cooker.build_pack(&roots.scenes, &roots.assets, &mut stop)?;
    #[cfg(feature = "web-export")]
    let web_packs = if target == ExportTarget::Web {
        Some(segments::export_web(
            &pack,
            &roots.scenes,
            &roots.boot_assets,
            temporary.path(),
            &mut stop,
        )?)
    } else {
        None
    };
    let artifacts = tempfile::tempdir_in(&parent)?;
    let request = BuildRequest {
        artifact_directory: Some(artifacts.path()),
        ..request
    };
    let (executable_name, web_wasm, active_features) = match target {
        ExportTarget::Host => {
            let artifact =
                build_interruptible_in_profile(&request, None, &[], trust, &mut stop, &mut emit)?;
            let executable = artifact.executable;
            let name = executable
                .file_name()
                .filter(|name| {
                    [GAME_ARCHIVE, PSO_MANIFEST, PSO_MANIFEST_COOKED]
                        .into_iter()
                        .all(|reserved| {
                            !name
                                .as_encoded_bytes()
                                .eq_ignore_ascii_case(reserved.as_bytes())
                        })
                })
                .ok_or(DeliveryError::InvalidExecutableName)?;
            let staged = temporary.path().join(name);
            fs::copy(&executable, &staged)?;
            nara_core::vfs::sync_file_path(&staged)?;
            static_files::stage_extra_files(
                &project,
                temporary.path(),
                &profile.extra_files,
                name,
                &mut stop,
            )?;
            (name.to_owned(), None, artifact.features)
        }
        #[cfg(feature = "web-export")]
        ExportTarget::Web => {
            let (wasm, features) = web::stage(
                &request,
                temporary.path(),
                &bindgen.expect("preflight for web export"),
                &workspace.workspace_root,
                trust,
                &mut stop,
                &mut emit,
            )?;
            (web::GAME_WASM.into(), Some(wasm.report(&output)), features)
        }
    };
    let lockfile_blake3 = lockfile_hash(&lockfile_path)?;
    if locked_hash.is_some_and(|expected| expected != lockfile_blake3) {
        return Err(DeliveryError::LockfileChanged(lockfile_path));
    }
    let (asset_file, bytes, segmented) = match target {
        ExportTarget::Host => {
            let archive = fs::File::create_new(temporary.path().join(GAME_ARCHIVE))?;
            for (name, bytes) in pack.pso_files() {
                let mut file = fs::File::create_new(temporary.path().join(name))?;
                file.write_all(bytes)?;
                file.sync_all()?;
            }
            let boot = segments::boot_products(&pack, &roots.boot_assets);
            let entry = segments::entry_scene(&roots.scenes);
            let bytes = write_archive(
                &pack,
                entry,
                &boot,
                &archive,
                assets::ArchiveKind::Standalone,
            )?;
            nara_asset::source::SourceDirectory::open_root(temporary.path())?.sync_entries()?;
            (GAME_ARCHIVE, bytes, None)
        }
        #[cfg(feature = "web-export")]
        ExportTarget::Web => {
            let segmented = web_packs.expect("staged Web packs").report(&output);
            (
                nara_asset::cooked::ASSET_BUILD_MANIFEST,
                segmented.bytes,
                Some(segmented),
            )
        }
    };
    check_export_stop(&mut stop)?;
    #[cfg(feature = "web-export")]
    if target == ExportTarget::Web {
        web::prepare_publication(temporary.path())?;
    }
    publish_export(temporary, &output, &mut stop, || {
        nara_asset::source::SourceDirectory::open_root(&parent)?.sync_entries()
    })?;
    let mut report = cooker.report(
        output.join(asset_file),
        Some(output.join(executable_name)),
        bytes,
        pack.len(),
    );
    report.segmented = segmented;
    report.web_wasm = web_wasm;
    report.build = Some(ExportBuildReport {
        toolchain,
        lockfile_policy: lockfile,
        lockfile_blake3: lockfile_blake3.to_hex().to_string(),
        features: active_features,
    });
    Ok(report)
}

fn lockfile_hash(path: &Path) -> Result<hash::Hash, DeliveryError> {
    match fs::File::open(path) {
        Ok(file) => Ok(hash::Hasher::new().update_reader(file)?.finalize()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            Err(DeliveryError::MissingLockfile(path.to_owned()))
        }
        Err(error) => Err(error.into()),
    }
}

fn prepare(
    session: &AuthoringSession,
    export: Option<&ExportPlan>,
    mut policy: CookPolicy,
    stop: &mut impl FnMut() -> bool,
    emit: &mut impl FnMut(BuildEvent),
) -> Result<Cooker, DeliveryError> {
    let manifest = session.manifest();
    let project = session.project();
    check_stop(stop)?;
    let profile = manifest
        .delivery
        .as_ref()
        .ok_or(DeliveryError::MissingDeliveryProfile)?;
    // Editor Cook and capture always use the local host configuration.
    let (target, features) = if let Some(plan) = export {
        policy.limits = plan.limits(policy.limits);
        (plan.target, &plan.profile.features)
    } else {
        (ExportTarget::Host, &profile.features)
    };
    let project_schemas = if profile_uses_project_schemas(profile) {
        load_schemas(project, features, target, &policy, stop, emit)?
    } else {
        ComponentSchemaCatalog::default()
    };
    if !manifest.bitmasks.is_empty() {
        manifest.validate_bitmasks(&scene_schemas(&project_schemas)?)?;
    }
    Cooker::open(session, export, policy, project_schemas)
}

fn profile_uses_project_schemas(profile: &ProjectDelivery) -> bool {
    !profile.scenes.is_empty() || !profile.assets.is_empty() || !profile.boot_assets.is_empty()
}

fn active_cook_schema_fingerprint(
    project: &Path,
) -> Result<nara_reflect::CatalogFingerprint, DeliveryError> {
    let manifest = read_manifest_config(project)?;
    let mut schemas = ComponentSchemaCatalog::default();
    if let Some(profile) = manifest.delivery.filter(profile_uses_project_schemas) {
        schemas = load_schemas(
            project,
            &profile.features,
            ExportTarget::Host,
            &ProjectTrust::Untrusted.into(),
            &mut || false,
            &mut |_| {},
        )?;
    }
    Ok(ComponentSchemaCatalog::from_components(scene_schemas(&schemas)?)?.fingerprint())
}

fn load_schemas(
    project: &Path,
    selected_features: &[String],
    target: ExportTarget,
    policy: &CookPolicy,
    stop: &mut impl FnMut() -> bool,
    emit: &mut impl FnMut(BuildEvent),
) -> Result<ComponentSchemaCatalog, DeliveryError> {
    let trusted = policy.trust == ProjectTrust::Trusted;
    let fallback = || match target {
        ExportTarget::Host => Ok(read_schema_cache(project)?.unwrap_or_default()),
        #[cfg(feature = "web-export")]
        ExportTarget::Web => Ok(ComponentSchemaCatalog::default()),
    };
    if !trusted && !project.join("Cargo.toml").try_exists()? {
        return fallback();
    }
    let package = CargoPackage::read(project)?;
    let game = package.default_binary();
    let mut features = build_features(&package, game, selected_features);
    features.extend(
        package
            .required_features(SCHEMA_BINARY)
            .iter()
            .map(String::as_str),
    );
    features.sort_unstable();
    features.dedup();
    let cache = || schema_cache_path(target, package.name(), game, &features);
    if trusted && package.has_binary(project, SCHEMA_BINARY) {
        let artifacts = tempfile::tempdir()?;
        // Run nara_schema on the host with the delivery target's features.
        let request = BuildRequest {
            features: &features,
            lockfile: policy.lockfile,
            release: true,
            no_default_features: true,
            artifact_directory: Some(artifacts.path()),
            ..BuildRequest::new(project, package.name(), SCHEMA_BINARY)
        };
        let produced = produce_schema(&request, policy.trust, &mut *stop, emit)?;
        match policy.schema_publication {
            SchemaPublication::None => {}
            SchemaPublication::Delivery => produced.publish(&cache(), stop)?,
            SchemaPublication::DeliveryAndAuthoring => {
                produced.publish(&cache(), &mut *stop)?;
                // Seed authoring schema cache if absent so fresh projects/MCP cook expose schemas,
                // without overwriting an existing dev-feature authoring cache with release-only types.
                if !nara_core::vfs::join_native_path(project, SCHEMA_CACHE_PATH).try_exists()? {
                    produced.publish(SCHEMA_CACHE_PATH, stop)?;
                }
            }
        }
        return Ok(produced.catalog);
    }
    // The release catalog describes this delivery profile even after an authoring refresh.
    if let Some(catalog) = read_at(project, &cache())? {
        return Ok(catalog);
    }
    fallback()
}

fn schema_cache_path(target: ExportTarget, package: &str, game: &str, features: &[&str]) -> String {
    let mut digest = hash::Hasher::new();
    digest.update(b"nara.delivery.schema.release.v1\0");
    let host = assets::host_platform();
    let platform = target.platform();
    for piece in [host.as_str(), platform.as_str(), package, game]
        .into_iter()
        .chain(features.iter().copied().collect::<BTreeSet<_>>())
    {
        digest.update(&(piece.len() as u64).to_le_bytes());
        digest.update(piece.as_bytes());
    }
    ProjectWorkspaceLayout::delivery_schema_rel(&digest.finalize().to_hex())
}

fn build_features<'a>(
    package: &'a CargoPackage,
    binary: &str,
    extra: &'a [String],
) -> Vec<&'a str> {
    let mut features: Vec<_> = package
        .required_features(binary)
        .iter()
        .chain(extra)
        .map(String::as_str)
        .collect();
    features.sort_unstable();
    features.dedup();
    features
}

fn write_archive(
    pack: &assets::Pack,
    entry_scene: Option<AssetProductRef>,
    boot: &[AssetProductRef],
    mut file: &fs::File,
    kind: assets::ArchiveKind,
) -> Result<u64, DeliveryError> {
    pack.write(&mut file, entry_scene, boot, kind)?;
    file.flush()?;
    file.sync_all()?;
    Ok(file.metadata()?.len())
}

fn ensure_new_destination(output: &Path) -> Result<(), DeliveryError> {
    match fs::symlink_metadata(output) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
        Ok(_) => Err(DeliveryError::DestinationExists(output.to_owned())),
    }
}

fn check_stop(stop: &mut dyn FnMut() -> bool) -> Result<(), DeliveryError> {
    if stop() {
        Err(DeliveryError::Interrupted)
    } else {
        Ok(())
    }
}

fn check_export_stop(stop: &mut impl FnMut() -> bool) -> Result<(), DeliveryError> {
    if stop() {
        Err(DeliveryError::ExportInterrupted)
    } else {
        Ok(())
    }
}

fn publish_export(
    temporary: tempfile::TempDir,
    output: &Path,
    stop: &mut impl FnMut() -> bool,
    sync_parent: impl FnOnce() -> io::Result<()>,
) -> Result<(), DeliveryError> {
    check_export_stop(stop)?;
    nara_core::fs::publish_dir_noreplace(temporary.path(), output).map_err(|error| {
        if error.kind() == io::ErrorKind::AlreadyExists || fs::symlink_metadata(output).is_ok() {
            DeliveryError::DestinationExists(output.to_owned())
        } else {
            error.into()
        }
    })?;
    let _ = temporary.keep();
    sync_parent().map_err(|error| {
        io::Error::new(
            error.kind(),
            format!(
                "export already published at '{}', but parent directory sync failed: {error}",
                output.display()
            ),
        )
    })?;
    Ok(())
}

#[test]
fn export_commit_distinguishes_cancellation_from_failed_parent_sync() {
    let root = tempfile::tempdir().unwrap();
    let output = root.path().join("web");
    let stage = || {
        let temp = tempfile::tempdir_in(root.path()).unwrap();
        fs::write(temp.path().join("index.html"), b"complete").unwrap();
        temp
    };
    assert!(matches!(
        publish_export(stage(), &output, &mut || true, || panic!()),
        Err(DeliveryError::ExportInterrupted)
    ));
    assert!(!output.exists());
    let err = publish_export(stage(), &output, &mut || false, || {
        Err(io::Error::other("injected failure"))
    })
    .unwrap_err();
    assert!(err.to_string().contains("already published"));
    assert_eq!(fs::read(output.join("index.html")).unwrap(), b"complete");
}
