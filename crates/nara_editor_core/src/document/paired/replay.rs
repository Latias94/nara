use std::borrow::Cow;

use super::*;
use crate::{EditorRegistry, document::prefabs};

struct Replay<'a> {
    sessions: &'a BTreeMap<DocumentId, &'a EditorSession>,
    sources: &'a BTreeMap<AssetId, DocumentId>,
    pairs: &'a BTreeMap<PairedTransactionId, PairedTransaction>,
    libraries: &'a BTreeMap<DocumentId, Library>,
    scenes: BTreeMap<DocumentId, Cow<'a, SceneDocument>>,
    cursors: BTreeMap<DocumentId, usize>,
}

impl DocumentWorkspace {
    pub(super) fn validate(
        &self,
        sources: &BTreeMap<AssetId, DocumentId>,
        replacements: &[(DocumentId, &EditorSession)],
        closing: Option<DocumentId>,
        histories: bool,
    ) -> Result<Projections, EditorError> {
        let mut sessions = self.session_overlay(replacements);
        sessions.retain(|id, _| Some(*id) != closing);
        let mut external = Library::new();
        for session in sessions.values() {
            for (&asset, scene) in &session.prefabs {
                external.entry(asset).or_insert_with(|| scene.clone());
            }
        }
        let libraries = sessions
            .iter()
            .map(|(&id, session)| {
                let mut library = external.clone();
                library.extend(session.prefabs.clone());
                for &asset in sources.keys() {
                    library.remove(&asset);
                    #[cfg(any(unix, windows))]
                    if Some(sources[&asset]) == closing
                        && let Some(saved) = &self.sessions[&sources[&asset]].document.saved_scene
                    {
                        library.insert(asset, (**saved).clone());
                    }
                }
                (id, library)
            })
            .collect();
        let mut sources = sources.clone();
        sources.retain(|_, id| Some(*id) != closing);
        let fresh = || Replay {
            sessions: &sessions,
            sources: &sources,
            pairs: &self.pairs,
            libraries: &libraries,
            scenes: sessions
                .iter()
                .map(|(&id, session)| (id, Cow::Borrowed(&session.document.scene)))
                .collect(),
            cursors: sessions
                .iter()
                .map(|(&id, session)| (id, session.history.cursor))
                .collect(),
        };
        let current = fresh();
        let projections = sessions
            .keys()
            .map(|&id| {
                current
                    .project(id, false)
                    .map(|value| (id, (current.library(id), value)))
            })
            .collect::<Result<_, _>>()?;
        if histories {
            for &id in sessions.keys() {
                for forward in [false, true] {
                    let mut replay = fresh();
                    while replay.index(id, forward).is_some() {
                        replay.step(id, forward)?;
                    }
                }
            }
        }
        Ok(projections)
    }
}

impl PairedTransaction {
    pub(super) fn validate_redo(
        &self,
        scene: &SceneDocument,
        registry: &EditorRegistry,
        (library, projection): &(Library, SceneProjection),
    ) -> Result<(), EditorError> {
        let validate = || {
            let expanded = projection
                .expanded()
                .ok_or(EditorError::PrefabApplyTargetChanged)?;
            let mut overrides = prefabs::redo_overrides(
                scene,
                expanded,
                self.instance,
                self.consumer_asset,
                registry.catalog(),
            )?;
            if prefabs::override_source_path(
                scene,
                library,
                self.instance,
                self.consumer_asset,
                &self.path,
            )? != self.target_source
            {
                return Err(EditorError::PrefabApplyTargetChanged);
            }
            if overrides.any(|path| path == self.path) {
                return Err(EditorError::StalePrefabOverride);
            }
            if prefabs::applied_value_with_catalog(
                scene,
                expanded,
                self.instance,
                &self.path,
                registry.catalog(),
            )? != *self.expected
            {
                return Err(EditorError::PrefabApplyChangedValue);
            }
            Ok(())
        };
        validate().map_err(|source| history_error(self.scene, source))
    }
}

fn history_error(document: DocumentId, source: EditorError) -> EditorError {
    EditorError::PrefabApplyDocument {
        document,
        source: Box::new(EditorError::PrefabHistoryWouldBreak(Box::new(source))),
    }
}

impl Replay<'_> {
    // Only publication and redo verification need an owned library. Replaying a
    // historical step resolves reachable prefabs directly against the staged rows.
    fn library(&self, id: DocumentId) -> Library {
        let mut library = self.libraries[&id].clone();
        library.extend(
            self.sources
                .iter()
                .map(|(&asset, source)| (asset, self.scenes[source].as_ref().clone())),
        );
        library
    }

    fn project(&self, id: DocumentId, history: bool) -> Result<SceneProjection, EditorError> {
        let scene = &self.scenes[&id];
        let self_asset = self
            .sources
            .iter()
            .find(|&(_, &doc_id)| doc_id == id)
            .map(|(&asset, _)| asset)
            .or(self.sessions[&id].asset_id);
        let result = (|| {
            scene.validate()?;
            let expanded = prefabs::expand_resolving_for_asset(
                scene,
                self_asset,
                self.sessions[&id].registry.draft_catalog(),
                |asset| {
                    self.sources
                        .get(&asset)
                        .map(|source| self.scenes[source].as_ref())
                        .or_else(|| self.libraries[&id].get(&asset))
                },
            )?;
            Ok(SceneProjection::admitted(expanded))
        })();
        result.map_err(|source| {
            if history {
                history_error(id, source)
            } else {
                EditorError::PrefabApplyDocument {
                    document: id,
                    source: Box::new(source),
                }
            }
        })
    }

    fn index(&self, id: DocumentId, forward: bool) -> Option<usize> {
        self.sessions[&id]
            .history
            .step_index(self.cursors[&id], forward)
    }

    fn apply(&mut self, id: DocumentId, index: usize, forward: bool) {
        self.sessions[&id].history.entries[index].patch().apply(
            self.scenes.get_mut(&id).expect("open document").to_mut(),
            forward,
        );
        self.cursors.insert(id, index + usize::from(forward));
    }

    fn step(&mut self, id: DocumentId, forward: bool) -> Result<(), EditorError> {
        let mut pending = vec![id];
        while let Some(&id) = pending.last() {
            let index = self.index(id, forward).expect("reachable history entry");
            let link = self.sessions[&id].history.entries[index].pair.clone();
            if let Some(link) = &link {
                // Check ALL N participants of this transaction; unwind any partner that has a
                // newer/overlapping transaction ahead of `link` (e.g., T2(B, D) before T1(A, B, C)).
                let mut partner_indices = Vec::with_capacity(link.participants.len());
                let mut unwind_partner = None;
                for partner_doc in link.partners(id) {
                    let blocked = |reason| EditorError::PairedHistoryBlocked {
                        transaction: link.transaction,
                        blocking_doc: partner_doc,
                        reason,
                    };
                    let partner = self
                        .sessions
                        .get(&partner_doc)
                        .ok_or_else(|| blocked(PairedHistoryBlockReason::PartnerNotOpen))?;
                    let partner_index = self
                        .index(partner_doc, forward)
                        .ok_or_else(|| blocked(PairedHistoryBlockReason::CursorNotAtBoundary))?;
                    let matches =
                        link.matches_boundary(partner.history.entries[partner_index].pair.as_ref());
                    if !matches {
                        if pending.contains(&partner_doc) {
                            return Err(blocked(PairedHistoryBlockReason::CursorNotAtBoundary));
                        }
                        unwind_partner = Some(partner_doc);
                        break;
                    }
                    partner_indices.push((partner_doc, partner_index));
                }
                if let Some(partner_doc) = unwind_partner {
                    pending.push(partner_doc);
                    continue;
                }
                for (partner_doc, partner_index) in partner_indices {
                    self.apply(partner_doc, partner_index, forward);
                }
            }
            self.apply(id, index, forward);
            pending.pop();
            if link.is_some() || self.sources.values().any(|source| *source == id) {
                let target = link
                    .as_ref()
                    .filter(|_| forward)
                    .and_then(|link| self.pairs.get(&link.transaction));
                for &consumer in self.sessions.keys() {
                    let projection = self.project(consumer, true)?;
                    if let Some(target) = target.filter(|target| target.scene == consumer) {
                        target.validate_redo(
                            &self.scenes[&consumer],
                            &self.sessions[&consumer].registry,
                            &(self.library(consumer), projection),
                        )?;
                    }
                }
            } else {
                self.project(id, true)?;
            }
        }
        Ok(())
    }
}
