//! Project configuration and source asset resolution used by Cook and authoring tools.

use std::{
    io,
    path::{Path, PathBuf},
};

use nara_asset::{
    AssetId, AssetPathScope, AssetRecord, AssetScanError, AssetSourcePath, ProjectAssetDatabase,
    source::SourceDirectory,
};
use nara_core::{ProjectWorkspaceLayout, vfs::DirAssetSource};
use nara_manifest::{
    DeliveryAsset, ManifestReadError, ProjectDelivery, ProjectManifest, ProjectPaths,
};
use serde::Deserialize;
use thiserror::Error;

pub const GAME_BINARY: &str = "game";
/// Cooked archive placed beside the host executable.
pub const GAME_ARCHIVE: &str = ProjectWorkspaceLayout::GAME_ARCHIVE_FILE;

/// Returns the path to the project's Cook archive (`.nara/derived/cook/game.npak`).
pub fn project_archive(project: &Path) -> PathBuf {
    ProjectWorkspaceLayout::new(project).cook_archive()
}

#[derive(Debug, Error)]
pub enum ProjectCheckError {
    #[cfg(feature = "delivery")]
    #[error(transparent)]
    ExternalTool(#[from] crate::external_importer::ExternalToolError),
    #[error(transparent)]
    Cancelled(#[from] crate::source::Cancelled),
    #[error("could not read {}: {source}", .path.display())]
    Read {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("invalid {}: {source}", .path.display())]
    Parse {
        path: PathBuf,
        line_column: Option<(usize, usize)>,
        #[source]
        source: Box<toml::de::Error>,
    },
    #[error("invalid project asset directory '{0}'")]
    AssetDirectory(String),
    #[error(transparent)]
    Assets(#[from] AssetScanError),
    #[error(transparent)]
    Import(#[from] nara_asset::ImportError),
    #[error(
        "[delivery] {field} refers to unknown asset '{reference}'. Check the path or UUID and register missing sidecars with `nara check --fix`"
    )]
    UnknownDeliveryAsset {
        field: &'static str,
        reference: DeliveryAsset,
    },
    #[error(
        "[delivery] {field} path '{path}' matches the project-relative asset ({root_id}) and '{scoped_path}' ({scoped_id}). Use the intended UUID"
    )]
    AmbiguousDeliveryPath {
        field: &'static str,
        path: AssetSourcePath,
        root_id: AssetId,
        scoped_path: AssetSourcePath,
        scoped_id: AssetId,
    },
}

/// A selector can name a stable ID, a project-relative path, or an asset-root-relative path.
pub enum AssetSelection<'a> {
    Missing,
    Unique(&'a AssetRecord),
    Ambiguous {
        root: &'a AssetRecord,
        scoped: &'a AssetRecord,
    },
}

pub fn select_asset<'a>(
    database: &'a ProjectAssetDatabase,
    scope: &AssetPathScope,
    asset: &DeliveryAsset,
) -> AssetSelection<'a> {
    let unique = match asset {
        DeliveryAsset::Id(id) => database.record_for_stable_id(*id),
        DeliveryAsset::Path(path) => {
            let root = database.record_for_path(path);
            let scoped = scope
                .prefix()
                .and_then(|prefix| database.record_for_path(&prefix.joined(path)));
            if let (Some(root), Some(scoped)) = (root, scoped)
                && root.stable_id() != scoped.stable_id()
            {
                return AssetSelection::Ambiguous { root, scoped };
            }
            root.or(scoped)
        }
    };
    unique.map_or(AssetSelection::Missing, AssetSelection::Unique)
}

/// Resolves a delivery entry to an indexed asset within the declared path scope.
pub fn resolve_delivery_asset(
    database: &ProjectAssetDatabase,
    scope: &AssetPathScope,
    field: &'static str,
    asset: &DeliveryAsset,
) -> Result<AssetId, ProjectCheckError> {
    match select_asset(database, scope, asset) {
        AssetSelection::Unique(record) => Ok(record.stable_id()),
        AssetSelection::Missing => Err(ProjectCheckError::UnknownDeliveryAsset {
            field,
            reference: asset.clone(),
        }),
        AssetSelection::Ambiguous { root, scoped } => {
            Err(ProjectCheckError::AmbiguousDeliveryPath {
                field,
                path: root.path().clone(),
                root_id: root.stable_id(),
                scoped_path: scoped.path().clone(),
                scoped_id: scoped.stable_id(),
            })
        }
    }
}

/// The delivery field that selected a root product.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DeliveryField {
    Scenes,
    Assets,
    BootAssets,
}

impl DeliveryField {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Scenes => "scenes",
            Self::Assets => "assets",
            Self::BootAssets => "boot_assets",
        }
    }

    /// Entry scenes always have a scene report. Other roots need one for baked provenance.
    pub fn checks_scene_freshness(self, importer: &str) -> bool {
        self == Self::Scenes || importer == nara_asset::BAKED_SCENE_IMPORTER
    }
}

/// Walks the configured roots in delivery order for Cook and inspection.
pub fn delivery_entries(
    profile: &ProjectDelivery,
) -> impl Iterator<Item = (DeliveryField, &DeliveryAsset)> {
    [
        (DeliveryField::Scenes, &profile.scenes),
        (DeliveryField::Assets, &profile.assets),
        (DeliveryField::BootAssets, &profile.boot_assets),
    ]
    .into_iter()
    .flat_map(|(field, entries)| entries.iter().map(move |entry| (field, entry)))
}

/// Validated configuration shared by read-only inspection, development mounts and delivery.
/// Reopen after editing the manifest. Each scan observes current sources and `.naraignore`.
pub struct AuthoringSession {
    #[cfg(feature = "delivery")]
    pub(crate) tools: crate::external_importer::ToolRun,
    directory: DirAssetSource,
    manifest: ProjectManifest,
    asset_root: AssetSourcePath,
    scan_options: nara_asset::AssetScanOptions,
    pub(crate) importers: std::sync::Arc<nara_asset::ImporterRegistry>,
    metadata_only: bool,
    external_importers_skipped: bool,
}

impl AuthoringSession {
    pub fn open(project: &Path) -> Result<Self, ProjectCheckError> {
        Self::from_manifest(project, read_manifest_config(project)?)
    }

    /// Opens a project strictly for read-only metadata/contract inspection without ever
    /// validating, loading, or executing declared external importer helpers.
    pub fn open_metadata_only(project: &Path) -> Result<Self, ProjectCheckError> {
        Self::from_manifest_metadata_only(project, read_manifest_config(project)?)
    }

    /// Metadata-only counterpart to [`Self::from_manifest`].
    pub fn from_manifest_metadata_only(
        project: &Path,
        manifest: ProjectManifest,
    ) -> Result<Self, ProjectCheckError> {
        #[cfg(feature = "delivery")]
        let importers = crate::delivery::default_importers()?;
        #[cfg(not(feature = "delivery"))]
        let importers = crate::check::inspection_importers()?;
        let external_importers_skipped = manifest.plugins.contains_key("external_importers");
        let mut session = Self::with_registry(project, manifest, importers)?;
        session.metadata_only = true;
        session.external_importers_skipped = external_importers_skipped;
        Ok(session)
    }

    #[cfg(all(test, feature = "delivery"))]
    pub(crate) fn open_source_only(project: &Path) -> Result<Self, ProjectCheckError> {
        Self::with_registry(project, read_manifest_config(project)?, Default::default())
    }

    pub fn from_manifest(
        project: &Path,
        manifest: ProjectManifest,
    ) -> Result<Self, ProjectCheckError> {
        #[cfg(feature = "delivery")]
        let importers = crate::delivery::default_importers()?;
        #[cfg(not(feature = "delivery"))]
        let importers = crate::check::inspection_importers()?;
        Self::with_importers(project, manifest, importers)
    }

    pub fn with_importers(
        project: &Path,
        manifest: ProjectManifest,
        importers: nara_asset::ImporterRegistry,
    ) -> Result<Self, ProjectCheckError> {
        Self::with_policy(
            project,
            manifest,
            importers,
            crate::process::ProjectTrust::Untrusted,
        )
    }

    #[cfg(feature = "delivery")]
    pub fn open_with_trust(
        project: &Path,
        trust: crate::process::ProjectTrust,
    ) -> Result<Self, ProjectCheckError> {
        Self::with_policy(
            project,
            read_manifest_config(project)?,
            crate::delivery::default_importers()?,
            trust,
        )
    }

    pub(crate) fn with_policy(
        project: &Path,
        manifest: ProjectManifest,
        importers: nara_asset::ImporterRegistry,
        trust: crate::process::ProjectTrust,
    ) -> Result<Self, ProjectCheckError> {
        #[cfg(feature = "delivery")]
        let (importers, tools) = {
            let mut registry = importers;
            let tools = match manifest.plugins.get("external_importers") {
                Some(config) => {
                    crate::external_importer::register(project, config, trust, &mut registry)?
                }
                None => Default::default(),
            };
            (registry, tools)
        };
        #[cfg(not(feature = "delivery"))]
        if manifest.plugins.contains_key("external_importers") {
            return Err(nara_asset::ImportError::adapter(format!(
                "external importers require delivery and --trusted (policy {trust:?})"
            ))
            .into());
        }
        let session = Self::with_registry(project, manifest, importers)?;
        #[cfg(feature = "delivery")]
        let session = Self { tools, ..session };
        Ok(session)
    }

    fn with_registry(
        project: &Path,
        manifest: ProjectManifest,
        importers: nara_asset::ImporterRegistry,
    ) -> Result<Self, ProjectCheckError> {
        let asset_root = AssetSourcePath::new(manifest.paths.assets.as_str())
            .map_err(|_| ProjectCheckError::AssetDirectory(manifest.paths.assets.clone()))?;
        let directory = DirAssetSource::new(project).map_err(|source| AssetScanError::Io {
            operation: "open project directory",
            path: project.to_owned(),
            source,
        })?;
        let scan_options = (&manifest.paths).into();
        Ok(Self {
            directory,
            manifest,
            asset_root,
            scan_options,
            importers: importers.into(),
            #[cfg(feature = "delivery")]
            tools: Default::default(),
            metadata_only: false,
            external_importers_skipped: false,
        })
    }

    pub const fn is_metadata_only(&self) -> bool {
        self.metadata_only
    }

    pub const fn external_importers_skipped(&self) -> bool {
        self.external_importers_skipped
    }

    pub fn project(&self) -> &Path {
        self.directory.root()
    }
    pub fn manifest(&self) -> &ProjectManifest {
        &self.manifest
    }
    pub fn paths(&self) -> &ProjectPaths {
        &self.manifest.paths
    }
    pub fn asset_root(&self) -> &AssetSourcePath {
        &self.asset_root
    }
    pub fn scan_options(&self) -> &nara_asset::AssetScanOptions {
        &self.scan_options
    }
    pub fn importers(&self) -> &nara_asset::ImporterRegistry {
        &self.importers
    }
    pub(crate) fn directory(&self) -> &DirAssetSource {
        &self.directory
    }
    pub(crate) fn scan(&self) -> Result<nara_asset::AssetScanReport, AssetScanError> {
        ProjectAssetDatabase::scan_read_only_with_options(
            &self.directory,
            std::slice::from_ref(&self.asset_root),
            &self.scan_options,
        )
    }
    pub fn inspect(&self) -> Result<crate::source::Inspection, crate::source::InspectError> {
        let scan = self
            .scan()
            .map_err(|error| crate::diagnostics::Diagnostic::from(&error))?;
        Ok(crate::source::Inspection::from_scan(self, scan))
    }
}

pub fn read_manifest_config(project_dir: &Path) -> Result<ProjectManifest, ProjectCheckError> {
    read_manifest(project_dir, "nara.toml")
}

/// Resolves the same inputs as Export without scanning assets or running project tools.
#[cfg(feature = "delivery")]
pub fn resolve_export_profile(
    project: &Path,
    preset: Option<&str>,
    target: Option<crate::delivery::ExportTarget>,
) -> Result<nara_manifest::ResolvedExportProfile, crate::delivery::DeliveryError> {
    use crate::delivery::{DeliveryError, ExportPlan};
    let delivery = read_manifest_config(project)?
        .delivery
        .ok_or(DeliveryError::MissingDeliveryProfile)?;
    Ok(ExportPlan::resolve(&delivery, preset, target)?.profile)
}

/// Reads project paths without resolving delivery assets.
pub fn read_project_paths(project_dir: &Path) -> Result<ProjectPaths, ProjectCheckError> {
    Ok(read_manifest_config(project_dir)?.paths)
}

pub(crate) fn delivery_source_index(
    project: &Path,
    paths: &ProjectPaths,
) -> Result<(ProjectAssetDatabase, AssetPathScope), ProjectCheckError> {
    let root = AssetSourcePath::new(paths.assets.as_str())
        .map_err(|_| ProjectCheckError::AssetDirectory(paths.assets.clone()))?;
    let directory = DirAssetSource::new(project).map_err(|source| AssetScanError::Io {
        operation: "open project directory",
        path: project.to_owned(),
        source,
    })?;
    let scan = ProjectAssetDatabase::scan_read_only_with_options(
        &directory,
        std::slice::from_ref(&root),
        &paths.into(),
    )?;
    Ok((scan.database, AssetPathScope::under(root)))
}

/// Reads `nara.toml` and resolves delivery paths to stable IDs through the asset database.
/// ID entries can be resolved without opening the asset directory.
pub fn read_project_manifest(
    project_dir: &Path,
) -> Result<ProjectManifest<AssetId>, ProjectCheckError> {
    let ProjectManifest {
        project,
        paths,
        window,
        editor,
        delivery,
        verify,
        bitmasks,
        plugins,
    } = read_manifest_config(project_dir)?;
    let delivery = delivery
        .map(|delivery| resolve_manifest_delivery(project_dir, &paths, delivery))
        .transpose()?;
    Ok(ProjectManifest {
        project,
        paths,
        window,
        editor,
        delivery,
        verify,
        bitmasks,
        plugins,
    })
}

fn resolve_manifest_delivery(
    project: &Path,
    paths: &ProjectPaths,
    delivery: ProjectDelivery,
) -> Result<ProjectDelivery<AssetId>, ProjectCheckError> {
    let ProjectDelivery {
        scenes,
        pinned_baked_scenes,
        assets,
        boot_assets,
        features,
        web_features,
        web_static_dir,
        web_boot_module,
        extra_files,
        default_preset,
        presets,
    } = delivery;
    let mut index = None;
    let mut resolve = |field, values: Vec<_>| {
        values
            .into_iter()
            .map(|value| {
                if let DeliveryAsset::Id(id) = value {
                    return Ok(id);
                }
                let (database, scope) = match &index {
                    Some(index) => index,
                    None => index.insert(delivery_source_index(project, paths)?),
                };
                resolve_delivery_asset(database, scope, field, &value)
            })
            .collect::<Result<Vec<_>, ProjectCheckError>>()
    };
    Ok(ProjectDelivery {
        scenes: resolve("scenes", scenes)?,
        pinned_baked_scenes,
        assets: resolve("assets", assets)?,
        boot_assets: resolve("boot_assets", boot_assets)?,
        features,
        web_features,
        web_static_dir,
        web_boot_module,
        extra_files,
        default_preset,
        presets,
    })
}

/// Cargo manifest fields used to select a local binary and its required features.
#[derive(Debug, Deserialize)]
pub struct CargoPackage {
    package: Package,
    #[serde(default, rename = "bin")]
    targets: Vec<Binary>,
    #[serde(default)]
    features: std::collections::BTreeMap<String, Vec<String>>,
}

impl CargoPackage {
    pub fn read(project_dir: &Path) -> Result<Self, ProjectCheckError> {
        read_manifest(project_dir, "Cargo.toml")
    }

    pub fn name(&self) -> &str {
        &self.package.name
    }

    pub fn default_binary(&self) -> &str {
        self.package.default_run.as_deref().unwrap_or(GAME_BINARY)
    }

    pub fn required_features(&self, binary: &str) -> &[String] {
        self.targets
            .iter()
            .find(|target| target.name == binary)
            .map_or(&[], |target| &target.required_features)
    }

    pub fn has_feature(&self, name: &str) -> bool {
        self.features.contains_key(name)
    }

    /// Computes Cargo features required to build `binary` with supervised dev-agent support
    /// (`editor-play` when declared by the project alongside the binary's `required-features`).
    pub fn supervised_features<'a>(&'a self, binary: &str) -> Vec<&'a str> {
        let mut features: Vec<&str> = self
            .required_features(binary)
            .iter()
            .map(String::as_str)
            .collect();
        if self.has_feature("editor-play") {
            features.push("editor-play");
        }
        features.sort_unstable();
        features.dedup();
        features
    }

    #[cfg(feature = "delivery")]
    pub(crate) fn has_binary(&self, directory: &Path, binary: &str) -> bool {
        self.targets.iter().any(|target| target.name == binary)
            || (self.package.autobins.unwrap_or(true)
                && (directory
                    .join("src")
                    .join("bin")
                    .join(format!("{binary}.rs"))
                    .is_file()
                    || directory
                        .join("src")
                        .join("bin")
                        .join(binary)
                        .join("main.rs")
                        .is_file()))
    }
}

#[derive(Debug, Deserialize)]
struct Package {
    #[serde(deserialize_with = "nara_manifest::nonempty")]
    name: String,
    #[serde(
        default,
        rename = "default-run",
        deserialize_with = "nara_manifest::optional_nonempty"
    )]
    default_run: Option<String>,
    #[cfg(feature = "delivery")]
    autobins: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct Binary {
    #[serde(deserialize_with = "nara_manifest::nonempty")]
    name: String,
    #[serde(default, rename = "required-features")]
    required_features: Vec<String>,
}

fn read_manifest<T: serde::de::DeserializeOwned>(
    project_dir: &Path,
    filename: &str,
) -> Result<T, ProjectCheckError> {
    let path = project_dir.join(filename);
    let file = SourceDirectory::open_root(project_dir)
        .and_then(|root| root.open_file(filename))
        .map_err(|source| ProjectCheckError::Read {
            path: path.clone(),
            source,
        })?;
    nara_manifest::read_toml(file).map_err(|error| match error {
        ManifestReadError::Read(source) => ProjectCheckError::Read { path, source },
        ManifestReadError::Parse {
            line_column,
            source,
        } => ProjectCheckError::Parse {
            path,
            line_column,
            source,
        },
    })
}

#[cfg(all(test, windows, feature = "delivery"))]
#[test]
fn autobins_resolve_both_layouts_under_a_verbatim_project_root() {
    use std::fs;

    let fixture = tempfile::tempdir().unwrap();
    let project = fixture.path().canonicalize().unwrap();
    assert!(project.to_string_lossy().starts_with(r"\\?\"));
    fs::write(project.join("Cargo.toml"), "[package]\nname = 'fixture'").unwrap();
    let bin = project.join("src").join("bin");
    fs::create_dir_all(bin.join("nested")).unwrap();
    fs::write(bin.join("flat.rs"), "fn main() {}").unwrap();
    fs::write(bin.join("nested").join("main.rs"), "fn main() {}").unwrap();
    let package = CargoPackage::read(&project).unwrap();
    assert!(package.has_binary(&project, "flat"));
    assert!(package.has_binary(&project, "nested"));
    assert!(!package.has_binary(&project, "missing"));
}
