use std::{io, path::PathBuf, process::ExitStatus};

use nara_asset::{
    AssetProductRef, AssetScanError, ImportError,
    cooked::{AssetBuildManifestError, NpakError},
};
use nara_core::AssetId;
use nara_manifest::{BitmaskLabelError, ManifestError};
#[cfg(feature = "3d")]
use nara_pbr_shader::PsoManifestError;
use nara_reflect::{ComponentCodecError, ComponentRegistryError};
use nara_scene::authoring::prefab::PrefabError;
use thiserror::Error;

use super::{GAME_ARCHIVE, PSO_MANIFEST, PSO_MANIFEST_COOKED};
use crate::{
    baked_scene::{DeliveryScene, SceneFreshness, StaleBakedScene},
    cargo::BuildError,
    project::ProjectCheckError,
    schema::SchemaCacheError,
};

#[derive(Debug, Error)]
pub enum DeliveryError {
    #[cfg(feature = "web-export")]
    #[error(transparent)]
    WebIntegrity(#[from] super::WebIntegrityError),
    #[error(transparent)]
    FontDelivery(#[from] super::FontDeliveryError),
    #[error(
        "insufficient space at {path}: need {required_bytes} additional bytes, {available_bytes} available"
    )]
    InsufficientSpace {
        path: PathBuf,
        required_bytes: u64,
        available_bytes: u64,
    },
    #[error(transparent)]
    ExportProfile(#[from] ManifestError),
    #[error("image {reference} requires RGBA8, found {actual:?}")]
    RequiresRgba8 {
        reference: AssetProductRef,
        actual: nara_asset::image::ImageFormat,
    },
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
        "recook required for .nara/derived/cook/game.npak ({0}). Run `nara build` with the project's importers"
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

impl DeliveryError {
    /// Returns the underlying error when a delivery dependency adds its path to the failure.
    pub fn root_error(&self) -> &Self {
        match self {
            Self::Dependency { source, .. } => source.root_error(),
            error => error,
        }
    }

    pub(super) fn check_baked_scenes(delivery_scenes: &[DeliveryScene]) -> Result<(), Self> {
        delivery_scenes
            .iter()
            .find_map(|scene| Self::stale_baked_scene(scene, delivery_scenes))
            .map_or(Ok(()), Err)
    }

    pub(super) fn stale_baked_scene(
        scene: &DeliveryScene,
        delivery_scenes: &[DeliveryScene],
    ) -> Option<Self> {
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
