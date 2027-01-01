//! Disk baselines shared by standalone sessions and the multi-tab workspace.

use std::{
    fs::{self, File},
    io::{self, Read as _, Write as _},
};

use nara_scene::authoring::document_digest;

use super::lock::{
    self as document_lock, DocumentLockError, DocumentLockSet, document_name, document_parent,
};
pub(super) use nara_core::fs::FileIdentity;
use nara_core::fs::open_nofollow_options as open_options;

pub(super) const DOCUMENT_BYTE_LIMIT: u64 = 64 * 1024 * 1024;

use super::*;

// A staged file can still fail to publish. After rename, a failed sync is
// evidence about durability only, never permission to undo publication.
pub(crate) enum Publication {
    ScenePublished(io::Error),
    DirSynced,
}

#[cfg(test)]
thread_local! {
    pub(super) static FAIL_SCENE_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

impl Publication {
    fn sync(target: &Path) -> Self {
        #[cfg(test)]
        if FAIL_SCENE_SYNC.replace(false) {
            return Self::ScenePublished(io::Error::other("injected scene directory sync failure"));
        }
        match nara_core::vfs::sync_parent_directory(target) {
            Ok(()) => Self::DirSynced,
            Err(error) => Self::ScenePublished(error),
        }
    }

    pub(crate) fn warning(self, path: &Path) -> Option<String> {
        match self {
            Self::DirSynced => None,
            Self::ScenePublished(error) => Some(format!(
                "Published {} but durability is uncertain. Directory sync failed: {error}",
                path.display()
            )),
        }
    }
}

pub(super) enum DiskReload {
    Unchanged,
    Relocated(PathBuf, Option<FileIdentity>),
    Adopt(Box<EditorDocument>),
}

struct PreparedDiskReload {
    reload: DiskReload,
    conflict: Option<PathBuf>,
    lock: Option<DocumentLock>,
}

impl DiskReload {
    pub(super) fn scene(&self) -> Option<&SceneDocument> {
        match self {
            Self::Adopt(disk) => Some(&disk.scene),
            _ => None,
        }
    }

    pub(super) fn publish(self, document: &mut EditorDocument) -> bool {
        match self {
            Self::Unchanged => false,
            Self::Relocated(path, identity) => {
                document.path = Some(path);
                document.disk_identity = identity;
                false
            }
            Self::Adopt(disk) => {
                let changed = document.baseline_hash != disk.baseline_hash;
                document.path = disk.path;
                document.baseline_hash = disk.baseline_hash;
                document.saved_scene = disk.saved_scene;
                document.disk_identity = disk.disk_identity;
                changed
            }
        }
    }
}

impl EditorDocument {
    fn set_saved(&mut self, path: PathBuf, digest: [u8; 32], identity: FileIdentity) {
        self.path = Some(path);
        self.baseline_hash = Some(digest);
        self.saved_scene = Some(Arc::new(self.scene.clone()));
        self.disk_identity = Some(identity);
        self.reload_conflict = None;
    }

    #[cfg(test)]
    pub(super) fn check_baseline(&self) -> Result<(), EditorError> {
        let locks = lock_documents(self.path(), DocumentLock::deadline())?;
        self.check_locked_baseline(&locks)
    }

    pub(super) fn check_locked_baseline(&self, locks: &DocumentLockSet) -> Result<(), EditorError> {
        if let (Some(path), Some(expected)) = (self.path(), self.baseline_hash) {
            let lock = locks.get(path).ok_or(EditorError::NoPath)?;
            verify_version(path, lock.target(), expected, None).map_err(|error| {
                if missing_file(&error) {
                    conflict(path)
                } else {
                    error
                }
            })?;
        }
        Ok(())
    }
}

fn conflict(path: &Path) -> EditorError {
    EditorError::ExternalModification(path.to_owned())
}

fn disk_io(path: &Path, source: io::Error) -> EditorError {
    SceneDocumentError::Io {
        path: path.to_owned(),
        source,
    }
    .into()
}

pub(super) fn lock_documents<'a>(
    paths: impl IntoIterator<Item = &'a Path>,
    deadline: std::time::Instant,
) -> Result<DocumentLockSet, EditorError> {
    DocumentLockSet::acquire_until(paths, deadline).map_err(|(path, error)| lock_error(path, error))
}

fn lock_error(path: &Path, error: DocumentLockError) -> EditorError {
    match error {
        DocumentLockError::Link => conflict(path),
        DocumentLockError::Io(source) => disk_io(path, source),
    }
}

/// Scene operations on the same guard used by animation asset writers.
pub(crate) trait SceneDocumentLock: Sized {
    fn acquire(path: &Path) -> Result<Self, EditorError>;
    fn read_scene(
        &self,
        path: &Path,
        schemas: &[ComponentSchema],
    ) -> Result<SceneDocument, EditorError>;
    fn replace_document(
        &self,
        path: &Path,
        baseline: &EditorDocument,
        scene: &SceneDocument,
        schemas: &[ComponentSchema],
    ) -> Result<Publication, EditorError>;
}

impl SceneDocumentLock for DocumentLock {
    fn acquire(path: &Path) -> Result<Self, EditorError> {
        Self::lock_exclusive(path).map_err(|error| lock_error(path, error))
    }

    fn read_scene(
        &self,
        path: &Path,
        schemas: &[ComponentSchema],
    ) -> Result<SceneDocument, EditorError> {
        read_scene(path, self.target(), schemas).map(|(scene, _, _)| scene)
    }

    fn replace_document(
        &self,
        path: &Path,
        baseline: &EditorDocument,
        scene: &SceneDocument,
        schemas: &[ComponentSchema],
    ) -> Result<Publication, EditorError> {
        let digest = baseline.baseline_hash.ok_or(EditorError::NoPath)?;
        let (original, identity) =
            verify_version(path, self.target(), digest, baseline.disk_identity)?;
        let staging = stage_document(scene, self.target(), schemas)?;
        self.publish_existing(path, staging.file, original, identity, digest)?;
        Ok(Publication::sync(self.target()))
    }
}

pub(super) trait ReadLockedDocument {
    fn read(&self, path: &Path, schemas: &[ComponentSchema])
    -> Result<EditorDocument, EditorError>;
}

impl ReadLockedDocument for DocumentLock {
    fn read(
        &self,
        path: &Path,
        schemas: &[ComponentSchema],
    ) -> Result<EditorDocument, EditorError> {
        read_document(path, self.target(), schemas)
    }
}

/// File contents are published. Only a directory sync can retire this obligation.
pub(super) struct Renamed(PathBuf);

trait PublishLockedDocument {
    fn check_prepared(&self, disk: &EditorDocument, path: &Path) -> Result<(), EditorError>;
    fn publish_existing(
        &self,
        path: &Path,
        staging: tempfile::NamedTempFile,
        original: File,
        identity: FileIdentity,
        digest: [u8; 32],
    ) -> Result<Renamed, EditorError>;
}

impl PublishLockedDocument for DocumentLock {
    fn check_prepared(&self, disk: &EditorDocument, path: &Path) -> Result<(), EditorError> {
        if let Some(digest) = disk.baseline_hash {
            verify_version(path, self.target(), digest, disk.disk_identity).map_err(|error| {
                if missing_file(&error) {
                    conflict(path)
                } else {
                    error
                }
            })?;
        }
        Ok(())
    }

    fn publish_existing(
        &self,
        path: &Path,
        staging: tempfile::NamedTempFile,
        original: File,
        identity: FileIdentity,
        digest: [u8; 32],
    ) -> Result<Renamed, EditorError> {
        let verified =
            verify_version(path, self.target(), digest, Some(identity)).map_err(|error| {
                if missing_file(&error) {
                    conflict(path)
                } else {
                    error
                }
            })?;
        drop(verified);
        drop(original);
        staging
            .persist(self.target())
            .map_err(|error| disk_io(path, error.error))?;
        Ok(Renamed(self.target().to_owned()))
    }
}

pub(super) fn open_document(
    path: &Path,
    schemas: &[ComponentSchema],
) -> Result<EditorDocument, EditorError> {
    read_document(path, path, schemas)
}

fn read_document(
    path: &Path,
    target: &Path,
    schemas: &[ComponentSchema],
) -> Result<EditorDocument, EditorError> {
    let (scene, digest, identity) = read_scene(path, target, schemas)?;
    let mut document = EditorDocument::new(scene)?;
    document.set_saved(path.to_owned(), digest, identity);
    Ok(document)
}

pub(super) fn read_scene(
    path: &Path,
    target: &Path,
    schemas: &[ComponentSchema],
) -> Result<(SceneDocument, [u8; 32], FileIdentity), EditorError> {
    let (file, identity) = open_regular(path, target)?;
    let bytes = read_bytes(path, &file)?;
    check_identity(path, target, identity)?;
    let digest = document_digest(&bytes);
    let text = std::str::from_utf8(&bytes)
        .map_err(|error| disk_io(path, io::Error::new(io::ErrorKind::InvalidData, error)))?;
    Ok((
        SceneDocument::parse_authoring_draft_with(text, schemas)?,
        digest,
        identity,
    ))
}

pub(super) fn verify_version(
    path: &Path,
    target: &Path,
    expected: [u8; 32],
    identity: Option<FileIdentity>,
) -> Result<(File, FileIdentity), EditorError> {
    let (file, actual) = open_regular(path, target)?;
    if identity.is_some_and(|expected| expected != actual) {
        return Err(conflict(path));
    }
    let bytes = read_bytes(path, &file).map_err(|error| match error {
        EditorError::Scene(SceneDocumentError::Io { source, .. })
            if source.kind() == io::ErrorKind::FileTooLarge =>
        {
            conflict(path)
        }
        error => error,
    })?;
    if document_digest(&bytes) != expected {
        return Err(conflict(path));
    }
    check_identity(path, target, actual)?;
    Ok((file, actual))
}

fn check_identity(path: &Path, target: &Path, expected: FileIdentity) -> Result<(), EditorError> {
    match open_regular(path, target) {
        Ok((_, actual)) if actual == expected => Ok(()),
        Ok(_) => Err(conflict(path)),
        Err(error) if missing_file(&error) => Err(conflict(path)),
        Err(error) => Err(error),
    }
}

fn read_bytes(path: &Path, file: &File) -> Result<Vec<u8>, EditorError> {
    let too_large = || disk_io(path, io::ErrorKind::FileTooLarge.into());
    if file.metadata().map_err(|error| disk_io(path, error))?.len() > DOCUMENT_BYTE_LIMIT {
        return Err(too_large());
    }
    let mut bytes = Vec::new();
    file.take(DOCUMENT_BYTE_LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| disk_io(path, error))?;
    if bytes.len() as u64 > DOCUMENT_BYTE_LIMIT {
        return Err(too_large());
    }
    Ok(bytes)
}

fn open_regular(path: &Path, target: &Path) -> Result<(File, FileIdentity), EditorError> {
    regular_metadata(path, target)?;
    let file = open_options()
        .read(true)
        .open(target)
        .map_err(|error| disk_io(path, error))?;
    check_regular(
        path,
        &file.metadata().map_err(|error| disk_io(path, error))?,
    )?;
    let identity = FileIdentity::of(&file).map_err(|error| disk_io(path, error))?;
    Ok((file, identity))
}

pub(in crate::document) fn regular_metadata(
    path: &Path,
    target: &Path,
) -> Result<fs::Metadata, EditorError> {
    let metadata = target
        .symlink_metadata()
        .map_err(|error| disk_io(path, error))?;
    check_regular(path, &metadata)?;
    Ok(metadata)
}

fn check_regular(path: &Path, metadata: &fs::Metadata) -> Result<(), EditorError> {
    document_lock::check_regular(metadata).map_err(|error| lock_error(path, error))
}

fn missing_file(error: &EditorError) -> bool {
    matches!(error, EditorError::Scene(SceneDocumentError::Io { source, .. })
        if source.kind() == io::ErrorKind::NotFound)
}

impl EditorSession {
    pub(super) fn plan_disk_reload(
        &self,
        mut disk: EditorDocument,
        accept_disk: bool,
    ) -> Result<DiskReload, EditorError> {
        if self.is_dirty() && !accept_disk {
            if let Some(path) = disk.path {
                if disk.baseline_hash != self.document.baseline_hash {
                    return Err(EditorError::ExternalModification(path));
                }
                if self.document.path() != Some(&path) {
                    return Ok(DiskReload::Relocated(path, disk.disk_identity));
                }
            }
            if disk.scene.id != self.document.scene.id {
                return Err(EditorError::ReloadedDocumentId);
            }
            return Ok(DiskReload::Unchanged);
        }
        if disk.scene.id != self.document.scene.id {
            return Err(EditorError::ReloadedDocumentId);
        }
        if disk.baseline_hash == self.document.baseline_hash
            && disk.scene == self.document.scene
            && disk.saved_scene == self.document.saved_scene
        {
            return Ok(match disk.path.take() {
                Some(path) if self.document.path() != Some(&path) => {
                    DiskReload::Relocated(path, disk.disk_identity)
                }
                _ => DiskReload::Unchanged,
            });
        }
        Ok(DiskReload::Adopt(Box::new(disk)))
    }

    /// Prepares the reload's Undo entry and rebases pending Redo against the new disk scene.
    pub(super) fn disk_history(
        &self,
        scene: &SceneDocument,
    ) -> Result<CommandHistory, EditorError> {
        let mut history = self.history.clone();
        history.rebase_redo(scene, &self.registry)?;
        history.insert_reload(
            self.document.scene.id,
            ScenePatch::between(&self.document.scene, scene),
        )?;
        Ok(history)
    }

    /// The external scene edit held back by the latest successful source reload, if any.
    pub fn external_reload_conflict(&self) -> Option<&Path> {
        self.document.reload_conflict.as_deref()
    }

    /// Installs externally prepared sources, preserving Undo and the dirty document's save baseline.
    /// A dirty scene conflict is recorded by [`Self::external_reload_conflict`] while validated
    /// prefab replacements are published. A change to the conflict state counts as a reload.
    /// Pending Redo merges compatible fields over the reloaded scene. The command wins when both
    /// edits change the same compatible scalar. Undo restores the reloaded values. Incompatible
    /// payloads or unresolved alias collisions block reload. A pending command that edits an
    /// externally deleted entity is discarded.
    pub fn reload_sources(
        &mut self,
        disk: Option<EditorDocument>,
        replacements: BTreeMap<AssetId, SceneDocument>,
    ) -> Result<bool, EditorError> {
        self.reload_sources_with(disk, replacements, false)
    }

    /// Explicitly adopts the supplied disk version. The discarded working edit is undoable.
    pub fn accept_disk_version(&mut self, disk: EditorDocument) -> Result<bool, EditorError> {
        if self.document.workspace_managed {
            return Err(EditorError::WorkspaceManagedDocument);
        }
        self.reload_sources_with(Some(disk), BTreeMap::new(), true)
    }

    fn reload_sources_with(
        &mut self,
        disk: Option<EditorDocument>,
        replacements: BTreeMap<AssetId, SceneDocument>,
        accept_disk: bool,
    ) -> Result<bool, EditorError> {
        self.require_idle_for_edit()?;
        let PreparedDiskReload {
            reload,
            conflict,
            lock: _lock,
        } = self.prepare_disk_source(disk, accept_disk, DocumentLock::acquire)?;
        let changed_scene = reload
            .scene()
            .filter(|scene| **scene != self.document.scene);
        let scene = changed_scene.unwrap_or(&self.document.scene);
        let mut library = self.prefabs.clone();
        library.extend(replacements);
        if let Some(saved) = reload.scene().or(self.document.saved_scene.as_deref()) {
            prefabs::expand_strict(saved, self.asset_id, &library, &self.registry)?;
        }
        let changed = changed_scene.is_some() || self.prefabs != library;
        if changed {
            let expanded = prefabs::expand_preview(scene, &library, &self.registry)?;
            let history = match changed_scene {
                Some(scene) => self.disk_history(scene)?,
                None => self.history.clone(),
            };
            validate_reload_history(scene, &history, &library, &self.registry)?;
            self.projection = SceneProjection::admitted(expanded);
            self.prefabs = library;
            self.history = history;
            if let Some(scene) = changed_scene {
                self.document.scene = scene.clone();
            }
            self.advance_revision();
            self.prune_selection();
        }
        if reload.scene().is_some() {
            self.saved_revision = Some(self.history.revision());
        }
        let conflict_changed = self.document.reload_conflict != conflict;
        self.document.reload_conflict = conflict;
        let old_path = self.document.path.clone();
        let published = reload.publish(&mut self.document);
        if old_path != self.document.path {
            self.refresh_autosave_path();
        }
        Ok(published || changed || conflict_changed)
    }

    /// Stages a replacement session only when its authored cut, baseline, or conflict changed.
    /// The caller validates all projections against the same prefab sources before publishing.
    pub(super) fn stage_disk_source(
        &self,
        disk: EditorDocument,
        locks: &DocumentLockSet,
    ) -> Result<Option<Self>, EditorError> {
        let prepared = self.prepare_disk_source(Some(disk), false, |path| {
            locks.get(path).cloned().ok_or(EditorError::NoPath)
        })?;
        self.stage_reload(prepared.reload, prepared.conflict)
    }

    pub(super) fn stage_reload(
        &self,
        reload: DiskReload,
        conflict: Option<PathBuf>,
    ) -> Result<Option<Self>, EditorError> {
        if matches!(reload, DiskReload::Unchanged) && self.document.reload_conflict == conflict {
            return Ok(None);
        }
        let mut staged = self.stage_edit();
        if let Some(scene) = reload.scene() {
            if *scene != self.document.scene {
                staged.history = self.disk_history(scene)?;
                staged.document.scene.clone_from(scene);
            }
            staged.saved_revision = Some(staged.history.revision());
        }
        staged.document.reload_conflict = conflict;
        reload.publish(&mut staged.document);
        if staged.document.path != self.document.path {
            staged.refresh_autosave_path();
        }
        staged.advance_revision();
        Ok(Some(staged))
    }

    fn prepare_disk_source(
        &self,
        disk: Option<EditorDocument>,
        accept_disk: bool,
        acquire: impl FnOnce(&Path) -> Result<DocumentLock, EditorError>,
    ) -> Result<PreparedDiskReload, EditorError> {
        let path = disk
            .as_ref()
            .and_then(EditorDocument::path)
            .map(Path::to_owned);
        let locked = path.as_deref().map(acquire).transpose();
        let result = match (&locked, disk) {
            (Err(EditorError::ExternalModification(path)), _) => Err(conflict(path)),
            (Err(_), _) => return Err(locked.err().expect("lock error")),
            (Ok(lock), Some(disk)) => (|| {
                if let Some((path, lock)) = path.as_deref().zip(lock.as_ref()) {
                    lock.check_prepared(&disk, path)?;
                }
                self.plan_disk_reload(disk, accept_disk)
            })(),
            (Ok(_), None) => Ok(DiskReload::Unchanged),
        };
        let (reload, conflict) = match result {
            Ok(reload) => (
                reload,
                path.is_none()
                    .then(|| self.document.reload_conflict.clone())
                    .flatten(),
            ),
            Err(EditorError::ExternalModification(path)) if self.is_dirty() && !accept_disk => {
                (DiskReload::Unchanged, Some(path))
            }
            Err(error) => return Err(error),
        };
        Ok(PreparedDiskReload {
            reload,
            conflict,
            lock: locked.ok().flatten(),
        })
    }

    /// A published save can have uncertain crash durability. The next successful
    /// save replaces this warning, including when saving through a workspace.
    pub fn last_save_warning(&self) -> Option<&str> {
        self.save_warning.as_deref()
    }

    pub fn save(&mut self) -> Result<(), EditorError> {
        self.poll_gizmo_lease();
        let path = self.document.path.clone().ok_or(EditorError::NoPath)?;
        self.save_as(path)
    }

    pub fn save_as(&mut self, path: impl AsRef<Path>) -> Result<(), EditorError> {
        self.require_unmanaged()?;
        self.require_idle_for_edit()?;
        let journal = super::journal::Journal::guard_path(path.as_ref())?;
        let deadline = journal
            .as_ref()
            .map_or_else(DocumentLock::deadline, |j| j.deadline);
        let locks = lock_documents([path.as_ref()], deadline)?;
        self.save_as_admitted(
            path.as_ref(),
            None,
            locks.get(path.as_ref()).ok_or(EditorError::NoPath)?,
        )
        .map(drop)
    }

    pub(super) fn save_as_admitted(
        &mut self,
        path: &Path,
        staged: Option<StagedDocument>,
        lock: &DocumentLock,
    ) -> Result<Option<Renamed>, EditorError> {
        self.require_idle_for_edit()?;
        let existing = match self.document.baseline_hash {
            Some(digest) => match verify_version(path, lock.target(), digest, None) {
                Ok((file, identity)) => Some((file, identity, digest)),
                Err(error)
                    if missing_file(&error)
                        && !self
                            .document
                            .path()
                            .is_some_and(|current| same_target_path(current, path)) =>
                {
                    None
                }
                Err(error) => return Err(error),
            },
            None => None,
        };
        if existing.is_none() {
            match lock.target().symlink_metadata() {
                Ok(_) => return Err(conflict(path)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(disk_io(path, error)),
            }
        }
        let journaled = staged.is_some();
        let staging = match staged {
            Some(staging) => staging,
            None => self.stage_new_admitted(lock.target())?,
        };
        let published = if let Some((file, identity, digest)) = existing {
            // Keep the original file alive during staging so its identity cannot be recycled.
            lock.publish_existing(path, staging.file, file, identity, digest)?
        } else {
            persist_new(path, lock.target(), staging.file).map_err(|error| match error {
                EditorError::Scene(SceneDocumentError::Io { source, .. })
                    if source.kind() == io::ErrorKind::AlreadyExists =>
                {
                    conflict(path)
                }
                error => error,
            })?
        };
        self.record_save(path, staging.digest, staging.identity);
        if journaled {
            return Ok(Some(published));
        }
        self.confirm_publication(published);
        self.finish_saved_autosave();
        Ok(None)
    }

    /// Saves to a new path, failing when another file already owns that name.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub fn save_new(&mut self, path: &Path) -> Result<(), EditorError> {
        self.poll_gizmo_lease();
        let _journal = super::journal::Journal::guard_path(path)?;
        let staging = self.stage_new(path)?;
        let lock = DocumentLock::acquire(path)?;
        self.publish_new_locked(path, staging, &lock)
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub(crate) fn stage_new(&self, path: &Path) -> Result<StagedDocument, EditorError> {
        self.require_unmanaged()?;
        self.stage_new_admitted(path)
    }

    pub(crate) fn require_unmanaged(&self) -> Result<(), EditorError> {
        if self.document.workspace_managed {
            return Err(EditorError::WorkspaceManagedDocument);
        }
        Ok(())
    }

    pub(crate) fn stage_new_admitted(&self, path: &Path) -> Result<StagedDocument, EditorError> {
        self.require_idle()?;
        prefabs::expand_strict(
            &self.document.scene,
            self.asset_id,
            &self.prefabs,
            &self.registry,
        )?;
        stage_document(
            &self.document.scene,
            path,
            self.registry.draft_catalog().components(),
        )
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub(crate) fn publish_new_locked(
        &mut self,
        path: &Path,
        staging: StagedDocument,
        lock: &DocumentLock,
    ) -> Result<(), EditorError> {
        let published = persist_new(path, lock.target(), staging.file)?;
        self.record_save(path, staging.digest, staging.identity);
        self.confirm_publication(published);
        self.finish_saved_autosave();
        Ok(())
    }

    fn record_save(&mut self, path: &Path, digest: [u8; 32], identity: FileIdentity) {
        self.fence_autosave();
        self.document.set_saved(path.to_owned(), digest, identity);
        self.saved_revision = Some(self.history.revision());
    }

    pub(super) fn confirm_publication(&mut self, renamed: Renamed) -> bool {
        self.save_warning = Publication::sync(&renamed.0).warning(&renamed.0);
        self.save_warning.is_none()
    }

    pub(super) fn retry_durability(
        &mut self,
        deadline: std::time::Instant,
    ) -> Result<(), EditorError> {
        let path = self.document.path().ok_or(EditorError::NoPath)?;
        let locks = lock_documents([path], deadline)?;
        let target = locks.get(path).ok_or(EditorError::NoPath)?.target();
        verify_version(
            path,
            target,
            self.document.baseline_hash.ok_or(EditorError::NoPath)?,
            self.document.disk_identity,
        )?;
        if self.confirm_publication(Renamed(target.to_owned())) {
            self.finish_saved_autosave();
        }
        Ok(())
    }

    // Preserve recovery data until every member of a journaled save has committed.
    pub(super) fn finish_saved_autosave(&mut self) {
        if self.save_warning.is_some() {
            self.preserve_saved_autosave();
            return;
        }
        self.durability_pending = false;
        if let Err(error) = self.clear_autosave() {
            eprintln!("Could not remove saved scene recovery: {error}");
        }
        self.retained_autosaves.clear();
        self.refresh_autosave_path();
    }
}

fn persist_new(
    path: &Path,
    target: &Path,
    staging: tempfile::NamedTempFile,
) -> Result<Renamed, EditorError> {
    staging
        .persist_noclobber(target)
        .map_err(|error| disk_io(path, error.error))?;
    Ok(Renamed(target.to_owned()))
}

fn validate_reload_history(
    scene: &SceneDocument,
    history: &CommandHistory,
    library: &BTreeMap<AssetId, SceneDocument>,
    registry: &EditorRegistry,
) -> Result<(), EditorError> {
    let (undo, redo) = history.entries.split_at(history.cursor);
    let validate = |scene: &SceneDocument| -> Result<(), EditorError> {
        scene.validate()?;
        prefabs::expand_preview(scene, library, registry)?;
        Ok(())
    };
    let history_error = |error| EditorError::ReloadHistoryConflict(Box::new(error));
    let mut past = scene.clone();
    for entry in undo.iter().rev() {
        entry.patch().apply(&mut past, false);
        validate(&past).map_err(history_error)?;
    }
    let mut future = scene.clone();
    for entry in redo {
        entry.patch().apply(&mut future, true);
        validate(&future).map_err(history_error)?;
    }
    Ok(())
}

pub(super) fn same_target_path(current: &Path, candidate: &Path) -> bool {
    use nara_core::fs::CanonicalPath;
    match (
        CanonicalPath::resolve(current),
        CanonicalPath::resolve(candidate),
    ) {
        (Ok(a), Ok(b)) => a.same_as(&b),
        _ => nara_core::vfs::same_path(current, candidate),
    }
}

pub(crate) struct StagedDocument {
    pub(super) file: tempfile::NamedTempFile,
    pub(super) digest: [u8; 32],
    identity: FileIdentity,
}

fn stage_document(
    scene: &SceneDocument,
    path: &Path,
    schemas: &[ComponentSchema],
) -> Result<StagedDocument, EditorError> {
    let source = scene.to_ron_authoring_draft_for_path(path, schemas)?;
    if source.len() as u64 > DOCUMENT_BYTE_LIMIT {
        return Err(disk_io(path, io::ErrorKind::FileTooLarge.into()));
    }
    let file = stage_new_file(path, source.as_bytes()).map_err(|error| disk_io(path, error))?;
    let identity = FileIdentity::of(file.as_file()).map_err(|error| disk_io(path, error))?;
    Ok(StagedDocument {
        file,
        digest: document_digest(source.as_bytes()),
        identity,
    })
}

fn stage_new_file(path: &Path, bytes: &[u8]) -> io::Result<tempfile::NamedTempFile> {
    document_name(path)?;
    let mut staging = tempfile::NamedTempFile::new_in(document_parent(path))?;
    staging.write_all(bytes)?;
    staging.as_file().sync_all()?;
    Ok(staging)
}

#[cfg(test)]
mod tests;
