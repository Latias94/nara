use std::{
    collections::BTreeMap,
    fs::File,
    io,
    sync::{Arc, Mutex, PoisonError},
};

#[cfg(any(feature = "cook", feature = "runtime"))]
use std::io::Read;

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

pub(crate) type DependencyManifest = BTreeMap<AssetSourcePath, DependencyFingerprint>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DependencyFingerprint {
    pub(crate) id: AssetId,
    pub(crate) meta: blake3::Hash,
    pub(crate) content: Option<ContentFingerprint>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ContentFingerprint {
    pub(crate) len: u64,
    pub(crate) hash: blake3::Hash,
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
                if let Some(recorder) = &self.recorder {
                    recorder.invalidate();
                }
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
        if path.len() > MAX_DEPENDENCY_PATH_BYTES {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        VfsPath::new(path)?;
        let path = AssetPath::new(path).map_err(io::Error::other)?;
        Ok(self.scope.resolve(&path))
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

#[derive(Clone)]
pub(super) struct DependencyRecorder(Arc<Mutex<Option<DependencyManifest>>>);

impl Default for DependencyRecorder {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(Some(DependencyManifest::new()))))
    }
}

impl DependencyRecorder {
    fn record(&self, path: AssetSourcePath, fingerprint: DependencyFingerprint) {
        let mut active = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(manifest) = active.as_mut() else {
            return;
        };
        if let Some(previous) = manifest.get_mut(&path) {
            if previous.id != fingerprint.id
                || previous.meta != fingerprint.meta
                || (previous.content.is_some()
                    && fingerprint.content.is_some()
                    && previous.content != fingerprint.content)
            {
                *active = None;
            } else if fingerprint.content.is_some() {
                previous.content = fingerprint.content;
            }
        } else if manifest.len() < MAX_DEPENDENCIES
            && path.as_str().len() <= MAX_DEPENDENCY_PATH_BYTES
        {
            manifest.insert(path, fingerprint);
        } else {
            *active = None;
        }
    }

    fn invalidate(&self) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    #[cfg(any(feature = "cook", feature = "runtime"))]
    pub(super) fn finish(&self) -> Option<DependencyManifest> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}
