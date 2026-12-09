use std::{
    io::{self, Read as _},
    path::{Path, PathBuf},
};

use nara_asset::{
    AssetScanError, AssetScanMode, AssetSourcePath, ProjectAssetDatabase, source::SourceDirectory,
};
use nara_core::vfs::DirAssetSource;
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
    let manifest = read_project_manifest(project_dir)?;
    CargoPackage::read(project_dir)?;
    let root = AssetSourcePath::new(manifest.paths.assets.as_str())
        .map_err(|_| ProjectCheckError::AssetDirectory(manifest.paths.assets.clone()))?;
    let roots = std::slice::from_ref(&root);
    let (database, mut diagnostics) = if options.fix_sidecars {
        #[cfg(feature = "baozi-importer")]
        let database = ProjectAssetDatabase::scan_with_importers(
            project_dir,
            roots,
            AssetScanMode::Discover,
            &super::delivery::default_importers()?,
        )?;
        #[cfg(not(feature = "baozi-importer"))]
        let database = ProjectAssetDatabase::scan(project_dir, roots, AssetScanMode::Discover)?;
        (database, Vec::new())
    } else {
        let source = DirAssetSource::new(project_dir).map_err(|source| AssetScanError::Io {
            operation: "open project directory",
            path: project_dir.to_owned(),
            source,
        })?;
        let scan = ProjectAssetDatabase::scan_read_only(&source, roots)?;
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
    Ok(diagnostics)
}

/// Reads the tooling metadata in `nara.toml` without running project code.
pub fn read_project_manifest(project_dir: &Path) -> Result<ProjectManifest, ProjectCheckError> {
    read_manifest(project_dir, "nara.toml")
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
