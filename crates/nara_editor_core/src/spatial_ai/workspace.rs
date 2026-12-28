use std::{
    collections::BTreeSet,
    ops::Deref,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use crate::{
    DocumentWorkspace, DocumentWorkspaceChange, DocumentWorkspaceEdit, DocumentWorkspaceObserver,
    EditorCommand, EditorError, EditorGesture, EditorRegistry, EditorSession, PairedTransactionId,
    PrefabApplyPlan, SelectionState,
};
use nara_core::{AssetId, DocumentId, EntityUuid};
use nara_dev_protocol::editor_ipc::{
    EditorIpcErrorCode, ProposalDecisionWire, ProposalStateWire, SubmitProposalWire,
};
use nara_scene::authoring::{AuthoringSpatialSnapshot, SceneDocumentError};

use super::{
    LocalSceneSpatialQuery, ProposalDecisionResult, ProposalError, ProposalStatus, ProposalStore,
    SpatialQueryProvider, check_references,
};

/// Owns a document workspace and the proposal queue observing its edits.
pub struct ProposalWorkspace {
    documents: DocumentWorkspace,
    proposals: ProposalObserver,
}

#[derive(Clone)]
struct ProposalObserver(Arc<Mutex<ProposalStore>>);

impl ProposalObserver {
    fn store(&self) -> MutexGuard<'_, ProposalStore> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl DocumentWorkspaceObserver for ProposalObserver {
    fn workspace_changed(&mut self, change: DocumentWorkspaceChange<'_>) {
        let mut proposals = self.store();
        match change {
            DocumentWorkspaceChange::Opened(session) => {
                proposals.observe(session);
            }
            DocumentWorkspaceChange::Closed(document) => proposals.close_document(document),
            DocumentWorkspaceChange::Edited => proposals.invalidate_consumer_conflicts(),
            DocumentWorkspaceChange::GestureStarted {
                prefab_source,
                reservation,
            } => {
                proposals.set_source_preview(prefab_source);
                if let Some(session) = reservation {
                    proposals.refresh_document(session);
                }
            }
            DocumentWorkspaceChange::GestureEnded => {
                proposals.release_promotion();
                proposals.set_source_preview(false);
                proposals.invalidate_consumer_conflicts();
            }
            DocumentWorkspaceChange::GestureRefreshed(session) => {
                proposals.refresh_document(session)
            }
            DocumentWorkspaceChange::ReviewedGizmoCommitted {
                review_id,
                document,
            } => proposals.finish_promotion(review_id, document),
        }
    }

    fn validate_gizmo_start(
        &mut self,
        review_id: &str,
        document: DocumentId,
        entities: &BTreeSet<EntityUuid>,
    ) -> Result<(), EditorError> {
        self.store()
            .validate_promotion(review_id, document, entities)
    }

    fn validate_gizmo_commit(
        &mut self,
        review_id: &str,
        baseline: &EditorSession,
        candidate: &EditorSession,
    ) -> Result<(), EditorError> {
        self.store().check_promotion(review_id, baseline, candidate)
    }
}

impl Default for ProposalWorkspace {
    fn default() -> Self {
        Self::with_spatial_queries(LocalSceneSpatialQuery::default())
    }
}

impl Deref for ProposalWorkspace {
    type Target = DocumentWorkspace;

    fn deref(&self) -> &Self::Target {
        &self.documents
    }
}

impl<'a> From<&'a mut ProposalWorkspace> for DocumentWorkspaceEdit<'a> {
    fn from(workspace: &'a mut ProposalWorkspace) -> Self {
        Self::from(&mut workspace.documents)
    }
}

macro_rules! forward_document_edits {
    ($(fn $method:ident($($arg:ident: $ty:ty),*) -> $result:ty;)*) => {
        $(pub fn $method(&mut self, $($arg: $ty),*) -> $result {
            self.documents.$method($($arg),*)
        })*
    };
}

impl ProposalWorkspace {
    forward_document_edits! {
        fn open_scene(session: EditorSession) -> Result<DocumentId, EditorError>;
        fn open_prefab(asset: AssetId, session: EditorSession) -> Result<DocumentId, EditorError>;
        fn close_document(document: DocumentId) -> Result<(), EditorError>;
        fn set_registry_all(registry: EditorRegistry) -> Result<Vec<SceneDocumentError>, EditorError>;
        fn selection_mut(document: DocumentId) -> Result<&mut SelectionState, EditorError>;
        fn apply(document: DocumentId, command: EditorCommand) -> Result<bool, EditorError>;
        fn undo(document: DocumentId) -> Result<bool, EditorError>;
        fn redo(document: DocumentId) -> Result<bool, EditorError>;
        fn copy_selected_entities(document: DocumentId) -> Result<bool, EditorError>;
        fn paste_clipboard_entities(document: DocumentId) -> Result<Vec<EntityUuid>, EditorError>;
        fn confirm_prefab_apply(plan: PrefabApplyPlan) -> Result<PairedTransactionId, EditorError>;
        fn poll_gizmo_lease() -> Result<bool, EditorError>;
        fn begin_gesture(document: DocumentId) -> Result<EditorGesture, EditorError>;
        fn apply_gesture(document: DocumentId, gesture: &EditorGesture, command: EditorCommand) -> Result<bool, EditorError>;
        fn end_gesture(document: DocumentId, gesture: &EditorGesture) -> Result<bool, EditorError>;
        fn cancel_gesture(document: DocumentId, gesture: &EditorGesture) -> Result<bool, EditorError>;
    }

    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_spatial_queries(query: impl SpatialQueryProvider + 'static) -> Self {
        let proposals = ProposalObserver(Arc::new(Mutex::new(ProposalStore::new(query))));
        Self {
            documents: DocumentWorkspace::with_observer(proposals.clone()),
            proposals,
        }
    }

    /// Returns and remembers the authoring cut used for proposal reads.
    pub fn authoring_snapshot(
        &mut self,
        document: DocumentId,
    ) -> Result<AuthoringSpatialSnapshot, EditorError> {
        self.documents.poll_gizmo_lease()?;
        let session = self.documents.session(document)?;
        Ok(self.proposals.store().observe(session))
    }

    pub fn query_prefab_provenance(
        &mut self,
        query: &nara_dev_protocol::editor_ipc::QueryPrefabProvenanceWire,
    ) -> Result<
        nara_dev_protocol::editor_ipc::PrefabProvenanceReplyWire,
        (nara_dev_protocol::editor_ipc::EditorIpcErrorCode, String),
    > {
        let _ = self.documents.poll_gizmo_lease();
        self.documents.query_prefab_provenance(query)
    }

    pub fn submit_proposal(
        &mut self,
        proposal: SubmitProposalWire,
    ) -> Result<ProposalStatus, ProposalError> {
        self.documents.poll_gizmo_lease()?;
        let session = self.documents.session(proposal.document_id).ok();
        self.proposals.store().submit(proposal, session)
    }

    pub fn proposal_status(&mut self, proposal_id: &str) -> Result<ProposalStatus, ProposalError> {
        self.documents.poll_gizmo_lease()?;
        let mut proposals = self.proposals.store();
        let document = proposals.document(proposal_id)?;
        proposals.status(proposal_id, self.documents.session(document).ok())
    }

    /// Lists undecided proposals across all open documents, excluding retained decision receipts.
    pub fn queued_proposals(&self) -> impl ExactSizeIterator<Item = String> + use<> {
        self.proposals
            .store()
            .queued_ids()
            .map(str::to_owned)
            .collect::<Vec<_>>()
            .into_iter()
    }

    pub fn queued_proposal_count(&self) -> usize {
        self.proposals.store().queued_ids().len()
    }

    /// Returns the exact submitted operations for local review while the proposal is queued.
    pub fn proposal_submission(&self, proposal_id: &str) -> Option<Arc<SubmitProposalWire>> {
        self.proposals.store().submission(proposal_id)
    }

    /// This local review entry point uses the same edit and history path as human authoring.
    pub fn decide_proposal(
        &mut self,
        decision: ProposalDecisionWire,
    ) -> Result<ProposalDecisionResult, ProposalError> {
        self.poll_gizmo_lease()?;
        let (id, subset) = match decision {
            ProposalDecisionWire::AcceptAll { proposal_id } => (proposal_id, None),
            ProposalDecisionWire::AcceptSubset {
                proposal_id,
                accepted_entities,
            } => (proposal_id, Some(accepted_entities.into_iter().collect())),
            ProposalDecisionWire::PromoteToGizmo {
                proposal_id,
                entity,
            } => return self.promote_to_gizmo(proposal_id, entity),
            ProposalDecisionWire::Reject { proposal_id } => {
                let mut proposals = self.proposals.store();
                let document = proposals.document(&proposal_id)?;
                if self
                    .documents
                    .session(document)
                    .ok()
                    .and_then(EditorSession::gizmo_lease)
                    .and_then(|lease| lease.proposal_id())
                    == Some(&proposal_id)
                {
                    return Err(ProposalError::new(
                        EditorIpcErrorCode::Conflict,
                        "finish or cancel the promoted gesture before reviewing this proposal",
                    ));
                }
                let status = proposals.finish(&proposal_id, ProposalStateWire::Rejected)?;
                return Ok(ProposalDecisionResult {
                    status,
                    gizmo_lease: None,
                });
            }
        };
        let revisions = self.documents.review_revisions()?;
        let (document, review) = {
            let mut proposals = self.proposals.store();
            let document = proposals.document(&id)?;
            let session = self.documents.session(document)?;
            (
                document,
                proposals.prepare_review(&id, session, subset.as_ref())?,
            )
        };
        if self.documents.review_revisions()? != revisions {
            return Err(ProposalError::new(
                EditorIpcErrorCode::Conflict,
                "document or prefab changed during review",
            ));
        }
        let result = self.documents.apply_with_consumer_validation(
            document,
            review.command,
            |consumer, before, after| {
                let dangling = check_references(before, after);
                if !dangling.is_empty() {
                    return Err(EditorError::DanglingConsumerReferences {
                        document: consumer,
                        entities: dangling.into_iter().collect(),
                    });
                }
                Ok(())
            },
        );
        // Only an explicitly converged merge can be accepted without an
        // effective edit. Other no-ops remain available for review.
        if matches!(result, Ok(false)) && !review.converged {
            return Err(ProposalError::new(
                EditorIpcErrorCode::Conflict,
                "the reviewed edit leaves the document unchanged",
            ));
        }
        let mut proposals = self.proposals.store();
        if let Err(error) = result {
            if let EditorError::DanglingConsumerReferences { entities, .. } = &error {
                proposals.consumer_conflict(&id, entities, error.to_string());
            }
            return Err(error.into());
        }
        let status = proposals.finish(&id, ProposalStateWire::Accepted)?;
        Ok(ProposalDecisionResult {
            status,
            gizmo_lease: None,
        })
    }

    fn promote_to_gizmo(
        &mut self,
        id: String,
        entity: EntityUuid,
    ) -> Result<ProposalDecisionResult, ProposalError> {
        let revisions = self.documents.review_revisions()?;
        let (document, review) = {
            let mut proposals = self.proposals.store();
            let document = proposals.document(&id)?;
            let session = self.documents.session(document)?;
            (
                document,
                proposals.prepare_promotion(&id, session, BTreeSet::from([entity]))?,
            )
        };
        if !self
            .documents
            .review_revisions()
            .is_ok_and(|current| current == revisions)
        {
            self.proposals.store().release_promotion();
            return Err(ProposalError::new(
                EditorIpcErrorCode::Conflict,
                "document or prefab changed during review",
            ));
        }
        let lease =
            match self
                .documents
                .begin_reviewed_gizmo_gesture(document, [entity], id.clone())
            {
                Ok(lease) => lease,
                Err(error) => {
                    self.proposals.store().release_promotion();
                    return Err(error.into());
                }
            };
        match self
            .documents
            .apply_gesture(document, lease.gesture(), review.command)
        {
            Ok(true) => {}
            outcome => {
                self.documents.cancel_gesture(document, lease.gesture())?;
                return Err(match outcome {
                    Err(error) => error.into(),
                    Ok(_) => ProposalError::new(
                        EditorIpcErrorCode::Conflict,
                        "the reviewed edit leaves the document unchanged",
                    ),
                });
            }
        }
        Ok(ProposalDecisionResult {
            status: self.proposal_status(&id)?,
            gizmo_lease: Some(lease),
        })
    }
}

#[cfg(any(unix, windows))]
mod native_document_edits {
    use std::{collections::BTreeMap, path::Path};

    use crate::{EditorDocument, EditorProject, ProjectError, WorkspaceSaveSummary};
    use nara_core::vfs::VfsPath;
    use nara_scene::authoring::SceneDocument;

    use super::{AssetId, DocumentId, EditorError, ProposalWorkspace};

    impl ProposalWorkspace {
        forward_document_edits! {
            fn reload_document(document: DocumentId) -> Result<bool, EditorError>;
            fn reload_sources(document: DocumentId, disk: Option<EditorDocument>, prefabs: BTreeMap<AssetId, SceneDocument>) -> Result<bool, EditorError>;
            fn reload_open_sources(disks: BTreeMap<DocumentId, EditorDocument>, prefabs: BTreeMap<AssetId, SceneDocument>) -> Result<bool, EditorError>;
            fn enable_autosave(document: DocumentId, root: &Path) -> Result<(), EditorError>;
            fn restore_autosave_recovery(document: DocumentId, project: &EditorProject) -> Result<bool, EditorError>;
            fn discard_autosave_recovery(document: DocumentId) -> Result<(), EditorError>;
            fn save_selected(project: &mut EditorProject, asset_for: impl Fn(DocumentId) -> Option<AssetId>, pending_drafts: usize, active: Option<DocumentId>) -> WorkspaceSaveSummary;
            fn save_scene_copy(project: &mut EditorProject, document: DocumentId, new_id: DocumentId, path: &VfsPath) -> Result<(AssetId, WorkspaceSaveSummary), ProjectError>;
            fn save_new_scene(project: &mut EditorProject, document: DocumentId, path: &VfsPath, pending_drafts: usize) -> Result<(AssetId, WorkspaceSaveSummary), ProjectError>;
        }
    }
}
