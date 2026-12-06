use nara_core::editor_ipc::{
    EditorIpcErrorCode, ProposalDecisionWire, ProposalStateWire, SubmitProposalWire,
};
use nara_scene::authoring::AuthoringSpatialSnapshot;

use super::*;
use crate::spatial_ai::{
    ProposalDecisionResult, ProposalError, ProposalStatus, SpatialQueryProvider,
};

impl PrefabApplyWorkspace {
    pub fn with_spatial_queries(query: impl SpatialQueryProvider + 'static) -> Self {
        Self {
            proposals: ProposalStore::new(query),
            ..Self::default()
        }
    }

    /// Returns and remembers the authoring cut used for proposal reads.
    pub fn authoring_snapshot(
        &mut self,
        document: DocumentId,
    ) -> Result<AuthoringSpatialSnapshot, EditorError> {
        let session = self
            .sessions
            .get(&document)
            .ok_or(EditorError::DocumentNotOpen(document))?;
        Ok(self.proposals.observe(session))
    }

    pub fn submit_proposal(
        &mut self,
        proposal: SubmitProposalWire,
    ) -> Result<ProposalStatus, ProposalError> {
        let session = self.sessions.get(&proposal.document_id);
        self.proposals.submit(proposal, session)
    }

    pub fn proposal_status(&mut self, proposal_id: &str) -> Result<ProposalStatus, ProposalError> {
        let document = self.proposals.document(proposal_id)?;
        self.proposals
            .status(proposal_id, self.sessions.get(&document))
    }

    /// This local review entry point uses the same edit and history path as human authoring.
    pub fn decide_proposal(
        &mut self,
        decision: ProposalDecisionWire,
    ) -> Result<ProposalDecisionResult, ProposalError> {
        let (id, subset, promotion) = match decision {
            ProposalDecisionWire::AcceptAll { proposal_id } => (proposal_id, None, None),
            ProposalDecisionWire::AcceptSubset {
                proposal_id,
                accepted_entities,
            } => (
                proposal_id,
                Some(accepted_entities.into_iter().collect()),
                None,
            ),
            ProposalDecisionWire::PromoteToGizmo {
                proposal_id,
                entity,
            } => (proposal_id, Some(BTreeSet::from([entity])), Some(entity)),
            ProposalDecisionWire::Reject { proposal_id } => {
                let document = self.proposals.document(&proposal_id)?;
                if self
                    .sessions
                    .get(&document)
                    .and_then(EditorSession::gizmo_lease)
                    .and_then(|lease| lease.proposal_id())
                    == Some(&proposal_id)
                {
                    return Err(ProposalError::new(
                        EditorIpcErrorCode::Conflict,
                        "finish or cancel the promoted gesture before reviewing this proposal",
                    ));
                }
                let status =
                    self.proposals
                        .finish(&proposal_id, ProposalStateWire::Rejected, None)?;
                return Ok(ProposalDecisionResult {
                    status,
                    gizmo_lease: None,
                });
            }
        };
        let document = self.proposals.document(&id)?;
        let session = self
            .sessions
            .get(&document)
            .ok_or(EditorError::DocumentNotOpen(document))?;
        let review = self
            .proposals
            .prepare_review(&id, session, subset.as_ref())?;
        if let Some(entity) = promotion {
            // A promotion reviews this entity as a subset. Committing accepts that edit;
            // cancelling leaves the entire proposal queued for review.
            self.require_idle()?;
            let baseline = self.sessions[&document].authoring_snapshot();
            let lease = self
                .session_mut(document)?
                .begin_gizmo_gesture_for([entity], Some(id.clone()))?;
            if let Err(error) = self.apply_gesture(document, lease.gesture(), review.command) {
                self.session_mut(document)?.cancel_gesture(lease.gesture());
                return Err(error.into());
            }
            self.proposals.start_promotion(&id, baseline);
            let status = self.proposal_status(&id)?;
            return Ok(ProposalDecisionResult {
                status,
                gizmo_lease: Some(lease),
            });
        }
        self.edit_local(document, |session| session.apply(review.command))?;
        let status =
            self.proposals
                .finish(&id, ProposalStateWire::Accepted, Some(review.status))?;
        self.invalidate_proposal_badges();
        Ok(ProposalDecisionResult {
            status: self.proposal_status(&id).unwrap_or(status),
            gizmo_lease: None,
        })
    }

    pub(super) fn invalidate_proposal_badges(&mut self) {
        self.proposals.invalidate_changed_badges(&self.sessions);
    }
}
