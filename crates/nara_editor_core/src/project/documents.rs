//! Resolve document identities on the asset mount and publish new scenes.

use nara_asset::AssetMeta;
use nara_core::vfs::{join_native_path, reject_link_components_under};
use nara_scene::authoring::SceneDocument;

use super::*;
use crate::EditorDocument;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use crate::{
    EditorSession,
    document::{DocumentLock, SceneDocumentLock},
};

/// Only this phase can roll back an indexed scene's sidecar. The staging
/// handle stays open across the scene rename so its identity cannot be reused.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
struct SidecarPublished<'a>(nara_core::fs::StagedFile<'a>);

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
impl<'a> SidecarPublished<'a> {
    fn publish(parent: &'a SafeDir, name: &str, meta: &str) -> io::Result<Self> {
        use std::io::Write;
        let mut staged = parent.stage_file(false)?;
        staged.file().write_all(meta.as_bytes())?;
        staged.file().sync_all()?;
        staged.publish(name, false)?;
        Ok(Self(staged))
    }

    fn rollback(mut self, parent: &SafeDir, name: &str, meta: &str) -> io::Result<()> {
        use nara_core::fs::FileIdentity;
        let current = parent.open_file(name)?;
        if FileIdentity::of(&current)? == FileIdentity::of(self.0.file())?
            && read_small_file(current)? == meta
        {
            self.0.remove()?;
        }
        Ok(())
    }
}

impl EditorProject {
    /// Opens a scene or prefab on the project's asset mount.
    pub fn open_document(&self, path: &VfsPath) -> Result<EditorDocument, ProjectError> {
        self.open_document_with(path, &[])
    }

    pub fn open_document_with(
        &self,
        path: &VfsPath,
        schemas: &[ComponentSchema],
    ) -> Result<EditorDocument, ProjectError> {
        if !matches!(AssetKind::of(path), AssetKind::Scene | AssetKind::Prefab) {
            return Err(ProjectError::NotDocument(path.clone()));
        }
        self.validate_bitmask_labels(schemas)?;
        Ok(EditorDocument::open_with(
            self.document_path(path)?,
            schemas,
        )?)
    }

    /// Reopens the exact sidecar identity, checking known component payloads strictly.
    pub fn reload_document(
        &self,
        id: AssetId,
        schemas: &[ComponentSchema],
    ) -> Result<EditorDocument, ProjectError> {
        self.validate_bitmask_labels(schemas)?;
        let (_, path, _) = self.document_record(id)?;
        Ok(EditorDocument::open_for_reload(
            self.document_path(&path)?,
            schemas,
        )?)
    }

    fn document_record(
        &self,
        asset: AssetId,
    ) -> Result<(&AssetRecord, VfsPath, AssetKind), ProjectError> {
        let record = self
            .database
            .record_for_stable_id(asset)
            .ok_or(ProjectError::MissingDocument(asset))?;
        let kind = match record.source_kind() {
            AssetSourceKind::Scene => AssetKind::Scene,
            AssetSourceKind::Prefab => AssetKind::Prefab,
            _ => return Err(ProjectError::MissingDocument(asset)),
        };
        let path = self
            .relative_asset_path(record.path())
            .ok_or(ProjectError::MissingDocument(asset))?;
        Ok((record, path, kind))
    }

    pub(super) fn document_path(&self, path: &VfsPath) -> Result<PathBuf, ProjectError> {
        let root = self.asset_source()?;
        let (parent, name) = path
            .as_str()
            .rsplit_once('/')
            .unwrap_or(("", path.as_str()));
        let parent = CanonicalPath::resolve_existing(&join_native_path(root.root(), parent))?;
        within(&parent, root.root())?;
        let physical = parent.join_portable(name);
        crate::document::check_document_file(&physical)?;
        Ok(physical)
    }

    /// Resolves a named document again before an overwrite. A move with its sidecar is accepted.
    /// The session checks the document's raw bytes when writing to the returned path.
    pub fn document_save_path(
        &mut self,
        asset: AssetId,
        document: DocumentId,
    ) -> Result<PathBuf, ProjectError> {
        let (record, previous, kind) = self.document_record(asset)?;
        let source = self.asset_source()?;
        let (relative, path, meta) = match document_at(source.root(), &previous, asset, kind) {
            Some((path, meta)) => (previous.clone(), path, meta),
            None => self.find_moved_document(source.root(), asset, kind)?,
        };
        if SceneDocument::read_authoring_draft_with(&path, &[])?.id != document {
            return Err(ProjectError::DocumentChanged(document));
        }
        if relative != previous {
            let mut database = self.database.clone();
            database.remove_exact(record);
            let next = self.project_asset_path(&relative)?;
            self.remove_replaced_record(&mut database, &next, &path)?;
            database.insert(AssetRecord::from_meta(next, meta))?;
            self.install_database(database)?;
        }
        Ok(path)
    }

    fn find_moved_document(
        &self,
        asset_root: &Path,
        id: AssetId,
        kind: AssetKind,
    ) -> Result<(VfsPath, PathBuf, AssetMeta), ProjectError> {
        let source = DirAssetSource::new(&self.directory)?;
        let scan = ProjectAssetDatabase::scan_read_only_with_options(
            &source,
            std::slice::from_ref(&self.asset_prefix),
            &(&self.manifest.paths).into(),
        )?;
        if scan.errors.iter().any(|error| matches!(error,
            AssetScanError::Database(AssetDatabaseError::DuplicateStableId { stable_id, .. }) if *stable_id == id
        )) {
            return Err(ProjectError::AmbiguousDocument(id));
        }
        let relative = scan
            .database
            .record_for_stable_id(id)
            .and_then(|record| self.relative_asset_path(record.path()))
            .ok_or(ProjectError::MissingDocument(id))?;
        let (path, meta) = document_at(asset_root, &relative, id, kind)
            .ok_or(ProjectError::MissingDocument(id))?;
        Ok((relative, path, meta))
    }

    /// Writes a new scene and its stable asset ID without discovering other sources.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub fn save_new_scene(
        &mut self,
        session: &mut EditorSession,
        destination: &Path,
    ) -> Result<AssetId, ProjectError> {
        session.require_unmanaged()?;
        session.poll_gizmo_lease();
        let admitted = self.admit_scene_destination(destination)?;
        let journal = crate::document::journal::Journal::for_project(self)?;
        journal.require_clean()?;
        let mut staged = session.snapshot_for_background()?;
        staged.refresh_asset_hints(|id| self.asset_hint(id));
        let lock = DocumentLock::acquire(destination)?;
        let asset = self.publish_new_locked(&mut staged, &lock, &admitted)?;
        *session = staged;
        Ok(asset)
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub(crate) fn admit_scene_destination(
        &self,
        destination: &Path,
    ) -> Result<VfsPath, ProjectError> {
        // Canonicalizing the parent erases in-root symlinks and junctions.
        self.relative_document_path(destination)?;
        let parent = destination
            .parent()
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        let name = destination
            .file_name()
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        let canonical = CanonicalPath::resolve_existing(parent)?.join(name);
        let path = self.relative_document_path(&canonical)?;
        if AssetKind::of(&path) != AssetKind::Scene
            || path.as_str().split('/').any(|part| part.starts_with('.'))
        {
            return Err(ProjectError::NotScene(path));
        }
        Ok(path)
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub(crate) fn publish_new_locked(
        &mut self,
        staged_session: &mut EditorSession,
        lock: &DocumentLock,
        admitted: &VfsPath,
    ) -> Result<AssetId, ProjectError> {
        let destination = lock.target();
        let filename = destination
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "use a portable scene filename")
            })?;
        let parent = destination.parent().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "scene path has no parent")
        })?;
        let path = self.admit_scene_destination(destination)?;
        if &path != admitted {
            return Err(io::Error::other("scene destination changed during admission").into());
        }
        let folded_filename = filename.to_lowercase();
        let folded_sidecar = format!("{folded_filename}.meta");
        for entry in fs::read_dir(parent)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().to_lowercase();
            if name == folded_filename || name == folded_sidecar {
                return Err(ProjectError::DocumentExists(entry.path()));
            }
        }

        let mut database = self.database.clone();
        let key = self.project_asset_path(&path)?;
        let id = AssetId::try_from_uuid(nara_core::identity::try_uuid_v7()?)?;
        self.remove_replaced_record(&mut database, &key, destination)?;
        let meta = format!("AssetMeta(id: \"{id}\", importer: \"nara.scene\", settings: ())\n");
        database.insert(AssetRecord::from_meta(key, AssetMeta::from_ron(&meta)?))?;
        let entry = self.resolve_entry(&database)?;

        let staged_scene = staged_session.stage_new_admitted(destination)?;
        let name = format!("{filename}.meta");
        let directory = SafeDir::open_root(parent)?;
        let sidecar = SidecarPublished::publish(&directory, &name, &meta)?;
        if let Err(save) = staged_session.publish_new_locked(destination, staged_scene, lock) {
            if let Err(source) = sidecar.rollback(&directory, &name, &meta)
                && source.kind() != io::ErrorKind::NotFound
            {
                return Err(ProjectError::NewDocumentCleanup {
                    path: parent.join(name),
                    save: Box::new(save),
                    source,
                });
            }
            return Err(save.into());
        }
        self.database = database;
        (self.entry_scene, self.entry_asset) = entry;
        Ok(id)
    }

    fn remove_replaced_record(
        &self,
        database: &mut ProjectAssetDatabase,
        key: &AssetSourcePath,
        destination: &Path,
    ) -> io::Result<()> {
        let Some(previous) = database.record_for_path_ignoring_case(key).cloned() else {
            return Ok(());
        };
        if previous.path() != key {
            let old_path = join_native_path(&self.directory, previous.path().as_str());
            match CanonicalPath::resolve_existing(&old_path) {
                Ok(actual) if !nara_core::vfs::same_path(&actual, destination) => return Ok(()),
                Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                _ => {}
            }
        }
        database.remove_exact(&previous);
        Ok(())
    }

    pub fn relative_document_path(&self, path: &Path) -> io::Result<VfsPath> {
        let root = self.asset_source()?;
        // Check the submitted spelling before resolution can hide a link or traversal.
        if path
            .components()
            .any(|part| part == std::path::Component::ParentDir)
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        reject_link_components_under(root.root(), path)?;
        let relative = CanonicalPath::resolve_existing(root.root())?
            .relative_path(&CanonicalPath::resolve(path)?)
            .ok_or(io::ErrorKind::PermissionDenied)?
            .iter()
            .map(|part| part.to_str().ok_or(io::ErrorKind::InvalidInput))
            .collect::<Result<Vec<_>, _>>()?
            .join("/");
        VfsPath::new(relative)
    }
}

fn document_at(
    root: &Path,
    path: &VfsPath,
    id: AssetId,
    kind: AssetKind,
) -> Option<(PathBuf, AssetMeta)> {
    if AssetKind::of(path) != kind {
        return None;
    }
    let document = join_native_path(root, path.as_str());
    let sidecar = document.with_file_name(format!("{}.meta", document.file_name()?.to_str()?));
    if !is_exact_file(&sidecar) {
        return None;
    }
    let meta = AssetMeta::from_ron(read_small(&sidecar).ok()?).ok()?;
    let matches_kind = matches!(
        (kind, meta.source_kind()),
        (AssetKind::Scene, AssetSourceKind::Scene) | (AssetKind::Prefab, AssetSourceKind::Prefab)
    );
    (meta.id() == id && matches_kind && is_exact_file(&document)).then_some((document, meta))
}
