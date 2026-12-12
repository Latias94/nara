//! Project configuration and source asset resolution used by Cook and authoring tools.

use std::{
    io::{self, Read as _},
    path::{Path, PathBuf},
};

use nara_asset::{
    AssetId, AssetPathScope, AssetScanError, AssetScanOptions, AssetSourcePath,
    ProjectAssetDatabase, source::SourceDirectory,
};
use nara_core::vfs::DirAssetSource;
use nara_manifest::{DeliveryAsset, ProjectDelivery, ProjectManifest, ProjectPaths};
use serde::Deserialize;
use thiserror::Error;

pub const GAME_BINARY: &str = "game";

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
        root_id: AssetId,
        scoped_path: AssetSourcePath,
        scoped_id: AssetId,
    },
}

/// The scan policy shared by project tooling and authored runtime mounts.
pub fn asset_scan_options(paths: &ProjectPaths) -> AssetScanOptions {
    AssetScanOptions {
        ignore_patterns: paths.ignore.clone(),
    }
}

/// Resolves a delivery entry to an indexed asset within the declared path scope.
pub fn resolve_delivery_asset(
    database: &ProjectAssetDatabase,
    scope: &AssetPathScope,
    field: &'static str,
    asset: &DeliveryAsset,
) -> Result<AssetId, ProjectCheckError> {
    let record = match asset {
        DeliveryAsset::Id(id) => database.record_for_stable_id(*id),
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
        .map(nara_asset::AssetRecord::stable_id)
        .ok_or_else(|| ProjectCheckError::UnknownDeliveryAsset {
            field,
            reference: asset.clone(),
        })
}

pub fn read_manifest_config(project_dir: &Path) -> Result<ProjectManifest, ProjectCheckError> {
    read_manifest(project_dir, "nara.toml")
}

/// Reads project paths without resolving delivery assets.
pub fn read_project_paths(project_dir: &Path) -> Result<ProjectPaths, ProjectCheckError> {
    Ok(read_manifest_config(project_dir)?.paths)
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
    pub(crate) fn has_binary(&self, directory: &Path, binary: &str) -> bool {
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
