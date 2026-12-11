use std::{
    io::{self, Read as _},
    path::{Path, PathBuf},
};

use nara_asset::{
    AssetPathScope, AssetScanError, AssetScanMode, AssetScanOptions, AssetSourcePath,
    NpakEntryKind, ProjectAssetDatabase, StableAssetId, source::SourceDirectory,
};
use nara_core::{AssetId, vfs::DirAssetSource};
use serde::Deserialize;
use thiserror::Error;

use super::{GAME_BINARY, diagnostics::Diagnostic};
use crate::{
    DeliveryAsset, ProjectDelivery, ProjectManifest, ProjectPaths,
    manifest::{nonempty, optional_nonempty},
};

const MANIFEST_BYTE_LIMIT: u64 = 256 * 1024;

#[derive(Debug, Error)]
pub enum ProjectCheckError {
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
    #[cfg(feature = "delivery")]
    #[error(transparent)]
    Import(#[from] nara_asset::ImportError),
    #[error("[delivery] {field} refers to unknown asset '{reference}'")]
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
        root_id: StableAssetId,
        scoped_path: AssetSourcePath,
        scoped_id: StableAssetId,
    },
    #[cfg(not(feature = "baozi-importer"))]
    #[error(
        "validating custom Baozi sidecar settings for {path} requires the baozi-importer feature"
    )]
    BaoziSettingsUnavailable {
        path: AssetSourcePath,
        id: nara_asset::StableAssetId,
    },
}

#[derive(Debug, Default, Clone, Copy)]
pub struct CheckOptions {
    pub fix_sidecars: bool,
}

/// Checks project manifests and reports rejected asset entries without changing the project.
pub fn check_project(project_dir: &Path) -> Result<Vec<Diagnostic>, ProjectCheckError> {
    check_project_with_options(project_dir, CheckOptions::default())
}

/// Checks project data without running project code. Sidecar discovery requires explicit opt-in.
pub fn check_project_with_options(
    project_dir: &Path,
    options: CheckOptions,
) -> Result<Vec<Diagnostic>, ProjectCheckError> {
    let manifest = read_manifest_config(project_dir)?;
    CargoPackage::read(project_dir)?;
    let root = AssetSourcePath::new(manifest.paths.assets.as_str())
        .map_err(|_| ProjectCheckError::AssetDirectory(manifest.paths.assets.clone()))?;
    let roots = std::slice::from_ref(&root);
    let scan_options = asset_scan_options(&manifest.paths);
    let (database, mut diagnostics) = if options.fix_sidecars {
        #[cfg(feature = "delivery")]
        let database = ProjectAssetDatabase::scan_with_options_and_importers(
            project_dir,
            roots,
            AssetScanMode::Discover,
            &scan_options,
            &super::delivery::default_importers()?,
        )?;
        #[cfg(not(feature = "delivery"))]
        let database = ProjectAssetDatabase::scan_with_options(
            project_dir,
            roots,
            AssetScanMode::Discover,
            &scan_options,
        )?;
        (database, Vec::new())
    } else {
        let source = DirAssetSource::new(project_dir).map_err(|source| AssetScanError::Io {
            operation: "open project directory",
            path: project_dir.to_owned(),
            source,
        })?;
        let scan =
            ProjectAssetDatabase::scan_read_only_with_options(&source, roots, &scan_options)?;
        let diagnostics = scan.errors.iter().map(Diagnostic::from).collect();
        (scan.database, diagnostics)
    };
    #[cfg(not(feature = "baozi-importer"))]
    for record in database.records().filter(|record| {
        record.meta().is_some_and(|meta| {
            // An empty tuple accepts whitespace and comments inside the parentheses.
            meta.importer() == nara_asset::MODEL_IMPORTER && meta.settings::<[(); 0]>().is_err()
        })
    }) {
        diagnostics.push(Diagnostic::from(
            &ProjectCheckError::BaoziSettingsUnavailable {
                path: record.path().clone(),
                id: record.stable_id(),
            },
        ));
    }
    #[cfg(feature = "baozi-importer")]
    diagnostics.extend(super::inspect::model::check_settings(
        project_dir,
        &root,
        &database,
    )?);
    diagnostics.extend(super::inspect::heightfield::check_sources(
        project_dir,
        &root,
        &database,
    )?);
    diagnostics.extend(super::inspect::check_tabular_sources(
        project_dir,
        &database,
    )?);
    if let Some(profile) = manifest.delivery {
        let scope = AssetPathScope::under(root);
        for (field, assets) in [
            ("scenes", profile.scenes),
            ("assets", profile.assets),
            ("boot_assets", profile.boot_assets),
        ] {
            diagnostics.extend(assets.iter().filter_map(|asset| {
                let id = match resolve_delivery_asset(&database, &scope, field, asset) {
                    Ok(id) => id,
                    Err(error) => return Some(Diagnostic::from(&error)),
                };
                if field != "scenes" {
                    return None;
                }
                let record = database.record_for_stable_id(id.into())?;
                let importer = record.meta()?.importer();
                let kind = nara_asset::authoring_importer_primary_kind(importer);
                let no_scene = importer == nara_asset::SHADER_LIB_IMPORTER
                    || kind.is_some_and(|kind| kind != NpakEntryKind::Scene)
                    || super::tabular::TabularFormat::for_importer(importer).is_some();
                no_scene.then(|| {
                    let mut diagnostic = Diagnostic::error(
                        "nara.manifest.wrong_scene_kind", "manifest",
                        format!("[delivery] scenes expects a Scene product, but '{asset}' uses importer '{importer}'"),
                    ).at_path(record.path().to_string());
                    diagnostic.asset_id = Some(id);
                    diagnostic
                })
            }));
        }
    }
    Ok(diagnostics)
}

/// The scan policy shared by project tooling and authored runtime mounts.
pub fn asset_scan_options(paths: &ProjectPaths) -> AssetScanOptions {
    AssetScanOptions {
        ignore_patterns: paths.ignore.clone(),
    }
}

pub(super) fn resolve_delivery_asset(
    database: &ProjectAssetDatabase,
    scope: &AssetPathScope,
    field: &'static str,
    asset: &DeliveryAsset,
) -> Result<AssetId, ProjectCheckError> {
    let record = match asset {
        DeliveryAsset::Id(id) => database.record_for_stable_id((*id).into()),
        DeliveryAsset::Path(path) => {
            let root = database.record_for_path(path);
            let scoped = scope
                .prefix()
                .and_then(|prefix| database.record_for_path(&prefix.joined(path)));
            if let (Some(root), Some(scoped)) = (root, scoped)
                && root.stable_id() != scoped.stable_id()
            {
                return Err(ProjectCheckError::AmbiguousDeliveryPath {
                    field,
                    path: path.clone(),
                    root_id: root.stable_id(),
                    scoped_path: scoped.path().clone(),
                    scoped_id: scoped.stable_id(),
                });
            }
            root.or(scoped)
        }
    };
    record
        .and_then(|record| record.stable_id().try_into().ok())
        .ok_or_else(|| ProjectCheckError::UnknownDeliveryAsset {
            field,
            reference: asset.clone(),
        })
}

pub(super) fn read_manifest_config(
    project_dir: &Path,
) -> Result<ProjectManifest, ProjectCheckError> {
    read_manifest(project_dir, "nara.toml")
}

/// Reads project paths without resolving delivery assets.
pub fn read_project_paths(project_dir: &Path) -> Result<ProjectPaths, ProjectCheckError> {
    Ok(read_manifest_config(project_dir)?.paths)
}

/// Reads `nara.toml` and resolves delivery paths to stable IDs through the asset database.
/// Use [`check_project`] to check all referenced assets and sidecars, including UUID entries.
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
        assets,
        boot_assets,
        features,
        web_features,
        web_static_dir,
        web_boot_module,
        extra_files,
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
                    None => {
                        let root = AssetSourcePath::new(paths.assets.as_str())
                            .map_err(|_| ProjectCheckError::AssetDirectory(paths.assets.clone()))?;
                        let directory =
                            DirAssetSource::new(project).map_err(|source| AssetScanError::Io {
                                operation: "open project directory",
                                path: project.to_owned(),
                                source,
                            })?;
                        let scan = ProjectAssetDatabase::scan_read_only_with_options(
                            &directory,
                            std::slice::from_ref(&root),
                            &asset_scan_options(paths),
                        )?;
                        index.insert((scan.database, AssetPathScope::under(root)))
                    }
                };
                resolve_delivery_asset(database, scope, field, &value)
            })
            .collect::<Result<Vec<_>, ProjectCheckError>>()
    };
    Ok(ProjectDelivery {
        scenes: resolve("scenes", scenes)?,
        assets: resolve("assets", assets)?,
        boot_assets: resolve("boot_assets", boot_assets)?,
        features,
        web_features,
        web_static_dir,
        web_boot_module,
        extra_files,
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

    #[cfg(feature = "delivery")]
    pub(super) fn has_binary(&self, directory: &Path, binary: &str) -> bool {
        self.targets.iter().any(|target| target.name == binary)
            || (self.package.autobins.unwrap_or(true)
                && (directory
                    .join("src/bin")
                    .join(format!("{binary}.rs"))
                    .is_file()
                    || directory
                        .join("src/bin")
                        .join(binary)
                        .join("main.rs")
                        .is_file()))
    }
}

#[derive(Debug, Deserialize)]
struct Package {
    #[serde(deserialize_with = "nonempty")]
    name: String,
    #[serde(
        default,
        rename = "default-run",
        deserialize_with = "optional_nonempty"
    )]
    default_run: Option<String>,
    #[cfg(feature = "delivery")]
    autobins: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct Binary {
    #[serde(deserialize_with = "nonempty")]
    name: String,
    #[serde(default, rename = "required-features")]
    required_features: Vec<String>,
}

fn read_manifest<T: serde::de::DeserializeOwned>(
    project_dir: &Path,
    filename: &str,
) -> Result<T, ProjectCheckError> {
    let path = project_dir.join(filename);
    let read = || {
        let root = SourceDirectory::open_root(project_dir)?;
        let file = root.open_file(filename)?;
        let mut contents = String::new();
        file.take(MANIFEST_BYTE_LIMIT + 1)
            .read_to_string(&mut contents)?;
        if contents.len() as u64 > MANIFEST_BYTE_LIMIT {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                format!("manifest exceeds {MANIFEST_BYTE_LIMIT} bytes"),
            ));
        }
        Ok(contents)
    };
    let contents = read().map_err(|source| ProjectCheckError::Read {
        path: path.clone(),
        source,
    })?;
    toml::from_str(&contents).map_err(|source| {
        let line_column = source.span().and_then(|span| {
            let prefix = contents.get(..span.start)?;
            let line = prefix.bytes().filter(|byte| *byte == b'\n').count() + 1;
            let column = prefix.rsplit('\n').next()?.chars().count() + 1;
            Some((line, column))
        });
        ProjectCheckError::Parse {
            path,
            line_column,
            source: Box::new(source),
        }
    })
}
