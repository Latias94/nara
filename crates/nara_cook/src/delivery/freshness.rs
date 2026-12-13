use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{self, BufReader, BufWriter, Read as _, Seek as _, Write as _},
    path::Path,
};

use nara_asset::{
    AssetScanOptions, AssetSourcePath, ProjectAssetDatabase,
    cook::{ContentFingerprint, DependencyFingerprint, DependencyManifest},
    source::{ProjectAssetSource, SourceDirectory, StagedSourceFile},
};
use nara_core::{AssetId, vfs::DirAssetSource};
use serde::{Deserialize, Serialize};

use super::GAME_ARCHIVE;

pub(super) const ARCHIVE_RECEIPT: &str = "game.npak.receipt.json";
const RECEIPT_VERSION: u32 = 1;
const MAX_RECEIPT_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CookInputs {
    files: BTreeMap<AssetSourcePath, ObservedFile>,
    stems: BTreeSet<StemResolution>,
    incomplete: Option<AssetSourcePath>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ObservedFile {
    id: AssetId,
    sidecar_hash: String,
    content: Option<FileDigest>,
}

#[derive(Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
struct StemResolution {
    stem: AssetSourcePath,
    extensions: Vec<String>,
    resolved: AssetSourcePath,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct FileDigest {
    len: u64,
    hash: String,
}

impl From<ContentFingerprint> for FileDigest {
    fn from(content: ContentFingerprint) -> Self {
        Self {
            len: content.len,
            hash: content.hash.to_hex().to_string(),
        }
    }
}

impl FileDigest {
    fn matches(&self, file: &mut File) -> io::Result<bool> {
        if file.metadata()?.len() != self.len {
            return Ok(false);
        }
        let mut hash = blake3::Hasher::new();
        let len = io::copy(&mut file.take(self.len.saturating_add(1)), &mut hash)?;
        Ok(len == self.len && hash.finalize().to_hex().as_str() == self.hash)
    }
}

impl CookInputs {
    pub(super) fn record_source(
        &mut self,
        path: &AssetSourcePath,
        id: AssetId,
        sidecar: &str,
        bytes: &[u8],
    ) {
        self.record_file(
            path,
            DependencyFingerprint {
                id,
                meta: blake3::hash(sidecar.as_bytes()),
                content: Some(ContentFingerprint {
                    len: bytes.len() as u64,
                    hash: blake3::hash(bytes),
                }),
            },
        );
    }

    pub(super) fn record_dependencies(
        &mut self,
        entry: &AssetSourcePath,
        dependencies: Option<&DependencyManifest>,
    ) {
        let Some(dependencies) = dependencies else {
            self.incomplete.get_or_insert_with(|| entry.clone());
            return;
        };
        for (path, fingerprint) in dependencies.files() {
            self.record_file(path, *fingerprint);
        }
        for (stem, extensions, resolved) in dependencies.stem_resolutions() {
            self.stems.insert(StemResolution {
                stem: stem.clone(),
                extensions: extensions.to_vec(),
                resolved: resolved.clone(),
            });
        }
    }

    fn record_file(&mut self, path: &AssetSourcePath, fingerprint: DependencyFingerprint) {
        let observed = ObservedFile {
            id: fingerprint.id,
            sidecar_hash: fingerprint.meta.to_hex().to_string(),
            content: fingerprint.content.map(FileDigest::from),
        };
        if let Some(previous) = self.files.get_mut(path) {
            if previous.id != observed.id
                || previous.sidecar_hash != observed.sidecar_hash
                || (previous.content.is_some()
                    && observed.content.is_some()
                    && previous.content != observed.content)
            {
                self.incomplete.get_or_insert_with(|| path.clone());
            } else if observed.content.is_some() {
                previous.content = observed.content;
            }
        } else {
            self.files.insert(path.clone(), observed);
        }
    }

    fn verify(
        &self,
        project: &Path,
        root: &AssetSourcePath,
        options: &AssetScanOptions,
    ) -> io::Result<()> {
        if let Some(path) = &self.incomplete {
            return Err(invalid(format!(
                "Cook could not fingerprint all inputs for '{path}'"
            )));
        }
        let directory = DirAssetSource::new(project)?;
        let scan = ProjectAssetDatabase::scan_read_only_with_options(
            &directory,
            std::slice::from_ref(root),
            options,
        )
        .map_err(io::Error::other)?;
        let source = ProjectAssetSource::new(&directory, &scan.database);
        for (path, expected) in &self.files {
            let Some(meta) = scan
                .database
                .record_for_path(path)
                .and_then(nara_asset::AssetRecord::meta)
            else {
                return Err(invalid(format!("missing or ambiguous Cook input '{path}'")));
            };
            if meta.id().as_uuid() != expected.id.as_uuid()
                || blake3::hash(meta.as_ron().as_bytes()).to_hex().as_str() != expected.sidecar_hash
            {
                return Err(invalid(format!(
                    "import settings or identity changed for '{path}'"
                )));
            }
            let mut file = source.open_verified_asset(expected.id).map_err(|error| {
                invalid(format!("could not verify Cook input '{path}' ({error})"))
            })?;
            if let Some(expected) = &expected.content
                && !expected.matches(&mut file)?
            {
                return Err(invalid(format!("source bytes changed for '{path}'")));
            }
        }
        if !self.stems.is_empty() {
            let paths: BTreeSet<_> = scan
                .database
                .records()
                .map(|row| row.path().as_str())
                .collect();
            for lookup in &self.stems {
                let prefix = format!("{}.", lookup.stem);
                let mut matches = paths
                    .range::<&str, _>(prefix.as_str()..)
                    .copied()
                    .map_while(|path| path.strip_prefix(&prefix).map(|suffix| (path, suffix)))
                    .filter(|&(_, suffix)| {
                        lookup
                            .extensions
                            .iter()
                            .any(|ext| suffix.eq_ignore_ascii_case(ext))
                    });
                if matches.next().map(|(path, _)| path) != Some(lookup.resolved.as_str())
                    || matches.next().is_some()
                {
                    return Err(invalid(format!(
                        "companion lookup changed for '{}'",
                        lookup.stem
                    )));
                }
            }
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CookReceipt {
    asset_root: AssetSourcePath,
    inputs: CookInputs,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ArchiveReceipt {
    version: u32,
    archive: FileDigest,
    cook: CookReceipt,
}

impl CookReceipt {
    pub(super) fn new(asset_root: &str, inputs: CookInputs) -> io::Result<Self> {
        Ok(Self {
            asset_root: AssetSourcePath::new(asset_root).map_err(io::Error::other)?,
            inputs,
        })
    }

    pub(super) fn stage(
        self,
        state: &SourceDirectory,
        archive_len: u64,
        archive_hash: blake3::Hash,
    ) -> io::Result<StagedSourceFile<'_>> {
        let receipt = ArchiveReceipt {
            version: RECEIPT_VERSION,
            archive: ContentFingerprint {
                len: archive_len,
                hash: archive_hash,
            }
            .into(),
            cook: self,
        };
        let mut staged = state.stage_file(false)?;
        let mut writer = BufWriter::new(staged.file());
        serde_json::to_writer(&mut writer, &receipt)?;
        writer.flush()?;
        drop(writer);
        staged.file().sync_all()?;
        Ok(staged)
    }
}

pub(super) fn open(state: &SourceDirectory) -> io::Result<(File, File)> {
    let file = state.open_file(ARCHIVE_RECEIPT).map_err(|error| {
        invalid(format!(
            "could not open the Cook freshness receipt ({error})"
        ))
    })?;
    Ok((file, state.open_file(GAME_ARCHIVE)?))
}

pub(super) fn verify(
    project: &Path,
    asset_root: &Path,
    file: File,
    mut archive: File,
) -> io::Result<File> {
    if file.metadata()?.len() > MAX_RECEIPT_BYTES {
        return Err(invalid("Cook freshness receipt is too large"));
    }
    let receipt: ArchiveReceipt =
        serde_json::from_reader(BufReader::new(file.take(MAX_RECEIPT_BYTES)))
            .map_err(|error| invalid(format!("invalid Cook freshness receipt ({error})")))?;
    if receipt.version != RECEIPT_VERSION {
        return Err(invalid("unsupported Cook freshness receipt version"));
    }
    let root = &receipt.cook.asset_root;
    let requested_root = relative_asset_root(project, asset_root)?;
    if requested_root != *root {
        return Err(invalid("the asset root changed since Cook"));
    }
    let manifest = crate::project::read_manifest_config(project).map_err(io::Error::other)?;
    receipt
        .cook
        .inputs
        .verify(project, root, &(&manifest.paths).into())?;
    if !receipt.archive.matches(&mut archive)? {
        return Err(invalid(
            "game.npak does not match its Cook freshness receipt",
        ));
    }
    archive.rewind()?;
    Ok(archive)
}

fn relative_asset_root(project: &Path, asset_root: &Path) -> io::Result<AssetSourcePath> {
    let relative = if asset_root.is_absolute() {
        asset_root
            .strip_prefix(project)
            .map_err(|_| invalid("the asset root is outside the project"))?
    } else {
        asset_root
    };
    AssetSourcePath::new(relative.to_string_lossy().replace('\\', "/")).map_err(io::Error::other)
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}
