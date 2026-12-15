use std::path::Path;

use nara_scene::authoring::prefab::ExpandedScene;

use super::*;
use crate::document::{disk::same_target_path, prefabs, row_index};

type Sessions<'a> = BTreeMap<DocumentId, &'a EditorSession>;
type Obligations = BTreeMap<(DocumentId, EntityUuid, PrefabOverridePath), ApplyTarget>;

#[derive(Debug, PartialEq, Eq)]
pub struct SavePlan {
    pub order: Vec<DocumentId>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct CloseRequirements {
    pub dirty_documents: Vec<DocumentId>,
    pub untitled_documents: Vec<DocumentId>,
    pub pending_drafts: usize,
    pub prefab_save_order: Vec<DocumentId>,
}

impl CloseRequirements {
    pub fn is_clean(&self) -> bool {
        self.pending_drafts == 0
            && self.dirty_documents.is_empty()
            && self.untitled_documents.is_empty()
            && self.prefab_save_order.is_empty()
    }
}

impl DocumentWorkspace {
    pub fn prepare_save_all(&self) -> Result<SavePlan, EditorError> {
        self.plan_save_all(|_| true)
    }

    /// Plans disk-backed writes in dependency order while leaving untitled scenes for Save As.
    pub fn prepare_save_path_backed(&self) -> Result<SavePlan, EditorError> {
        self.plan_save_all(|session| session.document.path().is_some())
    }

    fn plan_save_all(
        &self,
        include: impl Fn(&EditorSession) -> bool,
    ) -> Result<SavePlan, EditorError> {
        self.require_idle()?;
        let state = self.save_state();
        let mut order = Vec::new();
        let mut checked = BTreeSet::new();
        for (&id, session) in &self.sessions {
            if session.is_dirty() && include(session) {
                state.visit(id, &mut Vec::new(), &mut checked, &mut order)?;
            }
        }
        Ok(SavePlan { order })
    }

    pub fn prepare_close(&self, pending_drafts: usize) -> Result<CloseRequirements, EditorError> {
        let mut requirements = CloseRequirements {
            pending_drafts,
            dirty_documents: Vec::new(),
            untitled_documents: Vec::new(),
            prefab_save_order: self.prepare_save_all()?.order,
        };
        for (&id, session) in &self.sessions {
            if session.is_dirty() {
                requirements.dirty_documents.push(id);
                if session.document.path().is_none() {
                    requirements.untitled_documents.push(id);
                }
            }
        }
        Ok(requirements)
    }

    pub fn save_with_hints(
        &mut self,
        id: DocumentId,
        path: &Path,
        hint: impl Fn(AssetId) -> Option<nara_core::vfs::VfsPath>,
    ) -> Result<(), EditorError> {
        self.require_idle_for_edit()?;
        let mut next = self.session(id)?.stage_edit();
        next.refresh_asset_hints(hint);
        if next.revision() == self.session(id)?.revision() {
            return self.save_as(id, path);
        }
        let projections = self.validate(&self.sources, &[(id, &next)], None, true)?;
        let original = self.sessions.insert(id, next).expect("open document");
        if let Err(error) = self.save_as(id, path) {
            self.sessions.insert(id, original);
            self.note_history_conflict(&error);
            return Err(error);
        }
        self.publish([], projections);
        Ok(())
    }

    fn save_sessions<'a>(
        &'a self,
        replacements: &[(DocumentId, &'a EditorSession)],
    ) -> Sessions<'a> {
        let mut sessions: Sessions<'_> = self
            .sessions
            .iter()
            .map(|(&id, session)| (id, session))
            .collect();
        sessions.extend(replacements.iter().copied());
        sessions
    }

    pub(super) fn record_obligation(&mut self, target: &ApplyTarget) {
        self.obligations
            .insert(obligation_key(target), target.clone());
    }

    pub(super) fn prune_obligations(&mut self) {
        let state = self.save_state();
        let settled: Vec<_> = self
            .obligations
            .iter()
            .filter_map(|(key, target)| {
                let scene = state.sessions[&target.scene];
                let source = state.sessions[&target.source];
                let (working, saved) = state.libraries(scene);
                let saved_source = source.document.saved_scene.as_deref()?;
                let mut restored = working.clone();
                restored.insert(target.asset, saved_source.clone());
                let intended = field_value(scene, &scene.document.scene, &working, target).ok()?;
                if field_value(scene, &scene.document.scene, &restored, target).ok()? != intended {
                    return None;
                }
                if let Some(saved_scene) = &scene.document.saved_scene {
                    let mut candidate = saved.clone();
                    substitute(&mut candidate, &working, target.asset);
                    let before = field_value(scene, saved_scene, &saved, target).ok()?;
                    let after = field_value(scene, saved_scene, &candidate, target).ok()?;
                    if before != after && after != intended {
                        return None;
                    }
                }
                Some(key.clone())
            })
            .collect();
        for key in settled {
            self.obligations.remove(&key);
        }
    }

    pub(super) fn validate_saved_reloads(
        &self,
        replacements: &[(DocumentId, &EditorSession)],
        changed: &BTreeSet<DocumentId>,
    ) -> Result<(), EditorError> {
        if changed.is_empty() {
            return Ok(());
        }
        let state = SaveState {
            sessions: self.save_sessions(replacements),
            sources: &self.sources,
            obligations: &self.obligations,
        };
        let changed_sources: BTreeSet<_> = self
            .sources
            .iter()
            .filter_map(|(&asset, id)| changed.contains(id).then_some(asset))
            .collect();
        for (&id, &session) in &state.sessions {
            let Some(scene) = &session.document.saved_scene else {
                continue;
            };
            let (_, library) = state.libraries(session);
            if changed.contains(&id)
                || (!changed_sources.is_empty()
                    && !dependencies(scene, [&library, &library]).is_disjoint(&changed_sources))
            {
                project(session, scene, &library).map_err(|error| document_error(id, error))?;
            }
        }
        Ok(())
    }

    pub(super) fn reject_save_cycles(
        &self,
        replacements: &[(DocumentId, &EditorSession)],
        target: &ApplyTarget,
    ) -> Result<(), EditorError> {
        let mut obligations = self.obligations.clone();
        obligations.insert(obligation_key(target), target.clone());
        let state = SaveState {
            sessions: self.save_sessions(replacements),
            sources: &self.sources,
            obligations: &obligations,
        };
        state.check_cycle(target.source)?;
        state.check_cycle(target.scene)
    }

    /// Prerequisites include ordinary consumers, not only participants in paired Undo.
    pub fn save_prerequisites(&self, document: DocumentId) -> Result<Vec<DocumentId>, EditorError> {
        self.session(document)?;
        Ok(self
            .save_state()
            .prerequisites(document)?
            .into_iter()
            .collect())
    }

    fn save_state(&self) -> SaveState<'_> {
        SaveState {
            sessions: self.save_sessions(&[]),
            sources: &self.sources,
            obligations: &self.obligations,
        }
    }

    pub fn save(&mut self, document: DocumentId) -> Result<(), EditorError> {
        let path = self
            .session(document)?
            .document
            .path()
            .ok_or(EditorError::NoPath)?
            .to_owned();
        self.save_as(document, path)
    }

    /// Creates an indexed scene for an untitled tab, retaining its identity and Undo history.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub fn save_new_scene(
        &mut self,
        project: &mut crate::EditorProject,
        document: DocumentId,
        path: &nara_core::vfs::VfsPath,
    ) -> Result<AssetId, crate::ProjectError> {
        self.require_idle_for_edit()?;
        let session = self.session(document)?;
        if session.document.path().is_some() || self.sources.values().any(|&id| id == document) {
            return Err(EditorError::WorkspaceManagedDocument.into());
        }
        let mut staged = session.stage_edit();
        staged.refresh_asset_hints(|id| project.asset_hint(id));
        let replacements = [(document, &staged)];
        let projections = self.validate(&self.sources, &replacements, None, true)?;
        let state = SaveState {
            sessions: self.save_sessions(&replacements),
            sources: &self.sources,
            obligations: &self.obligations,
        };
        for id in state.admit(document)? {
            self.session(id)?
                .document
                .check_baseline()
                .inspect_err(|error| self.note_history_conflict(error))?;
        }
        let destination =
            nara_core::vfs::join_native_path(project.asset_directory(), path.as_str());
        let asset = project.write_new_scene(&mut staged, &destination)?;
        self.publish([(document, staged)], projections);
        self.prune_obligations();
        Ok(asset)
    }

    /// Establishes a new path or saves an existing document in place.
    pub fn save_as(
        &mut self,
        document: DocumentId,
        path: impl AsRef<Path>,
    ) -> Result<(), EditorError> {
        self.require_idle_for_edit()?;
        let path = path.as_ref();
        let session = self.session(document)?;
        let checked = self.save_state().admit(document)?;
        let moved = session
            .document
            .path()
            .is_some_and(|current| !same_target_path(current, path));
        if moved
            && (self.sources.values().any(|id| *id == document)
                || self
                    .pairs
                    .values()
                    .chain(self.obligations.values())
                    .any(|target| target.scene == document))
        {
            return Err(EditorError::PairedSavePathChanged(document));
        }
        for id in checked {
            if id != document || moved {
                self.session(id)?
                    .document
                    .check_baseline()
                    .inspect_err(|error| self.note_history_conflict(error))?;
            }
        }
        self.session_mut(document)?
            .save_as_admitted(path)
            .inspect_err(|error| self.note_history_conflict(error))?;
        self.prune_obligations();
        Ok(())
    }
}

fn obligation_key(target: &ApplyTarget) -> (DocumentId, EntityUuid, PrefabOverridePath) {
    (target.scene, target.instance, target.path.clone())
}

struct SaveState<'a> {
    sessions: Sessions<'a>,
    sources: &'a BTreeMap<AssetId, DocumentId>,
    obligations: &'a Obligations,
}

impl SaveState<'_> {
    fn admit(&self, document: DocumentId) -> Result<BTreeSet<DocumentId>, EditorError> {
        let (prerequisites, checked) = self.analyze(document)?;
        if !prerequisites.is_empty() {
            self.check_cycle(document)?;
            return Err(EditorError::SavePrerequisites {
                document,
                prerequisites: prerequisites.into_iter().collect(),
            });
        }
        Ok(checked)
    }

    fn libraries(&self, session: &EditorSession) -> (Library, Library) {
        let mut working = session.prefabs.clone();
        let mut saved = session.prefabs.clone();
        for (&asset, id) in self.sources {
            let doc = &self.sessions[id].document;
            working.insert(asset, doc.scene.clone());
            if let Some(scene) = &doc.saved_scene {
                saved.insert(asset, (**scene).clone());
            } else {
                saved.remove(&asset);
            }
        }
        (working, saved)
    }

    fn prerequisites(&self, document: DocumentId) -> Result<BTreeSet<DocumentId>, EditorError> {
        self.analyze(document)
            .map(|(prerequisites, _)| prerequisites)
    }

    fn analyze(
        &self,
        document: DocumentId,
    ) -> Result<(BTreeSet<DocumentId>, BTreeSet<DocumentId>), EditorError> {
        let session = self.sessions[&document];
        let (working, saved) = self.libraries(session);
        let scene = &session.document.scene;
        let assets = dependencies(scene, [&working, &saved]);
        let mut checked = BTreeSet::from([document]);
        let changed: Vec<_> = assets
            .iter()
            .filter_map(|asset| {
                let &id = self.sources.get(asset)?;
                checked.insert(id);
                (working.get(asset) != saved.get(asset)).then_some((*asset, id))
            })
            .collect();
        let mut required = BTreeSet::new();
        if !self.consumer_matches(document, scene, &working, &saved)? {
            let mut candidate = working.clone();
            for &(asset, id) in &changed {
                substitute(&mut candidate, &saved, asset);
                if !self.consumer_matches(document, scene, &working, &candidate)? {
                    required.insert(id);
                    substitute(&mut candidate, &working, asset);
                }
            }
        }
        if let Some((&asset, _)) = self.sources.iter().find(|&(_, id)| *id == document) {
            for (&consumer, tab) in &self.sessions {
                let Some(saved_scene) = tab.document.saved_scene.as_deref() else {
                    continue;
                };
                if consumer == document {
                    continue;
                }
                let (working, saved) = self.libraries(tab);
                let dependencies = dependencies(saved_scene, [&saved, &working]);
                if !dependencies.contains(&asset) {
                    continue;
                }
                checked.insert(consumer);
                checked.extend(
                    dependencies
                        .iter()
                        .filter_map(|asset| self.sources.get(asset)),
                );
                let before = project(tab, saved_scene, &saved);
                let mut candidate = saved.clone();
                substitute(&mut candidate, &working, asset);
                let after = project(tab, saved_scene, &candidate);
                let after = match after {
                    Ok(after) => after,
                    Err(error) => {
                        if project(tab, saved_scene, &working).is_ok() {
                            required.extend(self.repair_dependencies(
                                tab,
                                saved_scene,
                                &working,
                                &candidate,
                                &dependencies,
                            ));
                        } else if tab.document.scene != *saved_scene {
                            required.insert(consumer);
                        } else {
                            return Err(document_error(consumer, error));
                        }
                        continue;
                    }
                };
                for target in self
                    .obligations
                    .values()
                    .filter(|target| target.scene == consumer && target.source == document)
                {
                    let before = before
                        .as_ref()
                        .ok()
                        .and_then(|scene| value(saved_scene, scene, target));
                    let after = value(saved_scene, &after, target);
                    if before == after {
                        continue;
                    }
                    let wanted = field_value(tab, &tab.document.scene, &working, target)?;
                    if wanted.is_some() && after != wanted {
                        let pending = field_value(tab, &tab.document.scene, &saved, target);
                        if pending.as_ref().is_ok_and(|value| *value == wanted)
                            || tab.document.scene != *saved_scene
                        {
                            required.insert(consumer);
                        }
                    }
                }
            }
        }
        required.remove(&document);
        Ok((required, checked))
    }

    fn repair_dependencies(
        &self,
        tab: &EditorSession,
        scene: &SceneDocument,
        working: &Library,
        candidate: &Library,
        dependencies: &BTreeSet<AssetId>,
    ) -> BTreeSet<DocumentId> {
        let mut repair = working.clone();
        let mut required = BTreeSet::new();
        for asset in dependencies {
            let Some(id) = self.sources.get(asset) else {
                continue;
            };
            if working.get(asset) != candidate.get(asset) {
                substitute(&mut repair, candidate, *asset);
                if project(tab, scene, &repair).is_err() {
                    required.insert(*id);
                    substitute(&mut repair, working, *asset);
                }
            }
        }
        required
    }

    fn consumer_matches(
        &self,
        document: DocumentId,
        scene: &SceneDocument,
        working: &Library,
        candidate: &Library,
    ) -> Result<bool, EditorError> {
        let tab = self.sessions[&document];
        let expected =
            project(tab, scene, working).map_err(|error| document_error(document, error))?;
        let Ok(projected) = project(tab, scene, candidate) else {
            return Ok(false);
        };
        for target in self
            .obligations
            .values()
            .filter(|target| target.scene == document)
        {
            if value(scene, &projected, target) != value(scene, &expected, target) {
                return Ok(false);
            }
        }
        let old = tab.document.saved_scene.as_deref();
        let Some(expected) = expected else {
            return Ok(true);
        };
        let Some(projected) = projected else {
            return Ok(false);
        };
        for origin in expected
            .provenance
            .values()
            .chain(projected.provenance.values())
        {
            let unchanged_mount = old
                .and_then(|old| row_index(old, origin.instance).map(|index| &old.entities[index]))
                .and_then(|row| row.prefab.as_ref())
                .zip(
                    row_index(scene, origin.instance)
                        .and_then(|index| scene.entities[index].prefab.as_ref()),
                )
                .is_some_and(|(old, new)| old.asset == new.asset);
            if !unchanged_mount
                && projected.resolve_target(origin.instance, &origin.child_path)
                    != expected.resolve_target(origin.instance, &origin.child_path)
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn check_cycle(&self, start: DocumentId) -> Result<(), EditorError> {
        self.visit(
            start,
            &mut Vec::new(),
            &mut BTreeSet::new(),
            &mut Vec::new(),
        )
    }

    fn visit(
        &self,
        document: DocumentId,
        path: &mut Vec<DocumentId>,
        checked: &mut BTreeSet<DocumentId>,
        order: &mut Vec<DocumentId>,
    ) -> Result<(), EditorError> {
        if let Some(index) = path.iter().position(|id| *id == document) {
            return Err(EditorError::SaveDependencyCycle(path[index..].to_vec()));
        }
        if checked.insert(document) {
            path.push(document);
            for dependency in self.prerequisites(document)? {
                self.visit(dependency, path, checked, order)?;
            }
            path.pop();
            order.push(document);
        }
        Ok(())
    }
}

fn document_error(document: DocumentId, source: EditorError) -> EditorError {
    EditorError::PrefabApplyDocument {
        document,
        source: Box::new(source),
    }
}

fn substitute(target: &mut Library, source: &Library, asset: AssetId) {
    if let Some(scene) = source.get(&asset) {
        target.insert(asset, scene.clone());
    } else {
        target.remove(&asset);
    }
}

fn dependencies(scene: &SceneDocument, libraries: [&Library; 2]) -> BTreeSet<AssetId> {
    fn mounts(scene: &SceneDocument) -> impl Iterator<Item = AssetId> + '_ {
        scene
            .entities
            .iter()
            .filter_map(|row| Some(row.prefab.as_ref()?.asset))
    }
    let mut result = BTreeSet::new();
    let mut pending: Vec<_> = mounts(scene).collect();
    while let Some(asset) = pending.pop() {
        if result.insert(asset) {
            for library in libraries {
                if let Some(source) = library.get(&asset) {
                    pending.extend(mounts(source));
                }
            }
        }
    }
    result
}

fn project(
    tab: &EditorSession,
    scene: &SceneDocument,
    library: &Library,
) -> Result<Option<std::sync::Arc<ExpandedScene>>, EditorError> {
    prefabs::expand(scene, library, &tab.registry)
}

fn value(
    authored: &SceneDocument,
    projected: &Option<std::sync::Arc<ExpandedScene>>,
    target: &ApplyTarget,
) -> Option<ComponentValue> {
    let mount = authored.entities[row_index(authored, target.instance)?]
        .prefab
        .as_ref()?;
    if mount.asset != target.asset {
        return None;
    }
    projected
        .as_ref()?
        .resolve_override(target.instance, &target.path)
        .ok()
}

fn field_value(
    tab: &EditorSession,
    scene: &SceneDocument,
    library: &Library,
    target: &ApplyTarget,
) -> Result<Option<ComponentValue>, EditorError> {
    Ok(value(scene, &project(tab, scene, library)?, target))
}
