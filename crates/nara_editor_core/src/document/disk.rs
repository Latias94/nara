//! Disk baselines shared by standalone sessions and the multi-tab workspace.

use std::io;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use std::io::Write as _;

use nara_scene::authoring::{document_digest, read_document_digest};

use super::*;

pub(super) enum DiskReload {
    Unchanged,
    Relocated(PathBuf),
    Adopt(EditorDocument),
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
            Self::Relocated(path) => {
                document.path = Some(path);
                false
            }
            Self::Adopt(disk) => {
                let changed = document.baseline_hash != disk.baseline_hash;
                document.path = disk.path;
                document.baseline_hash = disk.baseline_hash;
                document.saved_scene = disk.saved_scene;
                changed
            }
        }
    }
}

impl EditorDocument {
    pub(super) fn set_saved(&mut self, path: PathBuf, digest: [u8; 32]) {
        self.path = Some(path);
        self.baseline_hash = Some(digest);
        self.saved_scene = Some(Arc::new(self.scene.clone()));
    }

    fn needs_new_file(&self, path: &Path) -> Result<bool, EditorError> {
        let Some(expected) = self.baseline_hash else {
            return Ok(true);
        };
        match check_disk_digest(path, expected) {
            Ok(()) => Ok(false),
            Err(error)
                if missing_file(&error)
                    && !self
                        .path()
                        .is_some_and(|current| same_target_path(current, path)) =>
            {
                Ok(true)
            }
            Err(error) => Err(error),
        }
    }

    pub(super) fn check_baseline(&self) -> Result<(), EditorError> {
        if let (Some(path), Some(expected)) = (self.path(), self.baseline_hash) {
            check_disk_digest(path, expected).map_err(|error| {
                if missing_file(&error) {
                    EditorError::ExternalModification(path.to_owned())
                } else {
                    error
                }
            })?;
        }
        Ok(())
    }
}

fn check_disk_digest(path: &Path, expected: [u8; 32]) -> Result<(), EditorError> {
    let conflict = || EditorError::ExternalModification(path.to_owned());
    match read_document_digest(path) {
        Ok(found) if found == expected => Ok(()),
        Ok(_) => Err(conflict()),
        Err(SceneDocumentError::Io { source, .. })
            if source.kind() == io::ErrorKind::FileTooLarge =>
        {
            Err(conflict())
        }
        Err(error) => Err(error.into()),
    }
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
        if disk.scene.id != self.document.scene.id {
            return Err(EditorError::ReloadedDocumentId);
        }
        if self.is_dirty() && !accept_disk {
            if let Some(path) = disk.path {
                if disk.baseline_hash != self.document.baseline_hash {
                    return Err(EditorError::ExternalModification(path));
                }
                if self.document.path() != Some(&path) {
                    return Ok(DiskReload::Relocated(path));
                }
            }
            return Ok(DiskReload::Unchanged);
        }
        if disk.baseline_hash == self.document.baseline_hash
            && disk.scene == self.document.scene
            && disk.saved_scene == self.document.saved_scene
        {
            return Ok(match disk.path.take() {
                Some(path) if self.document.path() != Some(&path) => DiskReload::Relocated(path),
                _ => DiskReload::Unchanged,
            });
        }
        Ok(DiskReload::Adopt(disk))
    }

    /// Prepares the Undo entry for an explicitly admitted change in the disk scene.
    pub(super) fn disk_history(&self, scene: &SceneDocument) -> CommandHistory {
        let mut history = self.history.clone();
        history.rebase_redo(scene);
        history.insert_before_redo(ScenePatch::between(&self.document.scene, scene));
        history
    }

    /// Installs externally prepared sources, preserving Undo and the dirty document's save baseline.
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
        self.require_idle()?;
        let reload = disk.map_or(Ok(DiskReload::Unchanged), |disk| {
            self.plan_disk_reload(disk, accept_disk)
        })?;
        let changed_scene = reload
            .scene()
            .filter(|scene| **scene != self.document.scene);
        let scene = changed_scene.unwrap_or(&self.document.scene);
        let mut library = self.prefabs.clone();
        library.extend(replacements);
        let changed = changed_scene.is_some() || self.prefabs != library;
        if changed {
            let expanded = prefabs::expand(scene, &library, &self.registry)?;
            let history = changed_scene
                .map_or_else(|| self.history.clone(), |scene| self.disk_history(scene));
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
        Ok(reload.publish(&mut self.document) || changed)
    }

    pub fn save(&mut self) -> Result<(), EditorError> {
        let path = self.document.path.clone().ok_or(EditorError::NoPath)?;
        self.save_as(path)
    }

    pub fn save_as(&mut self, path: impl AsRef<Path>) -> Result<(), EditorError> {
        if self.document.workspace_managed {
            return Err(EditorError::WorkspaceManagedDocument);
        }
        self.save_as_admitted(path.as_ref())
    }

    pub(super) fn save_as_admitted(&mut self, path: &Path) -> Result<(), EditorError> {
        self.require_idle()?;
        let conflict = || EditorError::ExternalModification(path.to_owned());
        let io_error = |source| SceneDocumentError::Io {
            path: path.to_owned(),
            source,
        };
        let create_new = self.document.needs_new_file(path)?;
        if create_new {
            match path.symlink_metadata() {
                Ok(_) => return Err(conflict()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(io_error(error).into()),
            }
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            return self.save_new_admitted(path).map_err(|error| match error {
                EditorError::Scene(SceneDocumentError::Io { source, .. })
                    if source.kind() == io::ErrorKind::AlreadyExists =>
                {
                    conflict()
                }
                error => error,
            });
        }
        let source = self
            .document
            .scene
            .to_ron_for_path(path, self.registry.catalog().components())?;
        nara_core::vfs::write_atomic(path, source.as_bytes()).map_err(io_error)?;
        self.record_save(path, document_digest(source.as_bytes()));
        Ok(())
    }

    /// Saves to a new path, failing when another file already owns that name.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub fn save_new(&mut self, path: &Path) -> Result<(), EditorError> {
        if self.document.workspace_managed {
            return Err(EditorError::WorkspaceManagedDocument);
        }
        self.save_new_admitted(path)
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    fn save_new_admitted(&mut self, path: &Path) -> Result<(), EditorError> {
        let staging = self.stage_new_admitted(path)?;
        self.publish_new(path, staging)
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub(crate) fn stage_new(&self, path: &Path) -> Result<StagedDocument, EditorError> {
        if self.document.workspace_managed {
            return Err(EditorError::WorkspaceManagedDocument);
        }
        self.stage_new_admitted(path)
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    fn stage_new_admitted(&self, path: &Path) -> Result<StagedDocument, EditorError> {
        self.require_idle()?;
        let source = self
            .document
            .scene
            .to_ron_for_path(path, self.registry.catalog().components())?;
        let file =
            stage_new_file(path, source.as_bytes()).map_err(|source| SceneDocumentError::Io {
                path: path.to_owned(),
                source,
            })?;
        Ok(StagedDocument {
            file,
            digest: document_digest(source.as_bytes()),
        })
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub(crate) fn publish_new(
        &mut self,
        path: &Path,
        staging: StagedDocument,
    ) -> Result<(), EditorError> {
        staging
            .file
            .persist_noclobber(path)
            .map_err(|error| SceneDocumentError::Io {
                path: path.to_owned(),
                source: error.error,
            })?;
        self.record_save(path, staging.digest);
        Ok(())
    }

    fn record_save(&mut self, path: &Path, digest: [u8; 32]) {
        self.document.set_saved(path.to_owned(), digest);
        self.saved_revision = Some(self.history.revision());
    }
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
        prefabs::expand(scene, library, registry)?;
        Ok(())
    };
    let history_error = |error| EditorError::ReloadHistoryConflict(Box::new(error));
    let mut past = scene.clone();
    for entry in undo.iter().rev() {
        entry.patch.apply(&mut past, false);
        validate(&past).map_err(history_error)?;
    }
    let mut future = scene.clone();
    for entry in redo {
        entry.patch.apply(&mut future, true);
        validate(&future).map_err(history_error)?;
    }
    Ok(())
}

fn document_parent(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

pub(super) fn same_target_path(current: &Path, candidate: &Path) -> bool {
    let (Ok(current_parent), Ok(candidate_parent), Some(current_name), Some(candidate_name)) = (
        document_parent(current).canonicalize(),
        document_parent(candidate).canonicalize(),
        current.file_name(),
        candidate.file_name(),
    ) else {
        return current == candidate;
    };
    if current_parent != candidate_parent {
        return false;
    }
    #[cfg(windows)]
    {
        current_name.to_string_lossy().to_uppercase()
            == candidate_name.to_string_lossy().to_uppercase()
    }
    #[cfg(not(windows))]
    {
        current_name == candidate_name
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(crate) struct StagedDocument {
    file: tempfile::NamedTempFile,
    digest: [u8; 32],
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(crate) fn stage_new_file(path: &Path, bytes: &[u8]) -> io::Result<tempfile::NamedTempFile> {
    #[cfg(windows)]
    if !path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| AssetPath::new(name).is_ok())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a portable filename",
        ));
    }
    let mut staging = tempfile::NamedTempFile::new_in(document_parent(path))?;
    staging.write_all(bytes)?;
    staging.as_file().sync_all()?;
    Ok(staging)
}
