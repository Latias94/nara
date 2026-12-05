use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, Read},
    sync::{Arc, Mutex, PoisonError},
};

use nara_core::{
    AssetId,
    vfs::{AssetPath as VfsPath, DirAssetSource},
};

use crate::{
    AssetPath, AssetPathScope, AssetRecord, AssetSourcePath, ProjectAssetDatabase,
    source::{ProjectAssetSource, open_indexed_source, read_bounded},
};

use super::DEFAULT_SOURCE_LIMIT;

pub(crate) const MAX_DEPENDENCIES: usize = 4_096;
pub(crate) const MAX_DEPENDENCY_PATH_BYTES: usize = 4_096;

/// The exact observations for the registered companion paths used by an import.
pub type DependencyManifest = BTreeMap<AssetSourcePath, DependencyFingerprint>;

/// The identity, sidecar, and optional contents observed for a companion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DependencyFingerprint {
    pub id: AssetId,
    pub meta: blake3::Hash,
    pub content: Option<ContentFingerprint>,
}

/// The length and hash of a companion whose contents were read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContentFingerprint {
    pub len: u64,
    pub hash: blake3::Hash,
}

/// An owned, shareable reader for the entry's asset root and catalogue snapshot.
/// Reads performed during import participate in dependency tracking. Refresh the project catalogue
/// to discover newly registered paths and IDs.
#[derive(Clone)]
pub struct ImportDependencyIo {
    source: Arc<ScopedSource>,
    recorder: Option<DependencyRecorder>,
}

struct ScopedSource {
    directory: DirAssetSource,
    database: ProjectAssetDatabase,
    scope: AssetPathScope,
    entry: String,
}

impl ImportDependencyIo {
    /// Maximum size of a single companion snapshot.
    pub const MAX_FILE_BYTES: usize = DEFAULT_SOURCE_LIMIT;

    pub(super) fn new(
        source: &ProjectAssetSource<'_>,
        scope: AssetPathScope,
        entry: &AssetSourcePath,
    ) -> Option<Self> {
        let entry = scope.relative_path(entry)?.to_owned();
        let (directory, database) = source.snapshot();
        Some(Self {
            source: Arc::new(ScopedSource {
                directory,
                database,
                scope,
                entry,
            }),
            recorder: None,
        })
    }

    /// The entry file's portable logical path relative to the asset root.
    #[must_use]
    pub fn entry_path(&self) -> &str {
        &self.source.entry
    }

    /// Reads a registered source at a normalized asset-root-relative path. This accepts paths
    /// already resolved by a parser relative to any of its opened files. Reads are limited to
    /// `limit` bytes and at most 256 MiB per file.
    pub fn read_path(&self, path: &str, limit: usize) -> io::Result<Vec<u8>> {
        let result = self.source.path(path).and_then(|path| {
            let record = self.source.record(&path)?;
            self.read_record(record, limit.min(DEFAULT_SOURCE_LIMIT))
        });
        self.observe(result)
    }

    /// Resolves a registered source under the asset root by extension-free `stem` across
    /// `extensions` (ASCII case-insensitive), returning the registered relative spelling and bytes.
    /// Rejects ambiguous stems matching more than one registered file and tracks the matched file.
    pub fn read_path_with_extensions(
        &self,
        stem: &str,
        extensions: &[&str],
        limit: usize,
    ) -> io::Result<(String, Vec<u8>)> {
        let result = self.source.path(stem).and_then(|scoped_stem| {
            let prefix = scoped_stem.as_str();
            let mut matches = Vec::new();
            for record in self.source.database.records() {
                let candidate = record.path().as_str();
                let Some(rest) = candidate
                    .strip_prefix(prefix)
                    .and_then(|rest| rest.strip_prefix('.'))
                else {
                    continue;
                };
                if extensions.iter().any(|ext| rest.eq_ignore_ascii_case(ext))
                    && self.source.scope.relative_path(record.path()).is_some()
                {
                    matches.push(record);
                }
            }
            match matches.as_slice() {
                [] => Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("module '{stem}' was not found under the asset root"),
                )),
                [record] => {
                    let relative = self
                        .source
                        .scope
                        .relative_path(record.path())
                        .ok_or(io::ErrorKind::PermissionDenied)?
                        .to_owned();
                    let (bytes, path, fingerprint) =
                        self.read_record(record, limit.min(DEFAULT_SOURCE_LIMIT))?;
                    Ok(((relative, bytes), path, fingerprint))
                }
                many => {
                    let candidates: Vec<_> = many
                        .iter()
                        .filter_map(|record| self.source.scope.relative_path(record.path()))
                        .collect();
                    Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "ambiguous module '{stem}': matches {}",
                            candidates.join(", ")
                        ),
                    ))
                }
            }
        });
        self.observe(result)
    }

    /// Resolves a registered asset-root-relative path and tracks its identity, sidecar, and bytes.
    pub fn resolve_path(&self, path: &str) -> io::Result<AssetId> {
        let result = self.source.path(path).and_then(|path| {
            let (file, mut fingerprint) = self.source.inspect(self.source.record(&path)?)?;
            let limit = DEFAULT_SOURCE_LIMIT as u64;
            let mut hash = blake3::Hasher::new();
            let len = io::copy(&mut file.take(limit + 1), &mut hash)?;
            if len > limit {
                return Err(io::ErrorKind::InvalidData.into());
            }
            fingerprint.content = Some(ContentFingerprint {
                len,
                hash: hash.finalize(),
            });
            Ok((fingerprint.id, path, fingerprint))
        });
        self.observe(result)
    }

    /// Prevents cache reuse when the importer observed an input outside the recorded streams,
    /// such as an optional reference that failed before opening a file.
    pub fn invalidate_observations(&self) {
        if let Some(recorder) = &self.recorder {
            recorder.invalidate();
        }
    }

    pub(super) fn resolve_relative(&self, relative: &str) -> io::Result<AssetId> {
        let result = (|| {
            if relative.len() > MAX_DEPENDENCY_PATH_BYTES {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            let (parent, _) = self.source.entry.rsplit_once('/').unwrap_or(("", ""));
            let mut parts: Vec<_> = parent.split_terminator('/').collect();
            for part in relative.split('/') {
                match part {
                    "." => {}
                    ".." => {
                        parts.pop().ok_or(io::ErrorKind::PermissionDenied)?;
                    }
                    _ => {
                        VfsPath::new(part)?;
                        parts.push(part);
                    }
                }
            }
            let path = self.source.path(&parts.join("/"))?;
            let (_, fingerprint) = self.source.inspect(self.source.record(&path)?)?;
            Ok((fingerprint.id, path, fingerprint))
        })();
        self.observe(result)
    }

    pub(super) fn read_id(&self, id: AssetId, limit: usize) -> io::Result<Vec<u8>> {
        let result = self
            .source
            .database
            .record_for_stable_id(id.into())
            .ok_or(io::ErrorKind::NotFound.into())
            .and_then(|record| self.read_record(record, limit));
        self.observe(result)
    }

    fn read_record(
        &self,
        record: &AssetRecord,
        limit: usize,
    ) -> io::Result<(Vec<u8>, AssetSourcePath, DependencyFingerprint)> {
        let (file, mut fingerprint) = self.source.inspect(record)?;
        let bytes = read_bounded(file, limit as u64)?;
        fingerprint.content = Some(ContentFingerprint {
            len: bytes.len() as u64,
            hash: blake3::hash(&bytes),
        });
        Ok((bytes, record.path().clone(), fingerprint))
    }

    fn observe<T>(
        &self,
        result: io::Result<(T, AssetSourcePath, DependencyFingerprint)>,
    ) -> io::Result<T> {
        match result {
            Ok((value, path, fingerprint)) => {
                if let Some(recorder) = &self.recorder {
                    recorder.record(path, fingerprint);
                }
                Ok(value)
            }
            Err(error) => {
                self.invalidate_observations();
                Err(error)
            }
        }
    }

    #[cfg(feature = "cook")]
    pub(crate) fn scope_prefix(&self) -> &str {
        self.source
            .scope
            .prefix()
            .map_or("", AssetSourcePath::as_str)
    }

    #[cfg(any(feature = "cook", feature = "runtime"))]
    pub(super) fn record_to(&mut self, recorder: DependencyRecorder) {
        self.recorder = Some(recorder);
    }

    #[cfg(any(feature = "cook", feature = "runtime"))]
    pub(super) fn matches(&self, manifest: &DependencyManifest) -> bool {
        manifest.iter().all(|(path, fingerprint)| {
            self.source
                .matches_input(path, *fingerprint)
                .is_ok_and(|matches| matches)
        })
    }
}

impl ScopedSource {
    fn path(&self, path: &str) -> io::Result<AssetSourcePath> {
        VfsPath::new(path)?;
        let path = AssetPath::new(path).map_err(io::Error::other)?;
        let path = self.scope.resolve(&path);
        if path.as_str().len() > MAX_DEPENDENCY_PATH_BYTES {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Ok(path)
    }

    fn record(&self, path: &AssetSourcePath) -> io::Result<&AssetRecord> {
        self.database
            .record_for_path(path)
            .ok_or(io::ErrorKind::NotFound.into())
    }

    fn inspect(&self, record: &AssetRecord) -> io::Result<(File, DependencyFingerprint)> {
        let path = record.path();
        if self.scope.relative_path(path).is_none() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let (file, sidecar) = open_indexed_source(&self.directory, record)?;
        let id = AssetId::try_from(sidecar.id()).map_err(io::Error::other)?;
        Ok((
            file,
            DependencyFingerprint {
                id,
                meta: blake3::hash(sidecar.as_ron().as_bytes()),
                content: None,
            },
        ))
    }

    #[cfg(any(feature = "cook", feature = "runtime"))]
    fn matches_input(
        &self,
        path: &AssetSourcePath,
        expected: DependencyFingerprint,
    ) -> io::Result<bool> {
        let (file, actual) = self.inspect(self.record(path)?)?;
        if actual.id != expected.id || actual.meta != expected.meta {
            return Ok(false);
        }
        let Some(content) = expected.content else {
            return Ok(true);
        };
        if file.metadata()?.len() != content.len {
            return Ok(false);
        }
        let mut hash = blake3::Hasher::new();
        let copied = io::copy(&mut file.take(content.len.saturating_add(1)), &mut hash)?;
        Ok(copied == content.len && hash.finalize() == content.hash)
    }
}

#[derive(Default)]
struct RecordedDependencies {
    manifest: DependencyManifest,
    incomplete: bool,
}

#[derive(Clone, Default)]
pub(super) struct DependencyRecorder(Arc<Mutex<RecordedDependencies>>);

impl DependencyRecorder {
    fn record(&self, path: AssetSourcePath, fingerprint: DependencyFingerprint) {
        let mut active = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if active.incomplete {
            return;
        }
        let manifest = &mut active.manifest;
        if let Some(previous) = manifest.get_mut(&path) {
            if previous.id != fingerprint.id
                || previous.meta != fingerprint.meta
                || (previous.content.is_some()
                    && fingerprint.content.is_some()
                    && previous.content != fingerprint.content)
            {
                active.incomplete = true;
            } else if fingerprint.content.is_some() {
                previous.content = fingerprint.content;
            }
        } else if manifest.len() < MAX_DEPENDENCIES
            && path.as_str().len() <= MAX_DEPENDENCY_PATH_BYTES
        {
            manifest.insert(path, fingerprint);
        } else {
            active.incomplete = true;
        }
    }

    fn invalidate(&self) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .incomplete = true;
    }

    #[cfg(any(feature = "cook", feature = "runtime"))]
    pub(super) fn finish(&self) -> Option<DependencyManifest> {
        let mut active = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let complete = !std::mem::replace(&mut active.incomplete, true);
        let manifest = std::mem::take(&mut active.manifest);
        drop(active);
        complete.then_some(manifest)
    }
}

#[cfg(all(test, any(feature = "cook", feature = "runtime")))]
mod tests {
    use std::fs;

    use super::*;
    use crate::AssetScanMode;

    const COMPANION: &str = "materials/paint.mtl";

    fn project() -> (tempfile::TempDir, ImportDependencyIo, DependencyRecorder) {
        let root = tempfile::tempdir().unwrap();
        let scope = AssetSourcePath::new("models").unwrap();
        let entry = AssetSourcePath::new("models/shape.obj").unwrap();
        fs::create_dir_all(root.path().join("models/materials")).unwrap();
        fs::write(root.path().join(entry.as_str()), b"entry").unwrap();
        fs::write(root.path().join("models").join(COMPANION), b"used").unwrap();
        let database = ProjectAssetDatabase::scan(
            root.path(),
            std::slice::from_ref(&scope),
            AssetScanMode::Discover,
        )
        .unwrap();
        let directory = DirAssetSource::new(root.path()).unwrap();
        let source = ProjectAssetSource::new(&directory, &database);
        let mut io =
            ImportDependencyIo::new(&source, AssetPathScope::under(scope), &entry).unwrap();
        let recorder = DependencyRecorder::default();
        io.record_to(recorder.clone());
        (root, io, recorder)
    }

    #[test]
    fn dependency_path_limit_includes_the_asset_root_prefix() {
        let (_root, io, _) = project();
        let length = MAX_DEPENDENCY_PATH_BYTES - "models/".len();
        let valid = "a".repeat(length);
        assert_eq!(
            io.source.path(&valid).unwrap().as_str().len(),
            MAX_DEPENDENCY_PATH_BYTES
        );
        let beyond = format!("{valid}a");
        assert_eq!(
            io.source.path(&beyond).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn fingerprint_describes_the_returned_snapshot_after_replacement() {
        let (root, io, recorder) = project();
        let bytes = io.read_path(COMPANION, 4).unwrap();

        let path = root.path().join("models").join(COMPANION);
        fs::rename(&path, path.with_file_name("old.mtl")).unwrap();
        fs::write(&path, b"edit").unwrap();
        assert_eq!(bytes, b"used");
        let manifest = recorder.finish().unwrap();
        assert_eq!(manifest.len(), 1);
        assert_eq!(
            manifest["models/materials/paint.mtl"].content,
            Some(ContentFingerprint {
                len: 4,
                hash: blake3::hash(b"used"),
            })
        );
        assert!(!io.matches(&manifest));
        fs::write(path, bytes).unwrap();
        assert!(io.matches(&manifest));
    }

    #[test]
    fn failed_lookups_cannot_publish_a_manifest() {
        let (_root, io, recorder) = project();
        assert_eq!(
            io.read_path("missing.mtl", 4).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert!(recorder.finish().is_none());
    }

    #[test]
    fn an_invalid_sidecar_is_rejected_before_any_payload_is_delivered() {
        let (root, io, recorder) = project();
        fs::write(
            root.path().join("models").join(format!("{COMPANION}.meta")),
            b"bad",
        )
        .unwrap();
        assert!(io.read_path(COMPANION, 4).is_err());
        assert!(recorder.finish().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn companion_opens_reject_final_and_intermediate_symlinks() {
        use std::os::unix::fs::symlink;

        let (root, io, _) = project();
        let models = root.path().join("models");
        let companion = models.join(COMPANION);
        fs::rename(&companion, models.join("real.mtl")).unwrap();
        symlink("../real.mtl", &companion).unwrap();
        assert!(io.read_path(COMPANION, 64).is_err());

        let materials = models.join("materials");
        let moved = root.path().join("moved");
        fs::rename(&materials, &moved).unwrap();
        fs::remove_file(moved.join("paint.mtl")).unwrap();
        fs::write(moved.join("paint.mtl"), b"outside the asset scope").unwrap();
        symlink(&moved, &materials).unwrap();
        assert!(io.read_path(COMPANION, 64).is_err());
        assert!(io.read_path("../moved/paint.mtl", 64).is_err());
    }
}
