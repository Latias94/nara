use super::*;

/// A read-only confirmation preview. Passing it to `confirm_prefab_apply` revalidates every tab.
pub struct PrefabApplyPlan {
    workspace: DocumentRevision,
    pub(super) target: PairedTransaction,
    layer_target: PrefabLayerTarget,
    edit: PrefabFieldOverride,
    pub(super) revisions: BTreeMap<DocumentId, DocumentRevision>,
    updated_documents: BTreeMap<DocumentId, SceneDocument>,
}

impl PrefabApplyPlan {
    pub fn prefab_id(&self) -> AssetId {
        self.target.asset
    }

    pub fn instance(&self) -> EntityUuid {
        self.target.instance
    }

    pub fn override_path(&self) -> &PrefabOverridePath {
        &self.target.path
    }

    pub fn layer_target(&self) -> PrefabLayerTarget {
        self.layer_target
    }

    pub fn participants(&self) -> &[DocumentId] {
        &self.target.participants
    }

    pub fn updated_documents(&self) -> &BTreeMap<DocumentId, SceneDocument> {
        &self.updated_documents
    }

    pub fn source_after(&self) -> &SceneDocument {
        &self.updated_documents[&self.target.source]
    }

    pub fn scene_after(&self) -> &SceneDocument {
        &self.updated_documents[&self.target.scene]
    }
}

impl HistoryTransactionLink {
    pub(super) fn matches_boundary(&self, other: Option<&Self>) -> bool {
        other.is_some_and(|entry| {
            entry.transaction == self.transaction && entry.participants == self.participants
        })
    }
}

impl DocumentWorkspace {
    /// The shell supplies its active tab. A closed tab has no available actions.
    pub fn undo_status(&self, document: DocumentId) -> UndoActionStatus {
        self.history_status(document, false)
    }
    pub fn redo_status(&self, document: DocumentId) -> UndoActionStatus {
        self.history_status(document, true)
    }
    pub(super) fn history_status(&self, document: DocumentId, forward: bool) -> UndoActionStatus {
        let Some(local) = self.sessions.get(&document) else {
            return UndoActionStatus::default();
        };
        let Some(index) = local.history_index(forward) else {
            return UndoActionStatus::default();
        };
        let entry = &local.history.entries[index];
        let (undo, redo) = local.history.entries.split_at(local.history.cursor);
        let steps = if forward { redo } else { undo };
        UndoActionStatus {
            available: !self.sessions.values().any(EditorSession::gesture_active)
                && entry.pair.as_ref().is_none_or(|link| {
                    self.partner_steps(document, forward, link).is_ok()
                        && !self
                            .sessions
                            .values()
                            .any(|session| session.document.has_disk_conflict())
                }),
            label: Some(entry.label().into()),
            depth: steps.iter().filter(|step| step.is_step()).count(),
        }
    }

    pub fn undo(&mut self, document: DocumentId) -> Result<bool, EditorError> {
        self.step_history(document, false)
    }

    pub fn redo(&mut self, document: DocumentId) -> Result<bool, EditorError> {
        self.step_history(document, true)
    }

    /// Prepares an atomic Apply targeting the immediate mounted prefab or base variant.
    pub fn prepare_prefab_apply(
        &self,
        scene: DocumentId,
        edit: &PrefabFieldOverride,
    ) -> Result<PrefabApplyPlan, EditorError> {
        self.prepare_prefab_apply_to_layer(scene, edit, PrefabLayerTarget::Immediate)
    }

    /// Prepares an atomic N-document Apply targeting any ancestor layer (`Immediate`,
    /// `Asset(id)`, or `RootBase`), clearing shadowed overrides across intermediate `PrefabVariant`
    /// and nested `PrefabInstance` documents. Consumers may be Scenes, Prefabs, or PrefabVariants.
    pub fn prepare_prefab_apply_to_layer(
        &self,
        consumer: DocumentId,
        edit: &PrefabFieldOverride,
        layer_target: PrefabLayerTarget,
    ) -> Result<PrefabApplyPlan, EditorError> {
        // Source rollback also rebuilds consumer projections. Stage the same
        // cancellation without notifying observers or mutating live history.
        if self
            .sessions
            .values()
            .any(|s| s.abandoned_gesture().is_some())
        {
            let mut restored = Self {
                identity: self.identity,
                sessions: self
                    .sessions
                    .iter()
                    .map(|(&id, s)| (id, s.stage_edit()))
                    .collect(),
                sources: self.sources.clone(),
                pairs: self.pairs.clone(),
                #[cfg(any(unix, windows))]
                obligations: self.obligations.clone(),
                ..Self::default()
            };
            restored.require_idle_for_edit()?;
            let mut plan = restored.prepare_prefab_apply_to_layer(consumer, edit, layer_target)?;
            // The live revision will advance on actual rollback. Check this
            // token before polling, then rederive and compare the entire plan.
            plan.revisions = self.revisions();
            return Ok(plan);
        }
        self.require_idle()?;
        let consumer_session = self.session(consumer)?;
        let prepared = consumer_session.prepare_override_to_layer(edit, layer_target)?;
        let target_asset = prepared.target_asset;
        let component = prepared.path.component();
        let schema = consumer_session.registry.editable(component)?;
        let resolve = |asset| {
            let id = *self
                .sources
                .get(&asset)
                .ok_or(EditorError::MissingPrefab(asset))?;
            if id == consumer {
                return Err(EditorError::StalePrefabOverride);
            }
            if self.session(id)?.registry.editable(component)? != schema {
                return Err(EditorError::ReadOnlyComponent(component.clone()));
            }
            Ok(id)
        };
        let target_source_doc = resolve(target_asset)?;
        let mut updated_documents = BTreeMap::new();
        let mut intermediate_docs = Vec::new();
        for (asset, after) in prepared.intermediate_updates {
            let id = resolve(asset)?;
            intermediate_docs.push((asset, id));
            updated_documents.insert(id, after);
        }
        updated_documents.insert(target_source_doc, prepared.target_after);
        updated_documents.insert(consumer, prepared.consumer_after);
        let participants = updated_documents.keys().copied().collect();
        self.check_participants(&updated_documents)?;
        let plan = PrefabApplyPlan {
            workspace: self.identity,
            target: PairedTransaction {
                participants,
                scene: consumer,
                source: target_source_doc,
                asset: target_asset,
                consumer_asset: edit.prefab_id(),
                intermediate_docs,
                instance: edit.instance,
                path: prepared.path,
                target_source: prepared.target_source,
                expected: Arc::new(prepared.expected),
            },
            layer_target,
            edit: edit.clone(),
            revisions: self.revisions(),
            updated_documents,
        };
        self.stage_apply(&plan, PairedTransactionId(DocumentRevision::fresh()))?;
        self.check_baselines()?;
        Ok(plan)
    }

    pub fn confirm_prefab_apply(
        &mut self,
        plan: PrefabApplyPlan,
    ) -> Result<PairedTransactionId, EditorError> {
        let current = plan.revisions == self.revisions();
        self.poll_gizmo_lease()?;
        if plan.workspace != self.identity
            || !current
            || self.sources.get(&plan.target.asset) != Some(&plan.target.source)
        {
            return Err(EditorError::StalePrefabApplyPlan);
        }
        for &(inter_asset, inter_doc) in &plan.target.intermediate_docs {
            if self.sources.get(&inter_asset) != Some(&inter_doc) {
                return Err(EditorError::StalePrefabApplyPlan);
            }
        }
        self.require_idle()?;
        self.check_participants(&plan.updated_documents)?;
        let prepared = self
            .session(plan.target.scene)?
            .prepare_override_to_layer(&plan.edit, plan.layer_target)?;
        if prepared.target_after != *plan.source_after()
            || prepared.consumer_after != *plan.scene_after()
            || prepared.intermediate_updates.len() != plan.target.intermediate_docs.len()
        {
            return Err(EditorError::StalePrefabApplyPlan);
        }
        for (inter_asset, inter_after) in &prepared.intermediate_updates {
            let Some(&inter_doc) = self.sources.get(inter_asset) else {
                return Err(EditorError::StalePrefabApplyPlan);
            };
            if plan.updated_documents.get(&inter_doc) != Some(inter_after) {
                return Err(EditorError::StalePrefabApplyPlan);
            }
        }

        let transaction = PairedTransactionId(DocumentRevision::fresh());
        let (staged, projections) = self.stage_apply(&plan, transaction)?;
        self.check_baselines()
            .inspect_err(|error| self.note_history_conflict(error))?;
        #[cfg(any(unix, windows))]
        self.record_obligation(&plan.target);
        self.pairs.insert(transaction, plan.target);
        self.publish(staged, projections);
        self.prune_records();
        Ok(transaction)
    }

    fn stage_mutations<'a>(
        &self,
        mutations: impl Iterator<Item = (DocumentId, DocumentMutation<'a>)>,
        check: impl FnOnce(&[(DocumentId, &EditorSession)], &Projections) -> Result<(), EditorError>,
    ) -> Result<(Vec<(DocumentId, EditorSession)>, Projections), EditorError> {
        let mut staged = Vec::with_capacity(mutations.size_hint().0);
        for (id, mutation) in mutations {
            let mut session = self.session(id)?.stage_edit();
            session.commit_mutation(mutation);
            staged.push((id, session));
        }
        let replacements = staged
            .iter()
            .map(|(id, session)| (*id, session))
            .collect::<Vec<_>>();
        let projections = self.validate(&self.sources, &replacements, None, true)?;
        check(&replacements, &projections)?;
        Ok((staged, projections))
    }

    fn stage_apply(
        &self,
        plan: &PrefabApplyPlan,
        transaction: PairedTransactionId,
    ) -> Result<(Vec<(DocumentId, EditorSession)>, Projections), EditorError> {
        let link = HistoryTransactionLink {
            transaction,
            participants: plan.target.participants.clone(),
        };
        self.stage_mutations(
            plan.updated_documents
                .iter()
                .map(|(&id, after)| (id, DocumentMutation::Apply(after, link.clone()))),
            |_replacements, _| {
                #[cfg(any(unix, windows))]
                self.reject_save_cycles(_replacements, &plan.target)?;
                Ok(())
            },
        )
    }

    pub(crate) fn review_revisions(
        &mut self,
    ) -> Result<BTreeMap<DocumentId, DocumentRevision>, EditorError> {
        self.require_idle_for_edit()?;
        Ok(self.revisions())
    }

    pub(super) fn revisions(&self) -> BTreeMap<DocumentId, DocumentRevision> {
        self.sessions
            .iter()
            .map(|(&id, session)| (id, session.revision()))
            .collect()
    }

    fn check_participants(
        &self,
        updated: &BTreeMap<DocumentId, SceneDocument>,
    ) -> Result<(), EditorError> {
        let tabs = updated
            .keys()
            .map(|&id| self.session(id))
            .collect::<Result<Vec<_>, _>>()?;
        self.check_pair_insertion(&tabs)
    }

    pub(super) fn check_pair_insertion(
        &self,
        participants: &[&EditorSession],
    ) -> Result<(), EditorError> {
        for session in participants {
            let self_doc = session.document.scene.id;
            for link in session.history.pairs_discarded_by_push() {
                // Every remaining partner must discard the same boundary in this step.
                for blocking_doc in link.partners(self_doc) {
                    let Some(partner) = self.sessions.get(&blocking_doc) else {
                        continue;
                    };
                    if !partner.history.has_transaction(link.transaction)
                        || (participants
                            .iter()
                            .any(|s| s.document.scene.id == blocking_doc)
                            && partner
                                .history
                                .pairs_discarded_by_push()
                                .any(|other| other.transaction == link.transaction))
                    {
                        continue;
                    }
                    return Err(EditorError::PairedHistoryBlocked {
                        transaction: link.transaction,
                        blocking_doc,
                        reason: PairedHistoryBlockReason::WouldDiscardPartnerBoundary,
                    });
                }
            }
        }
        Ok(())
    }

    fn partner_steps(
        &self,
        document: DocumentId,
        forward: bool,
        link: &HistoryTransactionLink,
    ) -> Result<Vec<(&EditorSession, usize)>, EditorError> {
        let mut steps = Vec::with_capacity(link.participants.len().saturating_sub(1));
        for partner_doc in link.partners(document) {
            let blocked = |reason| EditorError::PairedHistoryBlocked {
                transaction: link.transaction,
                blocking_doc: partner_doc,
                reason,
            };
            let partner = self
                .sessions
                .get(&partner_doc)
                .ok_or_else(|| blocked(PairedHistoryBlockReason::PartnerNotOpen))?;
            if partner.gesture_active() {
                return Err(blocked(PairedHistoryBlockReason::GestureActive));
            }
            let partner_index = partner
                .history_index(forward)
                .filter(|&index| {
                    link.matches_boundary(partner.history.entries[index].pair.as_ref())
                })
                .ok_or_else(|| blocked(PairedHistoryBlockReason::CursorNotAtBoundary))?;
            steps.push((partner, partner_index));
        }
        Ok(steps)
    }

    pub(super) fn step_history(
        &mut self,
        document: DocumentId,
        forward: bool,
    ) -> Result<bool, EditorError> {
        self.poll_gizmo_lease()?;
        let local = self.session(document)?;
        local.require_idle()?;
        let Some(index) = local.history_index(forward) else {
            return Ok(false);
        };
        let Some(link) = local.history.entries[index].pair.clone() else {
            return self.edit_local(document, |session| session.step_history(forward));
        };
        let partners = self.partner_steps(document, forward, &link)?;
        self.require_idle()?;
        let target = &self.pairs[&link.transaction];
        let steps = std::iter::once((local, index)).chain(partners);
        let result = self.stage_mutations(
            steps.map(|(session, index)| {
                (
                    session.document.scene.id,
                    DocumentMutation::PairedReplay { index, forward },
                )
            }),
            |replacements, projections| {
                if forward {
                    let (_, scene) = replacements
                        .iter()
                        .find(|(id, _)| *id == target.scene)
                        .ok_or(EditorError::DocumentNotOpen(target.scene))?;
                    target.validate_redo(
                        &scene.document.scene,
                        &scene.registry,
                        &projections[&target.scene],
                    )?;
                }
                self.check_baselines()?;
                #[cfg(any(unix, windows))]
                self.reject_save_cycles(replacements, target)?;
                Ok(())
            },
        );
        let (staged, projections) = match result {
            Ok(staged) => staged,
            Err(error) => {
                self.note_history_conflict(&error);
                return Err(error);
            }
        };
        #[cfg(any(unix, windows))]
        {
            let target = target.clone();
            self.record_obligation(&target);
        }
        self.publish(staged, projections);
        self.prune_records();
        Ok(true)
    }

    pub(super) fn prune_records(&mut self) {
        let reachable: BTreeSet<_> = self
            .sessions
            .values()
            .flat_map(|session| &session.history.entries)
            .filter_map(|entry| Some(entry.pair.as_ref()?.transaction))
            .collect();
        self.pairs.retain(|id, _| reachable.contains(id));
        #[cfg(any(unix, windows))]
        self.prune_obligations();
    }

    fn check_baselines(&self) -> Result<(), EditorError> {
        #[cfg(any(unix, windows))]
        {
            let locks = crate::document::disk::lock_documents(
                self.sessions.values().filter_map(|s| s.document.path()),
                DocumentLock::deadline(),
            )?;
            for session in self.sessions.values() {
                session.document.check_locked_baseline(&locks)?;
            }
        }
        Ok(())
    }

    #[cfg(any(unix, windows))]
    fn record_obligation(&mut self, target: &PairedTransaction) {
        self.obligations
            .insert(obligation_key(target), target.clone());
    }
}

#[cfg(any(unix, windows))]
pub(super) fn obligation_key(
    target: &PairedTransaction,
) -> (DocumentId, EntityUuid, PrefabOverridePath) {
    (target.scene, target.instance, target.path.clone())
}
