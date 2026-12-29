use std::{
    io::{self, Write},
    sync::atomic::{AtomicBool, AtomicU8},
};

use nara_core::{
    ProjectWorkspaceLayout,
    fs::SafeDir,
    vfs::{read_bounded, to_slash_path},
};
use nara_scene::authoring::document_digest;
use serde::{Deserialize, Serialize};

use super::*;

const HEADER: &str = "// nara-autosave-v1 ";
const MAX_HEADER: usize = 16 * 1024;
const EMPTY: u8 = 0;
const PENDING: u8 = 1;
const OWNED: u8 = 2;

/// The metadata and scene body are published together so a crash cannot mix generations.
#[derive(Debug, Serialize, Deserialize)]
pub struct AutosaveRecovery {
    pub scene_path: String,
    pub base_hash: [u8; 32],
    pub document: DocumentId,
    body_hash: [u8; 32],
}

pub(super) struct AutosaveManager {
    root: PathBuf,
    relative: VfsPath,
    publication: Arc<Publication>,
}

// A Save As leaves the original independently openable. Its next owner may
// already have replaced the recovery file when durability is finally confirmed.
#[derive(Clone)]
pub(super) struct RetainedAutosave {
    manager: AutosaveManager,
    digest: [u8; 32],
}

fn snapshot_digest(file: &mut std::fs::File) -> io::Result<[u8; 32]> {
    Ok(document_digest(&read_bounded(
        file,
        disk::DOCUMENT_BYTE_LIMIT as usize + MAX_HEADER,
    )?))
}

struct Publication {
    state: AtomicU8,
    epoch: std::sync::Mutex<u64>,
    cleanup_pending: std::sync::atomic::AtomicBool,
}

impl Publication {
    fn new(state: u8) -> Arc<Self> {
        Arc::new(Self {
            state: AtomicU8::new(state),
            epoch: std::sync::Mutex::new(0),
            cleanup_pending: Default::default(),
        })
    }

    fn lock_epoch(&self) -> std::sync::MutexGuard<'_, u64> {
        self.epoch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

pub struct AutosaveSnapshot {
    root: PathBuf,
    relative: VfsPath,
    publication: Arc<Publication>,
    epoch: u64,
    base_hash: [u8; 32],
    scene: SceneDocument,
    schemas: nara_reflect::ComponentSchemaCatalog,
}

impl AutosaveSnapshot {
    pub fn write(self, cancelled: &AtomicBool) -> Result<bool, EditorError> {
        if cancelled.load(Ordering::Acquire) || *self.publication.lock_epoch() != self.epoch {
            return Ok(false);
        }
        let scene = self.scene;
        let body = scene.to_ron_with(self.schemas.components())?;
        if body.len() as u64 > disk::DOCUMENT_BYTE_LIMIT {
            return Err(invalid("autosave exceeds the scene size limit").into());
        }
        let metadata = AutosaveRecovery {
            scene_path: self.relative.to_string(),
            base_hash: self.base_hash,
            document: scene.id,
            body_hash: document_digest(body.as_bytes()),
        };
        let header = ron::to_string(&metadata).map_err(io::Error::other)?;
        if HEADER.len() + header.len() >= MAX_HEADER {
            return Err(invalid("autosave header too large").into());
        }
        let dir = SafeDir::open_root(&self.root)?
            .ensure_durable_nested_dir(ProjectWorkspaceLayout::AUTOSAVE_COMPONENTS)?;
        let mut stage = dir.stage_file(false)?;
        writeln!(stage.file(), "{HEADER}{header}")?;
        stage.file().write_all(body.as_bytes())?;
        stage.file().sync_all()?;
        // Serialize only the rename with invalidation. Never hold this lock for fsync.
        let epoch = self.publication.lock_epoch();
        if *epoch != self.epoch || cancelled.load(Ordering::Acquire) {
            return Ok(false);
        }
        let replace = self.publication.state.load(Ordering::Acquire) == OWNED;
        stage.publish(&filename(&self.relative), replace)?;
        self.publication.state.store(OWNED, Ordering::Release);
        drop(epoch);
        dir.sync_entries()?;
        Ok(true)
    }
}

// Staged workspace edits must not consume the live session's pending recovery on failure.
impl Clone for AutosaveManager {
    fn clone(&self) -> Self {
        Self {
            root: self.root.clone(),
            relative: self.relative.clone(),
            publication: if self.publication.state.load(Ordering::Acquire) == PENDING {
                Publication::new(PENDING)
            } else {
                self.publication.clone()
            },
        }
    }
}

struct Cleanup(AutosaveManager, u64);

impl Cleanup {
    fn run(self) -> Result<(), EditorError> {
        let epoch = self.0.publication.lock_epoch();
        if *epoch == self.1 {
            self.0.remove(epoch, None)?;
        }
        Ok(())
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        self.0
            .publication
            .cleanup_pending
            .store(false, Ordering::Release);
    }
}

impl AutosaveManager {
    fn remove(
        &self,
        epoch: std::sync::MutexGuard<'_, u64>,
        expected: Option<[u8; 32]>,
    ) -> Result<(), EditorError> {
        if self.publication.state.load(Ordering::Acquire) == EMPTY {
            return Ok(());
        }
        let remove = || -> io::Result<SafeDir> {
            let dir = directory(&self.root)?;
            let mut file = dir.open_publish_file(&filename(&self.relative))?;
            if let Some(expected) = expected
                && snapshot_digest(file.file())? != expected
            {
                drop(file);
                return Ok(dir);
            }
            file.remove()?;
            Ok(dir)
        };
        let directory = match remove() {
            Ok(dir) => Some(dir),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        self.publication.state.store(EMPTY, Ordering::Release);
        drop(epoch);
        if let Some(dir) = directory {
            dir.sync_entries()?;
        }
        Ok(())
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn filename(relative: &VfsPath) -> String {
    let digest = document_digest(relative.as_str().as_bytes());
    let prefix = u128::from_be_bytes(*digest.first_chunk().expect("32-byte digest"));
    format!("{prefix:032x}.scene.ron")
}

fn directory(root: &Path) -> io::Result<SafeDir> {
    SafeDir::open_root(root)?.open_nested_dir(ProjectWorkspaceLayout::AUTOSAVE_COMPONENTS)
}

fn read(root: &Path, relative: &VfsPath) -> io::Result<(AutosaveRecovery, String)> {
    let mut file = directory(root)?.open_file(&filename(relative))?;
    let bytes = read_bounded(&mut file, disk::DOCUMENT_BYTE_LIMIT as usize + MAX_HEADER)?;
    let mut text = String::from_utf8(bytes).map_err(|_| invalid("invalid autosave encoding"))?;
    let (line, body) = text
        .split_once('\n')
        .filter(|(line, _)| line.len() < MAX_HEADER)
        .ok_or_else(|| invalid("missing autosave header"))?;
    let header = line
        .strip_prefix(HEADER)
        .ok_or_else(|| invalid("unknown autosave version"))?;
    let metadata: AutosaveRecovery = ron::from_str(header).map_err(io::Error::other)?;
    if metadata.scene_path != relative.as_str()
        || metadata.body_hash != document_digest(body.as_bytes())
    {
        return Err(invalid("autosave path or checksum mismatch"));
    }
    let offset = line.len() + 1;
    text.replace_range(..offset, "");
    Ok((metadata, text))
}

/// Looks up a scene by its project-relative path, including the asset directory.
pub fn detect_autosave_recovery(
    project_root: &Path,
    scene_rel_path: impl AsRef<Path>,
) -> Option<AutosaveRecovery> {
    let relative = VfsPath::new(to_slash_path(scene_rel_path)).ok()?;
    read(project_root, &relative).ok().map(|(header, _)| header)
}

impl EditorSession {
    /// Bind a path-backed scene to the project's private recovery directory.
    pub fn enable_autosave(&mut self, root: &Path) -> Result<(), EditorError> {
        self.poll_gizmo_lease();
        let path = self.document.path().ok_or(EditorError::NoPath)?;
        let relative = path
            .strip_prefix(root)
            .map_err(|_| invalid("scene outside project"))?;
        let relative = VfsPath::new(to_slash_path(relative))?;
        let state = match directory(root).and_then(|dir| dir.file_entry(&filename(&relative))) {
            Ok(_) => PENDING,
            Err(error) if error.kind() == io::ErrorKind::NotFound => EMPTY,
            Err(error) => return Err(error.into()),
        };
        self.autosave = Some(AutosaveManager {
            root: root.to_owned(),
            relative,
            publication: Publication::new(state),
        });
        Ok(())
    }

    pub(super) fn fence_autosave(&self) {
        if let Some(manager) = &self.autosave {
            *manager.publication.lock_epoch() += 1;
        }
    }

    // Save As changes which file future snapshots belong to. Keep the old
    // publication (including its epoch) until the replacement is durable.
    pub(super) fn preserve_saved_autosave(&mut self) {
        self.durability_pending = true;
        if let Some(manager) = &self.autosave
            && self.document.path().is_some_and(|path| {
                !disk::same_target_path(path, &manager.root.join(manager.relative.as_str()))
            })
        {
            if manager.publication.state.load(Ordering::Acquire) == OWNED
                && let Ok(digest) = directory(&manager.root)
                    .and_then(|dir| dir.open_file(&filename(&manager.relative)))
                    .and_then(|mut file| snapshot_digest(&mut file))
            {
                self.retained_autosaves.push(RetainedAutosave {
                    manager: manager.clone(),
                    digest,
                });
            }
            self.refresh_autosave_path();
        }
    }

    pub(super) fn refresh_autosave_path(&mut self) {
        if let Some(manager) = self.autosave.take()
            && self.document.path().is_some()
            && let Err(error) = self.enable_autosave(&manager.root)
        {
            eprintln!("Could not rebind autosave: {error}");
        }
    }

    pub fn has_autosave_recovery(&self) -> bool {
        self.autosave
            .as_ref()
            .is_some_and(|manager| manager.publication.state.load(Ordering::Acquire) == PENDING)
    }

    pub fn can_autosave(&self) -> bool {
        self.autosave.as_ref().is_some_and(|manager| {
            let state = manager.publication.state.load(Ordering::Acquire);
            state != PENDING && (!self.durability_pending || state == EMPTY)
        }) && self.is_dirty()
    }

    pub fn write_autosave(&self) -> Result<bool, EditorError> {
        match self.autosave_snapshot()? {
            Some(snapshot) => snapshot.write(&AtomicBool::new(false)),
            None => Ok(false),
        }
    }

    pub fn autosave_snapshot(&self) -> Result<Option<AutosaveSnapshot>, EditorError> {
        if !self.can_autosave() || self.gesture.is_some() {
            return Ok(None);
        }
        let manager = self.autosave.as_ref().ok_or(EditorError::NoPath)?;
        let epoch = *manager.publication.lock_epoch();
        Ok(Some(AutosaveSnapshot {
            root: manager.root.clone(),
            relative: manager.relative.clone(),
            publication: manager.publication.clone(),
            epoch,
            base_hash: self.document.baseline_hash.ok_or(EditorError::NoPath)?,
            scene: self.document.scene().clone(),
            schemas: self.registry.catalog().clone(),
        }))
    }

    /// Fence pending writes immediately on undo-to-clean and return disk work
    /// for the same per-document lane. Repeated clean ticks enqueue nothing.
    pub fn autosave_cleanup(
        &self,
    ) -> Option<impl FnOnce() -> Result<(), EditorError> + Send + use<>> {
        let manager = self.autosave.as_ref()?;
        if self.durability_pending || self.is_dirty() || self.has_autosave_recovery() {
            return None;
        }
        let publication = &manager.publication;
        let mut epoch = publication.lock_epoch();
        if publication.cleanup_pending.load(Ordering::Acquire) {
            return None;
        }
        *epoch += 1;
        if publication.state.load(Ordering::Acquire) != OWNED {
            return None;
        }
        publication.cleanup_pending.store(true, Ordering::Release);
        let cleanup = Cleanup(manager.clone(), *epoch);
        Some(move || cleanup.run())
    }

    pub fn clear_autosave(&self) -> Result<(), EditorError> {
        // The shell also calls this method during ordinary shutdown.
        if self.durability_pending {
            return Ok(());
        }
        self.remove_autosaves()
    }

    fn remove_autosaves(&self) -> Result<(), EditorError> {
        let retained = self
            .retained_autosaves
            .iter()
            .map(|saved| (&saved.manager, Some(saved.digest)));
        for (manager, expected) in
            retained.chain(self.autosave.iter().map(|current| (current, None)))
        {
            let mut epoch = manager.publication.lock_epoch();
            *epoch += 1;
            manager.remove(epoch, expected)?;
        }
        Ok(())
    }

    pub fn clear_clean_autosave(&self) -> Result<(), EditorError> {
        if !self.durability_pending && !self.is_dirty() && !self.has_autosave_recovery() {
            self.clear_autosave()?;
        }
        Ok(())
    }

    pub fn discard_autosave_recovery(&self) -> Result<(), EditorError> {
        if self.has_autosave_recovery() || self.durability_pending {
            self.remove_autosaves()?;
        }
        Ok(())
    }

    pub fn restore_autosave_recovery(&mut self) -> Result<bool, EditorError> {
        self.restore_autosave_with(None)
    }

    pub(super) fn restore_autosave_with(
        &mut self,
        project: Option<&crate::EditorProject>,
    ) -> Result<bool, EditorError> {
        self.require_idle_for_edit()?;
        if !self.has_autosave_recovery() || self.is_dirty() {
            return Ok(false);
        }
        let manager = self.autosave.as_ref().ok_or(EditorError::NoPath)?;
        let (metadata, body) = read(&manager.root, &manager.relative)?;
        let path = self.document.path().ok_or(EditorError::NoPath)?;
        if Some(metadata.base_hash) != self.document.baseline_hash {
            return Err(EditorError::ExternalModification(path.to_owned()));
        }
        // Recovery never publishes to the source, so do not create a save lock beside it.
        disk::verify_version(path, path, metadata.base_hash, None)?;
        let mut scene = SceneDocument::parse_with(&body, self.registry.catalog().components())?;
        if metadata.document != self.document.scene.id || scene.id != metadata.document {
            return Err(EditorError::ReloadedDocumentId);
        }
        scene.entities.sort_unstable_by_key(|row| row.id);
        // A mount added after the last save may be absent from the reopened scene's library.
        let mut additions = BTreeMap::new();
        if let Some(project) = project
            && scene.entities.iter().any(|row| {
                row.prefab
                    .as_ref()
                    .is_some_and(|mount| !self.prefabs.contains_key(&mount.asset))
            })
        {
            additions = project
                .load_prefabs(&scene, self.registry.catalog().components())
                .map_err(io::Error::other)?;
            additions.retain(|asset, _| !self.prefabs.contains_key(asset));
        }
        let projection = prefabs::expand_resolving(&scene, &self.registry, |asset| {
            self.prefabs.get(&asset).or_else(|| additions.get(&asset))
        })?;
        let patch = ScenePatch::between(&self.document.scene, &scene);
        if !self.history.push(patch) {
            self.clear_autosave()?;
            return Ok(false);
        }
        self.document.scene = scene;
        self.prefabs.extend(additions);
        self.projection = SceneProjection::admitted(projection);
        manager.publication.state.store(OWNED, Ordering::Release);
        self.advance_revision();
        self.prune_selection();
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const SCENE: &str = "assets/level.scene.ron";

    fn setup() -> tempfile::TempDir {
        let project = tempfile::tempdir().unwrap();
        fs::create_dir(project.path().join("assets")).unwrap();
        let scene = SceneDocument::new("ed031eb8-e6c7-431b-bed0-a9837a7566fb".parse().unwrap());
        scene.write(project.path().join(SCENE)).unwrap();
        project
    }

    fn open(root: &Path) -> EditorSession {
        let document = EditorDocument::open(root.join(SCENE)).unwrap();
        let mut session = EditorSession::new(document, EditorRegistry::default());
        session.enable_autosave(root).unwrap();
        session
    }

    fn add(session: &mut EditorSession) {
        let entity = SceneEntity::new(EntityUuid::try_random().unwrap(), "New");
        session.apply(EditorCommand::Create(entity)).unwrap();
    }

    #[test]
    fn recovery_is_atomic_undoable_and_cleared_only_after_commit() {
        let project = setup();
        let root = project.path();
        let original = fs::read(root.join(SCENE)).unwrap();
        let mut session = open(root);
        assert!(!session.write_autosave().unwrap());
        add(&mut session);
        assert!(
            !session
                .autosave_snapshot()
                .unwrap()
                .unwrap()
                .write(&AtomicBool::new(true))
                .unwrap()
        );
        assert!(detect_autosave_recovery(root, SCENE).is_none());
        assert!(session.write_autosave().unwrap());
        add(&mut session);
        assert!(session.write_autosave().unwrap());
        assert_eq!(
            fs::read_dir(ProjectWorkspaceLayout::new(root).autosave_dir())
                .unwrap()
                .count(),
            1
        );
        let metadata = detect_autosave_recovery(root, SCENE).unwrap();
        assert_eq!(metadata.scene_path, SCENE);
        assert_eq!(metadata.base_hash, document_digest(&original));
        let expected = session.document().scene().clone();
        drop(session);

        let mut session = open(root);
        assert!(session.has_autosave_recovery());
        assert!(session.restore_autosave_recovery().unwrap());
        assert!(session.is_dirty());
        assert_eq!(session.document().scene(), &expected);
        assert_eq!(fs::read(root.join(SCENE)).unwrap(), original);
        assert_eq!(fs::read_dir(root.join("assets")).unwrap().count(), 1);
        assert!(session.undo().unwrap());
        assert!(!session.is_dirty());
        assert!(session.redo().unwrap());
        session.save().unwrap();
        assert!(detect_autosave_recovery(root, SCENE).is_none());
        assert_eq!(open(root).document().scene(), &expected);
    }

    #[test]
    fn stale_recovery_blocks_overwrite_and_can_be_discarded() {
        let project = setup();
        let root = project.path();
        let mut session = open(root);
        add(&mut session);
        session.write_autosave().unwrap();
        drop(session);
        let path = root.join(SCENE);
        let mut already_open = open(root);
        let mut bytes = fs::read(&path).unwrap();
        bytes.push(b' ');
        fs::write(&path, &bytes).unwrap();
        assert!(matches!(
            already_open.restore_autosave_recovery(),
            Err(EditorError::ExternalModification(_))
        ));
        let mut reopened = open(root);
        assert!(matches!(
            reopened.restore_autosave_recovery(),
            Err(EditorError::ExternalModification(_))
        ));
        assert!(!reopened.is_dirty());
        reopened.clear_clean_autosave().unwrap();
        add(&mut reopened);
        assert!(!reopened.write_autosave().unwrap());
        assert!(detect_autosave_recovery(root, SCENE).is_some());
        reopened.discard_autosave_recovery().unwrap();
        assert!(detect_autosave_recovery(root, SCENE).is_none());
        assert_eq!(fs::read(path).unwrap(), bytes);
    }

    #[test]
    fn corrupt_snapshot_is_never_applied_or_silently_replaced() {
        let project = setup();
        let root = project.path();
        let mut session = open(root);
        add(&mut session);
        session.write_autosave().unwrap();
        drop(session);
        let file = ProjectWorkspaceLayout::new(root)
            .autosave_dir()
            .join(filename(&VfsPath::new(SCENE).unwrap()));
        let mut bytes = fs::read(&file).unwrap();
        bytes.push(b' ');
        fs::write(&file, &bytes).unwrap();
        let mut reopened = open(root);
        assert!(detect_autosave_recovery(root, SCENE).is_none());
        assert!(reopened.restore_autosave_recovery().is_err());
        assert!(!reopened.is_dirty());
        add(&mut reopened);
        assert!(!reopened.write_autosave().unwrap());
        assert_eq!(fs::read(&file).unwrap(), bytes);
        reopened.discard_autosave_recovery().unwrap();
        assert!(!file.exists());
    }

    #[test]
    fn closing_a_clean_tab_removes_its_own_snapshot() {
        let project = setup();
        let root = project.path();
        let mut session = open(root);
        add(&mut session);
        session.write_autosave().unwrap();
        session.undo().unwrap();
        let mut workspace = DocumentWorkspace::new();
        let id = workspace.open_scene(session).unwrap();
        workspace.close_document(id).unwrap();
        assert!(detect_autosave_recovery(root, SCENE).is_none());
    }

    #[test]
    fn poisoned_autosave_publication_recovers_on_clear_and_snapshot() {
        let project = setup();
        let root = project.path();
        let mut session = open(root);
        add(&mut session);
        assert!(session.write_autosave().unwrap());
        let publication = session.autosave.as_ref().unwrap().publication.clone();
        let _ = std::thread::spawn(move || {
            let _guard = publication.epoch.lock().unwrap();
            panic!("poison autosave epoch mutex");
        })
        .join();
        assert!(
            session
                .autosave
                .as_ref()
                .unwrap()
                .publication
                .epoch
                .is_poisoned()
        );
        // Shutdown / clear_autosave and subsequent snapshot calls must recover without panicking.
        assert!(session.autosave_snapshot().unwrap().is_some());
        session.clear_autosave().unwrap();
        assert!(detect_autosave_recovery(root, SCENE).is_none());
    }

    #[test]
    fn uncertain_publication_protects_recovery_even_from_queued_cleanup_and_close() {
        let project = setup();
        let root = project.path();
        let mut session = open(root);
        add(&mut session);
        assert!(session.write_autosave().unwrap());
        session.undo().unwrap();
        let cleanup = session.autosave_cleanup().unwrap();
        session.redo().unwrap();
        disk::FAIL_SCENE_SYNC.set(true);
        session.save().unwrap();
        cleanup().unwrap();
        assert!(!session.is_dirty());
        assert!(session.autosave_cleanup().is_none());
        session.clear_clean_autosave().unwrap();
        session.clear_autosave().unwrap();
        let mut workspace = DocumentWorkspace::new();
        let id = workspace.open_scene(session).unwrap();
        workspace.close_document(id).unwrap();
        assert!(detect_autosave_recovery(root, SCENE).is_some());
    }

    #[test]
    fn uncertain_save_as_retains_original_until_confirmed_and_rebinds_new_writes() {
        let project = setup();
        let root = project.path();
        let mut session = open(root);
        add(&mut session);
        assert!(session.write_autosave().unwrap());
        let copy = "assets/copy.scene.ron";
        disk::FAIL_SCENE_SYNC.set(true);
        session.save_as(root.join(copy)).unwrap();
        assert!(detect_autosave_recovery(root, SCENE).is_some());
        assert_eq!(session.autosave.as_ref().unwrap().relative.as_str(), copy);
        add(&mut session);
        assert!(session.write_autosave().unwrap());
        assert!(detect_autosave_recovery(root, copy).is_some());
        assert!(detect_autosave_recovery(root, SCENE).is_some());
        session.save().unwrap();
        assert!(detect_autosave_recovery(root, SCENE).is_none());
        add(&mut session);
        assert!(session.write_autosave().unwrap());
        assert!(detect_autosave_recovery(root, copy).is_some());
        assert!(detect_autosave_recovery(root, SCENE).is_none());
    }

    #[test]
    fn confirming_a_copy_never_clears_a_reopened_originals_new_snapshot() {
        let project = setup();
        let root = project.path();
        let mut copy = open(root);
        add(&mut copy);
        assert!(copy.write_autosave().unwrap());
        disk::FAIL_SCENE_SYNC.set(true);
        copy.save_as(root.join("assets/copy.scene.ron")).unwrap();
        let mut original = open(root);
        original.discard_autosave_recovery().unwrap();
        add(&mut original);
        assert!(original.write_autosave().unwrap());
        copy.save().unwrap();
        let mut reopened = open(root);
        assert!(reopened.restore_autosave_recovery().unwrap());
        assert_eq!(reopened.document().scene(), original.document().scene());
    }
}
