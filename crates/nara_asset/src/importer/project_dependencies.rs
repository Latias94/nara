use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, Read},
    num::NonZeroU64,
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
    stream_root: Option<Arc<File>>,
}

struct ScopedSource {
    directory: DirAssetSource,
    database: ProjectAssetDatabase,
    scope: AssetPathScope,
    entry: String,
}

impl ImportDependencyIo {
    /// Per-file byte limit to apply when handing an opened stream to a parser.
    pub const STREAM_BYTE_LIMIT: u64 = DEFAULT_SOURCE_LIMIT as u64;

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
            stream_root: None,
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

    /// Acquires a fixed directory handle before giving the capability to a parser.
    /// The project must control the native tree, including the root's ancestors and mounts,
    /// while the capability is in use. Descendant opens refuse symlinks and reparse points.
    pub fn prepare_streaming(mut self) -> io::Result<Self> {
        let root = ProjectAssetSource::open_indexed_root(&self.source.directory)
            .inspect_err(|_| self.invalidate_observations())?;
        self.stream_root = Some(Arc::new(root));
        Ok(self)
    }

    /// Bounds the path processing, catalogue comparisons, native operations, and construction
    /// performed by [`Self::open_path`] using only the request and frozen catalogue configuration.
    /// The operating system controls the duration of individual native operations.
    #[must_use]
    pub fn open_path_work_bound(&self, path: &str) -> NonZeroU64 {
        let path_len = self.source.scoped_path_len(path);
        if path_len > MAX_DEPENDENCY_PATH_BYTES {
            return NonZeroU64::MIN.saturating_add(63);
        }
        // At most 11 key comparisons per std B-tree node. Its height is bounded by log2(n) + 1.
        let levels = self
            .source
            .database
            .len()
            .checked_ilog2()
            .map_or(0, |n| u64::from(n) + 1);
        // Allow for multiple lexical passes, copying/encoding both filenames, and bounded
        // handle operations per component. Each comparison examines at most the query length.
        let path_actions = path_len as u64 + 6;
        NonZeroU64::MIN.saturating_add(63 + path_actions * (128 + 12 * levels))
    }

    /// Opens a registered asset-root-relative companion after [`Self::prepare_streaming`].
    /// The returned length is a mutable file size hint. The parser must enforce
    /// [`Self::STREAM_BYTE_LIMIT`] and read to actual EOF for a complete observation.
    /// Sidecar validation runs on first read. A failed open, read error, or drop before EOF
    /// makes the import uncacheable.
    pub fn open_path(&self, path: &str) -> io::Result<(impl Read + Send + 'static, u64)> {
        let result = (|| {
            let root = self
                .stream_root
                .as_deref()
                .ok_or(io::ErrorKind::Unsupported)?;
            if self.source.scoped_path_len(path) > MAX_DEPENDENCY_PATH_BYTES {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            let path = self.source.path(path)?;
            let id = AssetId::try_from(self.source.record(&path)?.stable_id())
                .map_err(io::Error::other)?;
            let (file, sidecar) = ProjectAssetSource::open_indexed_pair(root, path.as_str())?;
            let len = file.metadata()?.len();
            let observation = self.recorder.clone().map(|recorder| StreamObservation {
                recorder,
                path,
                hash: blake3::Hasher::new(),
                len: 0,
            });
            Ok((
                DependencyStream {
                    file,
                    sidecar: Some(sidecar),
                    id,
                    meta: None,
                    observation,
                    eof: false,
                },
                len,
            ))
        })();
        result.inspect_err(|_| self.invalidate_observations())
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
    fn scoped_path_len(&self, path: &str) -> usize {
        path.len().saturating_add(
            self.scope
                .prefix()
                .map_or(0, |prefix| prefix.as_str().len() + 1),
        )
    }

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

struct DependencyStream {
    file: File,
    sidecar: Option<File>,
    id: AssetId,
    meta: Option<blake3::Hash>,
    observation: Option<StreamObservation>,
    eof: bool,
}

struct StreamObservation {
    recorder: DependencyRecorder,
    path: AssetSourcePath,
    hash: blake3::Hasher,
    len: u64,
}

impl DependencyStream {
    fn read_chunk(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() || self.eof {
            return Ok(0);
        }
        if let Some(sidecar) = self.sidecar.take() {
            let meta = ProjectAssetSource::read_indexed_meta(sidecar, self.id.into())?;
            self.meta = Some(blake3::hash(meta.as_ron().as_bytes()));
        }
        let meta = self.meta.ok_or(io::ErrorKind::InvalidData)?;
        let count = self.file.read(buffer)?;
        if count == 0 {
            self.eof = true;
            if let Some(observation) = self.observation.take() {
                let content = ContentFingerprint {
                    len: observation.len,
                    hash: observation.hash.finalize(),
                };
                observation.recorder.record(
                    observation.path,
                    DependencyFingerprint {
                        id: self.id,
                        meta,
                        content: Some(content),
                    },
                );
            }
        } else if let Some(observation) = &mut self.observation {
            observation.hash.update(&buffer[..count]);
            observation.len = observation
                .len
                .checked_add(count as u64)
                .ok_or(io::ErrorKind::FileTooLarge)?;
        }
        Ok(count)
    }

    fn invalidate(&mut self) {
        if let Some(observation) = self.observation.take() {
            observation.recorder.invalidate();
        }
    }
}

impl Read for DependencyStream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.read_chunk(buffer).inspect_err(|_| self.invalidate())
    }
}

impl Drop for DependencyStream {
    fn drop(&mut self) {
        self.invalidate();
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
        // An open callback can invalidate an observation. Keep its work independent of the
        // number and size of previously recorded inputs by releasing the map at finalization.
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
        let mut io = ImportDependencyIo::new(&source, AssetPathScope::under(scope), &entry)
            .unwrap()
            .prepare_streaming()
            .unwrap();
        let recorder = DependencyRecorder::default();
        io.record_to(recorder.clone());
        (root, io, recorder)
    }

    #[test]
    fn streamed_fingerprint_describes_the_opened_object_after_replacement() {
        let (root, io, recorder) = project();
        let weight = io.open_path_work_bound(COMPANION);
        let (mut stream, size_hint) = io.open_path(COMPANION).unwrap();
        assert_eq!(size_hint, 4);

        let path = root.path().join("models").join(COMPANION);
        fs::rename(&path, path.with_file_name("old.mtl")).unwrap();
        fs::write(&path, b"edit").unwrap();
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).unwrap();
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
        assert_eq!(io.open_path_work_bound(COMPANION), weight);
    }

    #[test]
    fn abandoned_streams_and_failed_lookups_cannot_publish_a_manifest() {
        let (_root, io, recorder) = project();
        let (mut stream, _) = io.open_path(COMPANION).unwrap();
        assert_eq!(stream.read(&mut []).unwrap(), 0);
        stream.read_exact(&mut [0; 4]).unwrap();
        drop(stream);
        assert!(recorder.finish().is_none());

        let (_root, io, recorder) = project();
        assert_eq!(
            io.open_path("missing.mtl").err().unwrap().kind(),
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
        let (mut stream, _) = io.open_path(COMPANION).unwrap();
        let mut byte = [0];
        assert!(stream.read(&mut byte).is_err());
        assert_eq!(byte, [0]);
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
        assert!(io.open_path(COMPANION).is_err());

        let materials = models.join("materials");
        let moved = root.path().join("moved");
        fs::rename(&materials, &moved).unwrap();
        fs::remove_file(moved.join("paint.mtl")).unwrap();
        fs::write(moved.join("paint.mtl"), b"outside the asset scope").unwrap();
        symlink(&moved, &materials).unwrap();
        assert!(io.open_path(COMPANION).is_err());
        assert!(io.open_path("../moved/paint.mtl").is_err());
    }
}
