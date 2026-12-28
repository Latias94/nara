//! One durable decision per project. A surviving manifest means the entire
//! write set must be checked before the project can be indexed again.
use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, Write},
    path::{Path, PathBuf},
    time::Instant,
};

use nara_core::{
    ProjectWorkspaceLayout,
    fs::SafeDir,
    vfs::{VfsPath, lock_file_exclusive_with_timeout, read_stream_bounded},
};
use nara_scene::authoring::document_digest;
use serde::{Deserialize, Serialize};

use super::{
    DocumentLock, DocumentWorkspace, EditorError,
    disk::{DOCUMENT_BYTE_LIMIT, lock_documents},
};
use crate::{AssetKind, EditorProject};

const MANIFEST: &str = ProjectWorkspaceLayout::SAVE_JOURNAL_PENDING_FILE;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveRecoveryReport {
    Clean,
    RolledBack(Vec<PathBuf>),
    Committed(Vec<PathBuf>),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    // Journals from earlier versions have no provable owner.
    #[serde(default)]
    transaction_id: Option<nara_core::EntityUuid>,
    target: String,
    staged_backup: String,
    staging: String,
    before: [u8; 32],
    after: [u8; 32],
}

pub(crate) struct Journal {
    dir: SafeDir,
    pub(super) deadline: Instant,
    pub(super) locks: Option<super::lock::DocumentLockSet>,
    staged: BTreeMap<nara_core::DocumentId, super::disk::StagedDocument>,
    // Fields drop in declaration order. Retire all document guards before
    // another process can acquire the outer project transaction lock.
    _lock: File,
}

fn publish(dir: &SafeDir, name: &str, bytes: &[u8], replace: bool) -> io::Result<()> {
    let mut staged = dir.stage_file(false)?;
    staged.file().write_all(bytes)?;
    staged.file().sync_all()?;
    staged.publish(name, replace)?;
    dir.sync_entries()
}

fn destination(assets: &Path, target: &str) -> io::Result<(SafeDir, String)> {
    let path = VfsPath::new(target)?;
    if !matches!(AssetKind::of(&path), AssetKind::Scene | AssetKind::Prefab)
        || target.split('/').any(|part| part.starts_with('.'))
    {
        return Err(io::Error::other("Invalid save journal target"));
    }
    let root = SafeDir::open_root(assets)?;
    let mut parts = target.split('/');
    let name = parts
        .next_back()
        .ok_or_else(|| io::Error::other("Missing target"))?;
    let dir = parts.try_fold(root, |parent, part| parent.open_dir(part))?;
    Ok((dir, name.to_owned()))
}

#[cfg(test)]
thread_local! {
    pub(super) static FAIL_MANIFEST_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn sync_removal(dir: &SafeDir) -> io::Result<()> {
    #[cfg(test)]
    if FAIL_MANIFEST_SYNC.replace(false) {
        return Err(io::Error::other("injected manifest directory sync failure"));
    }
    dir.sync_entries()
}

impl Journal {
    fn lock(dir: SafeDir) -> io::Result<Self> {
        let deadline = DocumentLock::deadline();
        let file = dir.lock_file("transaction.lock")?;
        lock_file_exclusive_with_timeout(
            &file,
            deadline.saturating_duration_since(Instant::now()),
            || false,
        )?;
        Ok(Self {
            dir,
            _lock: file,
            deadline,
            locks: None,
            staged: Default::default(),
        })
    }

    pub(crate) fn for_project(project: &EditorProject) -> io::Result<Self> {
        Self::at_root(project.directory())
    }

    fn at_root(root: &Path) -> io::Result<Self> {
        Self::lock(
            SafeDir::open_root(root)?
                .ensure_durable_nested_dir(ProjectWorkspaceLayout::SAVE_JOURNAL_COMPONENTS)?,
        )
    }

    // A path-only save has no project catalog for realigning other sessions.
    // Hold the same lock through publication and defer recovery to the project.
    pub(super) fn guard_path(path: &Path) -> Result<Option<Self>, EditorError> {
        let directory =
            nara_core::fs::CanonicalPath::resolve_existing(super::lock::document_parent(path))
                .map_err(EditorError::SaveJournal)?;
        if let Some(root) =
            super::lock::project_root(directory.as_path()).map_err(EditorError::SaveJournal)?
        {
            let journal = Self::at_root(root).map_err(EditorError::SaveJournal)?;
            journal.require_clean().map_err(EditorError::SaveJournal)?;
            return Ok(Some(journal));
        }
        Ok(None)
    }

    pub(super) fn prepare(
        &mut self,
        project: &EditorProject,
        workspace: &mut DocumentWorkspace,
        paths: &[(nara_core::DocumentId, PathBuf)],
    ) -> Result<(), EditorError> {
        let transaction_id =
            nara_core::EntityUuid::try_random().map_err(|_| EditorError::EntityIdUnavailable)?;
        let mut entries = Vec::new();
        for (id, path) in paths {
            let mut session = workspace.session(*id)?.snapshot_for_background()?;
            session.refresh_asset_hints(|asset| project.asset_hint(asset));
            let target = project.relative_document_path(path)?;
            let before = session.document.baseline_hash.ok_or(EditorError::NoPath)?;
            let staged = session.stage_new_admitted(path)?;
            let staging = staged
                .file
                .path()
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))?
                .to_owned();
            entries.push(Entry {
                transaction_id: Some(transaction_id),
                target: target.as_str().to_owned(),
                before,
                after: staged.digest,
                staging,
                staged_backup: format!("backup-{}.tmp", entries.len()),
            });
            self.staged.insert(*id, staged);
        }
        workspace.pending_saves = paths.iter().map(|(id, _)| (*id, transaction_id)).collect();
        self.stage(project.asset_directory(), entries)?;
        Ok(())
    }

    pub(super) fn take_staged(
        &mut self,
        id: nara_core::DocumentId,
    ) -> Option<super::disk::StagedDocument> {
        self.staged.remove(&id)
    }

    pub(crate) fn require_clean(&self) -> io::Result<()> {
        match self.dir.open_file(MANIFEST) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
            Ok(_) => return Err(io::Error::other("Pending save needs recovery")),
        }
        Ok(())
    }

    fn stage(&self, assets: &Path, entries: Vec<Entry>) -> io::Result<()> {
        self.require_clean()?;
        for entry in &entries {
            let (dir, name) = destination(assets, &entry.target)?;
            let bytes = read_stream_bounded(dir.open_file(&name)?, DOCUMENT_BYTE_LIMIT as usize)?;
            if document_digest(&bytes) != entry.before {
                return Err(io::Error::other(format!(
                    "Document changed before save: {}",
                    entry.target
                )));
            }
            publish(&self.dir, &entry.staged_backup, &bytes, true)?;
        }
        let bytes = ron::to_string(&entries).map_err(io::Error::other)?;
        if bytes.len() > MANIFEST_LIMIT {
            return Err(io::Error::other("Save journal exceeds size limit"));
        }
        publish(&self.dir, MANIFEST, bytes.as_bytes(), false)
    }

    /// Forward publication and recovery must both cross the target directory
    /// barrier before retiring the manifest. Keep the full lock set throughout.
    pub(super) fn commit(
        &self,
        workspace: &mut DocumentWorkspace,
        phases: Vec<(nara_core::DocumentId, super::disk::Renamed)>,
        count: usize,
        warnings: &mut Vec<String>,
    ) -> Result<(), EditorError> {
        if phases.len() != count || self.locks.is_none() {
            return Err(EditorError::SaveJournal(io::Error::other(
                "Incomplete journal publication",
            )));
        }
        let mut durable = true;
        for (id, phase) in phases {
            durable &= workspace.session_mut(id)?.confirm_publication(phase);
        }
        if durable {
            warnings.extend(self.finish(count).map_err(EditorError::SaveJournal)?);
        }
        for id in workspace.pending_saves.keys().copied().collect::<Vec<_>>() {
            let session = workspace.session_mut(id)?;
            if durable {
                session.finish_saved_autosave();
            } else {
                session.preserve_saved_autosave();
            }
        }
        if durable {
            workspace.pending_saves.clear();
        }
        Ok(())
    }

    fn finish(&self, count: usize) -> io::Result<Option<String>> {
        self.dir.open_publish_file(MANIFEST)?.remove()?;
        if let Err(error) = sync_removal(&self.dir) {
            // Keep the backups in case a crash brings the manifest back.
            return Ok(Some(format!(
                "Save journal removed but durability is uncertain. Directory sync failed: {error}"
            )));
        }
        for index in 0..count {
            if let Ok(file) = self.dir.open_publish_file(&format!("backup-{index}.tmp")) {
                let _ = file.remove();
            }
        }
        Ok(None)
    }

    pub(super) fn recover(
        &self,
        assets: &Path,
        realign: impl FnOnce(&SaveRecoveryReport, Option<nara_core::EntityUuid>) -> io::Result<()>,
    ) -> io::Result<(SaveRecoveryReport, Option<String>)> {
        self.recover_with_sync(assets, realign, SafeDir::sync_entries)
    }

    fn recover_with_sync(
        &self,
        assets: &Path,
        realign: impl FnOnce(&SaveRecoveryReport, Option<nara_core::EntityUuid>) -> io::Result<()>,
        sync: impl Fn(&SafeDir) -> io::Result<()>,
    ) -> io::Result<(SaveRecoveryReport, Option<String>)> {
        let manifest = match self.dir.open_file(MANIFEST) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok((SaveRecoveryReport::Clean, None));
            }
            file => file?,
        };
        let entries: Vec<Entry> =
            ron::de::from_bytes(&read_stream_bounded(manifest, MANIFEST_LIMIT)?)
                .map_err(io::Error::other)?;
        // Validate confined destinations before creating any adjacent lock files.
        let mut targets = Vec::with_capacity(entries.len());
        for entry in &entries {
            destination(assets, &entry.target)?;
            targets.push(nara_core::vfs::join_native_path(assets, &entry.target));
        }
        // An in-process rollback already owns the full write set. Recovery after
        // interruption has its own bounded budget, independent of forward progress.
        let _recovery_locks = if let Some(locks) = &self.locks {
            if targets.iter().any(|path| locks.get(path).is_none()) {
                return Err(io::Error::other(
                    "Journal target outside locked transaction",
                ));
            }
            None
        } else {
            Some(
                lock_documents(
                    targets.iter().map(PathBuf::as_path),
                    DocumentLock::deadline(),
                )
                .map_err(io::Error::other)?,
            )
        };
        let mut rollback = Vec::new();
        let mut complete = true;
        for (index, entry) in entries.iter().enumerate() {
            if entry.staged_backup != format!("backup-{index}.tmp") {
                return Err(io::Error::other("Invalid save backup name"));
            }
            let (dir, name) = destination(assets, &entry.target)?;
            let current = document_digest(&read_stream_bounded(
                dir.open_file(&name)?,
                DOCUMENT_BYTE_LIMIT as usize,
            )?);
            if current != entry.after {
                if current != entry.before {
                    return Err(io::Error::other(format!(
                        "External edit during save recovery: {}",
                        entry.target
                    )));
                }
                complete = false;
            } else if current != entry.before {
                let old = read_stream_bounded(
                    self.dir.open_file(&entry.staged_backup)?,
                    DOCUMENT_BYTE_LIMIT as usize,
                )?;
                if document_digest(&old) != entry.before {
                    return Err(io::Error::other("Damaged save backup"));
                }
                rollback.push((dir, name, old));
            }
        }
        if !complete {
            for (dir, name, old) in rollback.into_iter().rev() {
                publish(&dir, &name, &old, true)?;
            }
        }
        for entry in &entries {
            // A crash can leave an unpublished tempfile in the target directory.
            let (dir, _) = destination(assets, &entry.target)?;
            if entry.staging.starts_with(".tmp")
                && let Ok(mut file) = dir.open_publish_file(&entry.staging)
                && document_digest(&read_stream_bounded(
                    file.file(),
                    DOCUMENT_BYTE_LIMIT as usize,
                )?) == entry.after
            {
                file.remove()?;
            }
            // A rename may have succeeded while its directory sync failed. Retry
            // every target, including those already restored on an earlier attempt.
            sync(&dir)?;
        }
        let report = if complete {
            SaveRecoveryReport::Committed(targets)
        } else {
            SaveRecoveryReport::RolledBack(targets)
        };
        let transaction_id = entries
            .first()
            .and_then(|entry| entry.transaction_id)
            .filter(|id| {
                entries
                    .iter()
                    .all(|entry| entry.transaction_id == Some(*id))
            });
        realign(&report, transaction_id)?;
        Ok((report, self.finish(entries.len())?))
    }
}

const MANIFEST_LIMIT: usize = 4 * 1024 * 1024;

pub fn recover_pending_save_journals(
    project: &Path,
    assets: &Path,
) -> io::Result<SaveRecoveryReport> {
    let root = SafeDir::open_root(project)?;
    let dir = match root.open_nested_dir(ProjectWorkspaceLayout::SAVE_JOURNAL_COMPONENTS) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(SaveRecoveryReport::Clean);
        }
        result => result?,
    };
    let (report, warning) = Journal::lock(dir)?.recover(assets, |_, _| Ok(()))?;
    if let Some(warning) = warning {
        eprintln!("{warning}");
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn journal_and_document_lock_ignore_a_non_file_manifest() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("nara.toml"), "").unwrap();
        let assets = root.path().join("assets");
        fs::create_dir_all(assets.join("nara.toml")).unwrap();
        let path = assets.join("test.scene.ron");
        let _journal = Journal::guard_path(&path).unwrap().unwrap();
        let _lock = DocumentLock::lock_exclusive(&path).unwrap();
        assert!(!assets.join(".nara").exists());
        assert!(
            ProjectWorkspaceLayout::new(root.path())
                .locks_dir()
                .exists()
        );
    }

    #[test]
    fn linked_dirty_tab_conflicts_without_blocking_clean_reload() {
        use crate::{EditorCommand, EditorRegistry, EditorSession};
        use nara_scene::authoring::{SceneDocument, SceneEntity};

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let assets = root.join("assets");
        fs::create_dir(&assets).unwrap();
        fs::write(
            root.join("nara.toml"),
            "[project]\nname='Concurrent'\nversion='1.0.0'\n",
        )
        .unwrap();
        let entity = nara_core::EntityUuid::try_random().unwrap();
        let paths = ["dirty.scene.ron", "clean.scene.ron"].map(|name| {
            let mut scene = SceneDocument::new(
                nara_core::EntityUuid::try_random()
                    .unwrap()
                    .to_string()
                    .parse()
                    .unwrap(),
            );
            scene.entities.push(SceneEntity::new(entity, "Original"));
            scene.write(assets.join(name)).unwrap();
            VfsPath::new(name).unwrap()
        });
        let first = EditorProject::open(root).unwrap();
        let second = EditorProject::open(root).unwrap();
        let mut a = DocumentWorkspace::new();
        let mut b = DocumentWorkspace::new();
        let rename = |name: &str| EditorCommand::Rename {
            entity,
            name: name.into(),
        };
        let targets = paths.clone().map(|path| {
            let doc = first.open_document(&path).unwrap();
            let target = doc.path().unwrap().to_owned();
            let id = a
                .open_scene(EditorSession::new(doc, EditorRegistry::default()))
                .unwrap();
            b.open_scene(EditorSession::new(
                second.open_document(&path).unwrap(),
                EditorRegistry::default(),
            ))
            .unwrap();
            a.apply(id, rename("A")).unwrap();
            (id, target)
        });
        let dirty = targets[0].0;
        b.apply(dirty, rename("B")).unwrap();
        let mut disks = BTreeMap::new();
        for (path, (id, target)) in paths.iter().zip(&targets) {
            a.session(*id)
                .unwrap()
                .document()
                .scene()
                .write(target)
                .unwrap();
            disks.insert(*id, first.open_document(path).unwrap());
        }
        fs::remove_file(&targets[0].1).unwrap();
        #[cfg(unix)]
        use std::os::unix::fs::symlink as link;
        #[cfg(windows)]
        use std::os::windows::fs::symlink_file as link;
        if let Err(error) = link(&targets[1].1, &targets[0].1) {
            #[cfg(windows)]
            if error.raw_os_error() == Some(1314) {
                return;
            }
            panic!("link failed: {error}");
        }
        b.reload_open_sources(disks, Default::default()).unwrap();
        let local = b.session(dirty).unwrap();
        assert!(local.document().has_disk_conflict());
        assert_eq!(local.document().scene().entities[0].name, "B");
        assert_eq!(
            b.session(targets[1].0).unwrap().document().scene().entities[0].name,
            "A"
        );
    }

    #[test]
    fn foreign_commit_reloads_clean_tabs_and_blocks_dirty_overwrite() {
        use crate::{EditorCommand, EditorRegistry, EditorSession};
        use nara_scene::authoring::{SceneDocument, SceneEntity};

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let assets = root.join("assets");
        fs::create_dir(&assets).unwrap();
        fs::write(
            root.join("nara.toml"),
            "[project]\nname='Concurrent'\nversion='1.0.0'\n",
        )
        .unwrap();
        let entity = nara_core::EntityUuid::try_random().unwrap();
        let paths = ["dirty.scene.ron", "clean.scene.ron"].map(|name| {
            let mut scene = SceneDocument::new(
                nara_core::EntityUuid::try_random()
                    .unwrap()
                    .to_string()
                    .parse()
                    .unwrap(),
            );
            scene.entities.push(SceneEntity::new(entity, "Original"));
            scene.write(assets.join(name)).unwrap();
            VfsPath::new(name).unwrap()
        });
        let first = EditorProject::open(root).unwrap();
        let mut second = EditorProject::open(root).unwrap();
        let mut a = DocumentWorkspace::new();
        let mut b = DocumentWorkspace::new();
        let dirty_asset = second.asset_reference(&paths[0]).unwrap().id;
        let rename = |name: &str| EditorCommand::Rename {
            entity,
            name: name.into(),
        };
        let targets = paths.map(|path| {
            let doc = first.open_document(&path).unwrap();
            let target = doc.path().unwrap().to_owned();
            let id = a
                .open_scene(EditorSession::new(doc, EditorRegistry::default()))
                .unwrap();
            b.open_scene(EditorSession::new(
                second.open_document(&path).unwrap(),
                EditorRegistry::default(),
            ))
            .unwrap();
            a.apply(id, rename("A")).unwrap();
            (id, target)
        });
        let dirty = targets[0].0;
        b.apply(dirty, rename("B")).unwrap();
        let mut journal = Journal::for_project(&first).unwrap();
        journal.prepare(&first, &mut a, &targets).unwrap();
        for (id, path) in &targets {
            journal
                .take_staged(*id)
                .unwrap()
                .file
                .persist(path)
                .unwrap();
        }
        drop(journal); // All renames landed, but the manifest survived.
        drop(a);
        let summary = b.save_selected(&mut second, |_| Some(dirty_asset), 0, Some(dirty));
        assert!(summary.saved_documents.is_empty());
        assert!(!summary.failures.is_empty());
        assert!(
            !ProjectWorkspaceLayout::new(root)
                .save_journal_pending()
                .exists()
        );
        let local = b.session(dirty).unwrap();
        assert!(local.is_dirty());
        assert_eq!(local.document().scene().entities[0].name, "B");
        assert_eq!(
            local.external_reload_conflict(),
            Some(targets[0].1.as_path())
        );
        let clean = b.session(targets[1].0).unwrap();
        assert!(!clean.is_dirty());
        assert_eq!(clean.document().scene().entities[0].name, "A");
        clean.document().check_baseline().unwrap();
        assert!(matches!(
            b.save(dirty),
            Err(EditorError::ExternalModification(_))
        ));
        for (_, path) in targets {
            assert_eq!(SceneDocument::read(path).unwrap().entities[0].name, "A");
        }
    }

    #[test]
    fn project_open_recovers_real_staging_and_a_retry_commits_both_documents() {
        use crate::{EditorCommand, EditorRegistry, EditorSession};
        use nara_scene::authoring::{SceneDocument, SceneEntity};
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let assets = root.join("assets");
        fs::create_dir(&assets).unwrap();
        fs::write(
            root.join("nara.toml"),
            "[project]\nname='Recovery'\nversion='1.0.0'\n",
        )
        .unwrap();
        let paths = ["first.scene.ron", "second.scene.ron"];
        let entity = "f2ccaa32-1010-7000-8000-000000000003".parse().unwrap();
        for (index, name) in paths.iter().enumerate() {
            let id = format!("f2ccaa32-1010-7000-8000-{index:012x}")
                .parse()
                .unwrap();
            let mut scene = SceneDocument::new(id);
            scene.entities.push(SceneEntity::new(entity, "Before"));
            scene.write(assets.join(name)).unwrap();
        }
        let project = EditorProject::open(root).unwrap();
        let mut ws = DocumentWorkspace::new();
        let mut ids = BTreeMap::new();
        let targets = paths.map(|name| {
            let relative = VfsPath::new(name).unwrap();
            let doc = project.open_document(&relative).unwrap();
            let path = doc.path().unwrap().to_owned();
            let id = ws
                .open_scene(EditorSession::new(doc, EditorRegistry::default()))
                .unwrap();
            ws.apply(
                id,
                EditorCommand::Rename {
                    entity,
                    name: "After".into(),
                },
            )
            .unwrap();
            ids.insert(id, project.asset_reference(&relative).unwrap().id);
            (id, path)
        });
        let mut project = project;
        let mut journal = Journal::for_project(&project).unwrap();
        journal.prepare(&project, &mut ws, &targets).unwrap();
        let first = journal.take_staged(targets[0].0).unwrap();
        first.file.persist(&targets[0].1).unwrap();
        drop(journal);
        let before = fs::read(&targets[1].1).unwrap();
        fs::write(&targets[1].1, "external edit").unwrap();
        assert!(matches!(
            ws.save(targets[1].0),
            Err(EditorError::SaveJournal(_))
        ));
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        {
            let mut untitled = EditorSession::new_untitled(
                "f2ccaa32-1010-7000-8000-000000000099".parse().unwrap(),
                EditorRegistry::default(),
            )
            .unwrap();
            let destination = assets.join("new.scene.ron");
            let error = project
                .save_new_scene(&mut untitled, &destination)
                .unwrap_err();
            assert!(error.to_string().contains("Pending save needs recovery"));
            assert!(!destination.exists());
        }
        let blocked = ws.save_selected(
            &mut project,
            |id| ids.get(&id).copied(),
            0,
            Some(targets[0].0),
        );
        assert!(!blocked.failures.is_empty());
        assert!(blocked.saved_documents.is_empty());
        assert!(
            ProjectWorkspaceLayout::new(root)
                .save_journal_pending()
                .exists()
        );
        fs::write(&targets[1].1, before).unwrap();
        let mut project = EditorProject::open(root).unwrap();
        assert!(
            matches!(&project.save_recovery,SaveRecoveryReport::RolledBack(files) if files.len()==2)
        );
        for (_, path) in &targets {
            assert_eq!(
                SceneDocument::read(path).unwrap().entities[0].name,
                "Before"
            );
        }
        // Both renames reached disk but the last directory flush failed. A
        // single-tab retry must settle both baselines before planning new work.
        let mut journal = Journal::for_project(&project).unwrap();
        journal.prepare(&project, &mut ws, &targets).unwrap();
        for (id, path) in &targets {
            journal
                .take_staged(*id)
                .unwrap()
                .file
                .persist(path)
                .unwrap();
        }
        let calls = std::cell::Cell::new(0);
        assert!(
            journal
                .recover_with_sync(
                    &assets,
                    |_, _| panic!("premature commit"),
                    |dir| {
                        calls.set(calls.get() + 1);
                        if calls.get() == 2 {
                            return Err(io::Error::other("directory sync"));
                        }
                        dir.sync_entries()
                    }
                )
                .is_err()
        );
        assert!(
            ProjectWorkspaceLayout::new(root)
                .save_journal_pending()
                .exists()
        );
        drop(journal);
        let saved = ws.save_selected(
            &mut project,
            |id| ids.get(&id).copied(),
            0,
            Some(targets[1].0),
        );
        for (id, _) in &targets {
            let session = ws.session(*id).unwrap();
            assert!(!session.is_dirty());
            session.document().check_baseline().unwrap();
            assert_eq!(
                session.document().saved_scene.as_deref(),
                Some(session.document().scene())
            );
        }
        assert!(saved.failures.is_empty(), "{saved:?}");
        assert_eq!(saved.saved_documents.len(), 2);
        for (_, path) in &targets {
            assert_eq!(SceneDocument::read(path).unwrap().entities[0].name, "After");
        }
        assert_eq!(
            EditorProject::open(root).unwrap().save_recovery,
            SaveRecoveryReport::Clean
        );
    }

    #[test]
    fn expired_forward_deadline_does_not_prevent_rollback() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let mut journal = Journal::at_root(root).unwrap();
        let mut entries = Vec::new();
        for i in 0..2 {
            let target = format!("doc{i}.scene.ron");
            fs::write(root.join(&target), b"before").unwrap();
            entries.push(Entry {
                transaction_id: None,
                target,
                staged_backup: format!("backup-{i}.tmp"),
                staging: format!(".tmp{i}"),
                before: document_digest(b"before"),
                after: document_digest(b"after"),
            });
        }
        journal.stage(root, entries).unwrap();
        fs::write(root.join("doc0.scene.ron"), b"after").unwrap();
        journal.deadline = Instant::now();
        assert!(matches!(
            journal.recover(root, |_, _| Ok(())).unwrap().0,
            SaveRecoveryReport::RolledBack(_)
        ));
        assert_eq!(fs::read(root.join("doc0.scene.ron")).unwrap(), b"before");
    }

    #[test]
    fn interrupted_pair_recovers_idempotently_without_clobbering_an_external_edit() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let assets = root.join("assets");
        fs::create_dir(&assets).unwrap();
        let files = ["one.prefab.ron", "two.scene.ron"];
        let dir = SafeDir::open_root(root)
            .unwrap()
            .ensure_nested_dir(ProjectWorkspaceLayout::SAVE_JOURNAL_COMPONENTS)
            .unwrap();
        let journal = Journal::lock(dir).unwrap();
        for name in files {
            fs::write(assets.join(name), "before").unwrap();
        }
        let entries = || {
            files
                .iter()
                .enumerate()
                .map(|(i, name)| Entry {
                    transaction_id: None,
                    target: name.to_string(),
                    before: document_digest(b"before"),
                    after: document_digest(b"after"),
                    staged_backup: format!("backup-{i}.tmp"),
                    staging: format!(".tmp{i}"),
                })
                .collect()
        };
        journal.stage(&assets, entries()).unwrap();
        fs::write(assets.join(".tmp1"), "after").unwrap();
        fs::write(assets.join(files[0]), "after").unwrap();
        drop(journal);
        fs::write(assets.join(files[1]), "external").unwrap();
        assert!(recover_pending_save_journals(root, &assets).is_err());
        assert_eq!(fs::read(assets.join(files[0])).unwrap(), b"after");
        fs::write(assets.join(files[1]), "before").unwrap();
        assert!(
            matches!(recover_pending_save_journals(root,&assets).unwrap(),SaveRecoveryReport::RolledBack(paths) if paths.len()==2)
        );
        assert!(!assets.join(".tmp1").exists());
        for name in files {
            assert_eq!(fs::read(assets.join(name)).unwrap(), b"before");
        }
        assert_eq!(
            recover_pending_save_journals(root, &assets).unwrap(),
            SaveRecoveryReport::Clean
        );

        // Crash after the final publish but before removing the manifest.
        let dir =
            SafeDir::open_root(&ProjectWorkspaceLayout::new(root).save_journal_dir()).unwrap();
        let journal = Journal::lock(dir).unwrap();
        journal.stage(&assets, entries()).unwrap();
        for name in files {
            fs::write(assets.join(name), "after").unwrap();
        }
        drop(journal);
        assert!(matches!(
            recover_pending_save_journals(root, &assets).unwrap(),
            SaveRecoveryReport::Committed(paths) if paths.len() == 2
        ));
        for name in files {
            assert_eq!(fs::read(assets.join(name)).unwrap(), b"after");
        }
        assert!(
            !ProjectWorkspaceLayout::new(root)
                .save_journal_pending()
                .exists()
        );
    }
}
