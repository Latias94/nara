//! Load reachable prefab sources and check on-disk dependents before publication.

use std::{borrow::Cow, collections::BTreeSet};

use nara_reflect::ComponentSchemaCatalog;
use nara_scene::authoring::{SceneDocument, prefab::expand_prefab_variant_for_editor};

use super::*;
use crate::{
    EditorDocument,
    document::{DocumentLock, SceneDocumentLock, read_editor_source},
};

impl EditorProject {
    /// Parses only prefabs reachable from the active document.
    pub fn load_prefabs(
        &self,
        scene: &SceneDocument,
        schemas: &[ComponentSchema],
    ) -> Result<BTreeMap<AssetId, SceneDocument>, ProjectError> {
        self.validate_bitmask_labels(schemas)?;
        self.load_prefabs_using([scene], &BTreeMap::new(), |path| {
            read_editor_source(path, schemas)
        })
    }

    /// Parses changed prefab sources strictly against the same schema as the preview.
    pub fn reload_prefabs(
        &self,
        scene: &SceneDocument,
        schemas: &[ComponentSchema],
    ) -> Result<BTreeMap<AssetId, SceneDocument>, ProjectError> {
        self.reload_workspace_prefabs([scene], schemas, &BTreeMap::new())
    }

    /// Reads one dependency graph for a workspace cut, using its staged open prefab sources.
    pub fn reload_workspace_prefabs<'a>(
        &self,
        scenes: impl IntoIterator<Item = &'a SceneDocument>,
        schemas: &[ComponentSchema],
        open: &BTreeMap<AssetId, &SceneDocument>,
    ) -> Result<BTreeMap<AssetId, SceneDocument>, ProjectError> {
        self.validate_bitmask_labels(schemas)?;
        self.load_prefabs_using(scenes, open, |path| {
            DocumentLock::acquire(path)?.read_scene(path, schemas)
        })
    }

    fn load_prefabs_using<'a>(
        &self,
        scenes: impl IntoIterator<Item = &'a SceneDocument>,
        open: &BTreeMap<AssetId, &SceneDocument>,
        read: impl Fn(&Path) -> Result<SceneDocument, EditorError>,
    ) -> Result<BTreeMap<AssetId, SceneDocument>, ProjectError> {
        let mut pending = scenes
            .into_iter()
            .flat_map(crate::document::prefab_references)
            .collect::<Vec<_>>();
        let mut prefabs = BTreeMap::new();
        while let Some(id) = pending.pop() {
            if let Entry::Vacant(entry) = prefabs.entry(id) {
                let prefab = if let Some(&scene) = open.get(&id) {
                    scene.clone()
                } else {
                    let path = self.prefab_path(&self.database, id)?;
                    read(&path).map_err(|error| authored_document_error(&path, error))?
                };
                pending.extend(crate::document::prefab_references(&prefab));
                entry.insert(prefab);
            }
        }
        Ok(prefabs)
    }

    /// Checks for external changes before publishing an upstream edit.
    pub fn write_prefab(
        &self,
        id: AssetId,
        prefab: &SceneDocument,
        expected: &BTreeMap<AssetId, SceneDocument>,
        catalog: &ComponentSchemaCatalog,
    ) -> Result<(), ProjectError> {
        self.write_prefab_with_warning(id, prefab, expected, catalog)
            .map(drop)
    }

    /// Durability diagnostic from the last published prefab, including writes
    /// through the unit-returning API. Failed admission leaves it unchanged.
    pub fn last_prefab_save_warning(&self) -> Option<String> {
        self.warning_slot().clone()
    }

    fn warning_slot(&self) -> std::sync::MutexGuard<'_, Option<String>> {
        self.prefab_warning
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Returns a warning when the replacement is visible but not yet durable.
    pub fn write_prefab_with_warning(
        &self,
        id: AssetId,
        prefab: &SceneDocument,
        expected: &BTreeMap<AssetId, SceneDocument>,
        catalog: &ComponentSchemaCatalog,
    ) -> Result<Option<String>, ProjectError> {
        let journal = crate::document::journal::Journal::for_project(self)?;
        journal.require_clean()?;
        let index = self.scan(AssetScanMode::ReadOnly)?;
        let catalog =
            &nara_scene::authoring::authoring_draft_catalog(catalog).map_err(EditorError::from)?;
        let schemas = catalog.components();
        let path = self.prefab_path(&index, id)?;
        if !expected.contains_key(&id) {
            return Err(ProjectError::PrefabChanged(id));
        }
        let lock = DocumentLock::acquire(&path)?;
        let baseline = EditorDocument::open_with(&path, schemas)
            .map_err(|error| authored_document_error(&path, error))?;
        let mut files = BTreeMap::new();
        let mut dependents = BTreeMap::<_, Vec<_>>::new();
        for record in index.records() {
            let is_prefab = match record.source_kind() {
                AssetSourceKind::Prefab => true,
                AssetSourceKind::Scene => false,
                _ => continue,
            };
            let asset = record.stable_id();
            let dependent_path = self.indexed_document_path(record)?;
            let source = if asset == id {
                Cow::Borrowed(baseline.scene())
            } else {
                Cow::Owned(
                    read_editor_source(&dependent_path, schemas)
                        .map_err(|error| authored_document_error(&dependent_path, error))?,
                )
            };
            for target in crate::document::prefab_references(&source) {
                dependents.entry(target).or_default().push(asset);
            }
            files.insert(asset, (dependent_path, is_prefab, source));
        }
        for (&asset, document) in expected {
            let (_, _, current) = files
                .get(&asset)
                .filter(|(_, is_prefab, _)| *is_prefab)
                .ok_or(ProjectError::MissingPrefab(asset))?;
            if current.to_ron_authoring_draft_with(schemas)?
                != document.to_ron_authoring_draft_with(schemas)?
            {
                return Err(ProjectError::PrefabChanged(asset));
            }
        }

        // The upstream edit is persisted before the current scene's next Save. Check the actual
        // on-disk dependents too, including the overrides they still carry.
        let (_, _, target) = files
            .get_mut(&id)
            .ok_or(ProjectError::MissingDocument(id))?;
        *target = Cow::Borrowed(prefab);
        let mut pending = vec![id];
        let mut visited = BTreeSet::new();
        while let Some(asset) = pending.pop() {
            if !visited.insert(asset) {
                continue;
            }
            if let Some(children) = dependents.get(&asset) {
                pending.extend(children);
            }
            let (dependent_path, _, source) = files
                .get(&asset)
                .ok_or(ProjectError::MissingDocument(asset))?;
            let expanded = expand_prefab_variant_for_editor(asset, source, catalog, |target| {
                files
                    .get(&target)
                    .filter(|(_, is_prefab, _)| *is_prefab)
                    .map(|(_, _, source)| source.as_ref().clone())
                    .ok_or(ProjectError::MissingPrefab(target))
            })
            .map_err(|source| {
                ProjectError::PrefabDependent(Box::new(PrefabDependentError {
                    path: dependent_path.clone(),
                    source,
                }))
            })?;
            crate::document::validate_domains(&expanded.document, catalog)?;
        }
        let published = lock
            .replace_document(&path, &baseline, prefab, schemas)
            .map_err(|error| match error {
                EditorError::ExternalModification(_) => ProjectError::PrefabChanged(id),
                error => ProjectError::from(error),
            })?;
        let warning = published.warning(&path);
        *self.warning_slot() = warning.clone();
        Ok(warning)
    }

    fn prefab_path(
        &self,
        index: &ProjectAssetDatabase,
        id: AssetId,
    ) -> Result<PathBuf, ProjectError> {
        let record = index
            .record_for_stable_id(id)
            .filter(|record| record.source_kind() == &AssetSourceKind::Prefab)
            .ok_or(ProjectError::MissingPrefab(id))?;
        self.indexed_document_path(record)
    }

    fn indexed_document_path(&self, record: &AssetRecord) -> Result<PathBuf, ProjectError> {
        let path = self
            .relative_asset_path(record.path())
            .ok_or(ProjectError::MissingDocument(record.stable_id()))?;
        self.document_path(&path)
    }
}

fn authored_document_error(path: &Path, error: EditorError) -> ProjectError {
    match error {
        EditorError::Scene(source) => {
            ProjectError::AuthoredDocument(Box::new(AuthoredDocumentError {
                path: path.to_owned(),
                source,
            }))
        }
        error => error.into(),
    }
}
