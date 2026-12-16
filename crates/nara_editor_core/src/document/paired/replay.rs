use std::borrow::Cow;

use super::*;
use crate::{
    EditorRegistry,
    document::{prefabs, row_index},
};

struct Replay<'a> {
    sessions: &'a BTreeMap<DocumentId, &'a EditorSession>,
    sources: &'a BTreeMap<AssetId, DocumentId>,
    pairs: &'a BTreeMap<PairedTransactionId, ApplyTarget>,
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
        let mut sessions: BTreeMap<_, _> = self
            .sessions
            .iter()
            .map(|(&id, session)| (id, session))
            .collect();
        sessions.extend(replacements.iter().copied());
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
            .map(|&id| current.project(id, false).map(|value| (id, value)))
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

impl ApplyTarget {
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
            let mount = row_index(scene, self.instance)
                .and_then(|index| scene.entities[index].prefab.as_ref())
                .filter(|mount| mount.asset == self.asset)
                .ok_or(EditorError::PrefabApplyTargetChanged)?;
            if prefabs::override_source_path(
                expanded,
                library,
                self.instance,
                self.asset,
                &self.path,
            )? != self.target_source
            {
                return Err(EditorError::PrefabApplyTargetChanged);
            }
            if mount.overrides.keys().any(|key| {
                expanded
                    .parse_override(self.instance, key, registry.catalog())
                    .is_ok_and(|path| path == self.path)
            }) {
                return Err(EditorError::StalePrefabOverride);
            }
            if prefabs::applied_value(expanded, self.instance, &self.path)? != *self.expected {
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
    fn project(
        &self,
        id: DocumentId,
        history: bool,
    ) -> Result<(Library, SceneProjection), EditorError> {
        let mut library = self.libraries[&id].clone();
        for (&asset, source) in self.sources {
            library.insert(asset, self.scenes[source].as_ref().clone());
        }
        let scene = &self.scenes[&id];
        let result = (|| {
            scene.validate()?;
            Ok(SceneProjection::admitted(prefabs::expand(
                scene,
                &library,
                &self.sessions[&id].registry,
            )?))
        })();
        result
            .map(|projection| (library, projection))
            .map_err(|source| {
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
            let pair = self.sessions[&id].history.entries[index].pair;
            if let Some(pair) = pair {
                let blocked = |reason| EditorError::PairedHistoryBlocked {
                    transaction: pair.transaction,
                    blocking_doc: pair.partner,
                    reason,
                };
                let partner = self
                    .sessions
                    .get(&pair.partner)
                    .ok_or_else(|| blocked(PairedHistoryBlockReason::PartnerNotOpen))?;
                let partner_index = self
                    .index(pair.partner, forward)
                    .ok_or_else(|| blocked(PairedHistoryBlockReason::CursorNotAtBoundary))?;
                if !partner.history.entries[partner_index]
                    .pair
                    .is_some_and(|entry| {
                        entry.transaction == pair.transaction && entry.partner == id
                    })
                {
                    if pending.contains(&pair.partner) {
                        return Err(blocked(PairedHistoryBlockReason::CursorNotAtBoundary));
                    }
                    pending.push(pair.partner);
                    continue;
                }
                self.apply(pair.partner, partner_index, forward);
            }
            self.apply(id, index, forward);
            pending.pop();
            if pair.is_some() || self.sources.values().any(|source| *source == id) {
                let target = pair
                    .filter(|_| forward)
                    .map(|pair| &self.pairs[&pair.transaction]);
                for &consumer in self.sessions.keys() {
                    let projection = self.project(consumer, true)?;
                    if let Some(target) = target.filter(|target| target.scene == consumer) {
                        target.validate_redo(
                            &self.scenes[&consumer],
                            &self.sessions[&consumer].registry,
                            &projection,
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
