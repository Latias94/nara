use super::super::prefab_apply::obligation_key;
use super::*;
use nara_scene::authoring::prefab::ExpandedScene;

type Sessions<'a> = BTreeMap<DocumentId, &'a EditorSession>;
type Obligations = BTreeMap<(DocumentId, EntityUuid, PrefabOverridePath), PairedTransaction>;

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
        self.with_planning_state(|state| state.plan(|_| true))
    }

    /// Plans disk-backed writes in dependency order while leaving untitled scenes for Save As.
    pub fn prepare_save_path_backed(&self) -> Result<SavePlan, EditorError> {
        self.with_planning_state(|state| state.plan(|session| session.document.path().is_some()))
    }

    // Inspect the same cut a mutable save/close would see after cancellation.
    // SaveState overlays open prefab sources on each consumer's library.
    fn with_planning_state<T>(
        &self,
        plan: impl FnOnce(&SaveState<'_>) -> Result<T, EditorError>,
    ) -> Result<T, EditorError> {
        let mut restored = Vec::new();
        for (&id, session) in &self.sessions {
            if session.gesture.is_some() {
                restored.push((id, session.snapshot_for_background()?));
            }
        }
        let mut state = self.save_state();
        state
            .sessions
            .extend(restored.iter().map(|(id, session)| (*id, session)));
        plan(&state)
    }

    pub fn prepare_close(&self, pending_drafts: usize) -> Result<CloseRequirements, EditorError> {
        self.with_planning_state(|state| {
            let mut requirements = CloseRequirements {
                pending_drafts,
                dirty_documents: Vec::new(),
                untitled_documents: Vec::new(),
                prefab_save_order: state.plan(|_| true)?.order,
            };
            for (&id, session) in &state.sessions {
                if session.is_dirty() {
                    requirements.dirty_documents.push(id);
                    if session.document.path().is_none() {
                        requirements.untitled_documents.push(id);
                    }
                }
            }
            Ok(requirements)
        })
    }

    pub(in crate::document::paired) fn prune_obligations(&mut self) {
        let state = self.save_state();
        let settled: Vec<_> = self
            .obligations
            .iter()
            .filter_map(|(key, target)| {
                let scene = state.sessions.get(&target.scene)?;
                let (working, saved) = state.libraries(scene);
                let mut restored = working.clone();
                // Every upstream participant (target source + modified intermediates) must have a
                // saved baseline matching the effective intended value before settling.
                let upstream_assets: Vec<(AssetId, DocumentId)> =
                    std::iter::once((target.asset, target.source))
                        .chain(target.intermediate_docs.iter().copied())
                        .collect();
                for &(asset, doc_id) in &upstream_assets {
                    let saved_doc = state
                        .sessions
                        .get(&doc_id)?
                        .document
                        .saved_scene
                        .as_deref()?;
                    restored.insert(asset, saved_doc.clone());
                }
                let intended = field_value(scene, &scene.document.scene, &working, target).ok()?;
                if field_value(scene, &scene.document.scene, &restored, target).ok()? != intended {
                    return None;
                }
                if let Some(saved_scene) = &scene.document.saved_scene {
                    let mut candidate = saved.clone();
                    for &(asset, _) in &upstream_assets {
                        substitute(&mut candidate, &working, asset);
                    }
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

    pub(in crate::document::paired) fn validate_saved_reloads(
        &self,
        replacements: &[(DocumentId, &EditorSession)],
        changed: &BTreeSet<DocumentId>,
    ) -> Result<(), EditorError> {
        let previous = self.save_state();
        let state = SaveState {
            sessions: self.session_overlay(replacements),
            sources: &self.sources,
            obligations: &self.obligations,
        };
        let mut changed_sources: BTreeSet<_> = self
            .sources
            .iter()
            .filter_map(|(&asset, id)| changed.contains(id).then_some(asset))
            .collect();
        for &(id, next) in replacements {
            let old = &self.sessions[&id].prefabs;
            changed_sources.extend(next.prefabs.iter().filter_map(|(&asset, scene)| {
                (!self.sources.contains_key(&asset) && old.get(&asset) != Some(scene))
                    .then_some(asset)
            }));
        }
        for (&id, &session) in &state.sessions {
            let Some(scene) = &session.document.saved_scene else {
                continue;
            };
            if !changed.contains(&id) && changed_sources.is_empty() {
                continue;
            }
            let (_, library) = state.libraries(session);
            if !changed.contains(&id) {
                let (_, old) = previous.libraries(previous.sessions[&id]);
                if dependencies(scene, [&old, &library]).is_disjoint(&changed_sources) {
                    continue;
                }
            }
            project(session, scene, &library).map_err(|error| document_error(id, error))?;
        }
        Ok(())
    }

    pub(in crate::document::paired) fn reject_save_cycles(
        &self,
        replacements: &[(DocumentId, &EditorSession)],
        target: &PairedTransaction,
    ) -> Result<(), EditorError> {
        let mut obligations = self.obligations.clone();
        obligations.insert(obligation_key(target), target.clone());
        let state = SaveState {
            sessions: self.session_overlay(replacements),
            sources: &self.sources,
            obligations: &obligations,
        };
        for &participant in target.participants.iter() {
            state.check_cycle(participant)?;
        }
        Ok(())
    }

    /// Prerequisites include ordinary consumers, not only participants in paired Undo.
    pub fn save_prerequisites(&self, document: DocumentId) -> Result<Vec<DocumentId>, EditorError> {
        self.session(document)?;
        self.with_planning_state(|state| Ok(state.prerequisites(document)?.into_iter().collect()))
    }

    fn save_state(&self) -> SaveState<'_> {
        SaveState {
            sessions: self.session_overlay(&[]),
            sources: &self.sources,
            obligations: &self.obligations,
        }
    }

    pub(super) fn admit_publication(
        &self,
        id: DocumentId,
        sessions: Sessions<'_>,
    ) -> Result<BTreeSet<DocumentId>, EditorError> {
        let state = SaveState {
            sessions,
            sources: &self.sources,
            obligations: &self.obligations,
        };
        state.admit(id)
    }
}

struct SaveState<'a> {
    sessions: Sessions<'a>,
    sources: &'a BTreeMap<AssetId, DocumentId>,
    obligations: &'a Obligations,
}

impl SaveState<'_> {
    fn plan(&self, include: impl Fn(&EditorSession) -> bool) -> Result<SavePlan, EditorError> {
        let mut order = Vec::new();
        let mut checked = BTreeSet::new();
        for (&id, session) in &self.sessions {
            if session.is_dirty() && include(session) {
                self.visit(id, &mut Vec::new(), &mut checked, &mut order)?;
            }
        }
        Ok(SavePlan { order })
    }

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
        // Unified CAS preflight: include every open participant of any active transaction
        // obligation involving `document`.
        for target in self
            .obligations
            .values()
            .filter(|target| target.participants.contains(&document))
        {
            checked.extend(target.participants.iter().copied());
        }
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
        // For multi-level transactions where `document` is an intermediate variant/mount whose
        // shadowed override was cleared, saving `document` ahead of ANY deeper unsaved
        // intermediate participant or `target.source` would expose stale values on disk.
        for target in self.obligations.values() {
            let Some(idx) = target
                .intermediate_docs
                .iter()
                .position(|&(_, doc_id)| doc_id == document)
            else {
                continue;
            };
            let deeper_upstreams = target.intermediate_docs[idx + 1..]
                .iter()
                .copied()
                .chain(std::iter::once((target.asset, target.source)));
            for (upstream_asset, upstream_doc) in deeper_upstreams {
                if upstream_doc == document {
                    continue;
                }
                if let Some(upstream_tab) = self.sessions.get(&upstream_doc)
                    && upstream_tab.document.saved_scene.as_deref()
                        != Some(&upstream_tab.document.scene)
                {
                    checked.insert(upstream_doc);
                    let mut candidate = working.clone();
                    substitute(&mut candidate, &saved, upstream_asset);
                    if project(session, scene, &working).ok()
                        != project(session, scene, &candidate).ok()
                    {
                        required.insert(upstream_doc);
                    }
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
                for target in self.obligations.values().filter(|target| {
                    target.scene == consumer
                        && (target.source == document
                            || target
                                .intermediate_docs
                                .iter()
                                .any(|&(_, doc_id)| doc_id == document))
                }) {
                    let before = before
                        .as_ref()
                        .ok()
                        .and_then(|scene| value(tab, saved_scene, scene, target));
                    let after = value(tab, saved_scene, &after, target);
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
            if value(tab, scene, &projected, target) != value(tab, scene, &expected, target) {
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
        if scene.variant.is_some() {
            let unchanged_base = old
                .and_then(|old| old.variant.as_ref())
                .zip(scene.variant.as_ref())
                .is_some_and(|(old, new)| old.base_prefab == new.base_prefab);
            if !unchanged_base && projected.document.entities != expected.document.entities {
                return Ok(false);
            }
        }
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

pub(super) fn dependencies(scene: &SceneDocument, libraries: [&Library; 2]) -> BTreeSet<AssetId> {
    let mut result = BTreeSet::new();
    let mut pending: Vec<_> = prefabs::prefab_references(scene).collect();
    while let Some(asset) = pending.pop() {
        if result.insert(asset) {
            for library in libraries {
                if let Some(source) = library.get(&asset) {
                    pending.extend(prefabs::prefab_references(source));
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
    prefabs::expand_strict(scene, tab.asset_id, library, &tab.registry)
}

fn value(
    tab: &EditorSession,
    authored: &SceneDocument,
    projected: &Option<std::sync::Arc<ExpandedScene>>,
    target: &PairedTransaction,
) -> Option<ComponentValue> {
    prefabs::consumer_overrides(authored, target.instance, target.consumer_asset)?;
    prefabs::applied_value_with_catalog(
        authored,
        projected.as_deref()?,
        target.instance,
        &target.path,
        tab.registry.catalog(),
    )
    .ok()
}

fn field_value(
    tab: &EditorSession,
    scene: &SceneDocument,
    library: &Library,
    target: &PairedTransaction,
) -> Result<Option<ComponentValue>, EditorError> {
    Ok(value(tab, scene, &project(tab, scene, library)?, target))
}
