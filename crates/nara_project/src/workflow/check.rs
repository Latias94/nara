use std::{
    fs::File,
    io::{self, Read as _},
    path::{Path, PathBuf},
};

use nara_asset::{AssetScanError, AssetScanMode, AssetSourcePath, ProjectAssetDatabase};
use serde::Deserialize;
use thiserror::Error;

use super::{GAME_BINARY, diagnostics::Diagnostic};
use crate::{
    ProjectManifest,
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
    #[cfg(feature = "baozi-importer")]
    #[error(transparent)]
    Import(#[from] nara_asset::ImportError),
    #[cfg(not(feature = "baozi-importer"))]
    #[error(
        "validating custom Baozi sidecar settings for {path} requires the baozi-importer feature"
    )]
    BaoziSettingsUnavailable {
        path: AssetSourcePath,
        id: nara_asset::StableAssetId,
    },
}

/// Validates the project manifests and discovers asset sidecars without running project code.
pub fn check_project(project_dir: &Path) -> Result<ProjectManifest, ProjectCheckError> {
    scan_project(project_dir).map(|(manifest, _, _)| manifest)
}

/// Checks manifests and sidecars, then reports diagnostics for models with authored import settings.
pub fn check_project_with_diagnostics(
    project_dir: &Path,
) -> Result<Vec<Diagnostic>, ProjectCheckError> {
    let (_, _root, _database) = scan_project(project_dir)?;
    #[cfg(feature = "baozi-importer")]
    {
        Ok(super::inspect::model::check_settings(
            project_dir,
            &_root,
            &_database,
        )?)
    }
    #[cfg(not(feature = "baozi-importer"))]
    Ok(Vec::new())
}

fn scan_project(
    project_dir: &Path,
) -> Result<(ProjectManifest, AssetSourcePath, ProjectAssetDatabase), ProjectCheckError> {
    let manifest = read_project_manifest(project_dir)?;
    CargoPackage::read(project_dir)?;
    let root = AssetSourcePath::new(manifest.paths.assets.as_str())
        .map_err(|_| ProjectCheckError::AssetDirectory(manifest.paths.assets.clone()))?;
    #[cfg(feature = "baozi-importer")]
    let database = ProjectAssetDatabase::scan_with_importers(
        project_dir,
        std::slice::from_ref(&root),
        AssetScanMode::Discover,
        &super::delivery::default_importers()?,
    )?;
    #[cfg(not(feature = "baozi-importer"))]
    let database = ProjectAssetDatabase::scan(
        project_dir,
        std::slice::from_ref(&root),
        AssetScanMode::Discover,
    )?;
    #[cfg(not(feature = "baozi-importer"))]
    if let Some(record) = database.records().find(|record| {
        record.meta().is_some_and(|meta| {
            // An empty tuple accepts whitespace and comments inside the parentheses.
            meta.importer() == nara_asset::MODEL_IMPORTER && meta.settings::<[(); 0]>().is_err()
        })
    }) {
        return Err(ProjectCheckError::BaoziSettingsUnavailable {
            path: record.path().clone(),
            id: record.stable_id(),
        });
    }
    Ok((manifest, root, database))
}

/// Reads the tooling metadata in `nara.toml` without running project code.
pub fn read_project_manifest(project_dir: &Path) -> Result<ProjectManifest, ProjectCheckError> {
    read_manifest(project_dir.join("nara.toml"))
}

/// Cargo manifest fields used to select a local binary and its required features.
#[derive(Debug, Deserialize)]
pub struct CargoPackage {
    package: Package,
    #[serde(default, rename = "bin")]
    targets: Vec<Binary>,
}

impl CargoPackage {
    pub fn read(project_dir: &Path) -> Result<Self, ProjectCheckError> {
        read_manifest(project_dir.join("Cargo.toml"))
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

fn read_manifest<T: serde::de::DeserializeOwned>(path: PathBuf) -> Result<T, ProjectCheckError> {
    let read = || {
        if !path.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a file",
            ));
        }
        let mut contents = String::new();
        File::open(&path)?
            .take(MANIFEST_BYTE_LIMIT + 1)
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
