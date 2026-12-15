use nara_dev_protocol::editor_ipc::{
    EditorIpcErrorCode, ProposalDecisionWire, ProposalStateWire, SubmitProposalWire,
};
use nara_scene::authoring::AuthoringSpatialSnapshot;

use super::*;
use crate::spatial_ai::{
    ProposalDecisionResult, ProposalError, ProposalStatus, SpatialQueryProvider, check_references,
};

impl DocumentWorkspace {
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
        self.poll_gizmo_lease()?;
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
        self.poll_gizmo_lease()?;
        let session = self.sessions.get(&proposal.document_id);
        self.proposals.submit(proposal, session)
    }

    pub fn proposal_status(&mut self, proposal_id: &str) -> Result<ProposalStatus, ProposalError> {
        self.poll_gizmo_lease()?;
        let document = self.proposals.document(proposal_id)?;
        self.proposals
            .status(proposal_id, self.sessions.get(&document))
    }

    /// Lists undecided proposals across all open documents, excluding retained decision receipts.
    pub fn queued_proposals(&self) -> impl ExactSizeIterator<Item = &str> {
        self.proposals.queued_ids()
    }

    /// Returns the exact submitted operations for local review while the proposal is queued.
    pub fn proposal_submission(&self, proposal_id: &str) -> Option<&SubmitProposalWire> {
        self.proposals.submission(proposal_id)
    }

    /// This local review entry point uses the same edit and history path as human authoring.
    pub fn decide_proposal(
        &mut self,
        decision: ProposalDecisionWire,
    ) -> Result<ProposalDecisionResult, ProposalError> {
        self.poll_gizmo_lease()?;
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
                let status = self
                    .proposals
                    .finish(&proposal_id, ProposalStateWire::Rejected)?;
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
            let lease = self.start_gizmo_gesture(document, [entity], Some(id.clone()))?;
            if let Err(error) = self.apply_gesture(document, lease.gesture(), review.command) {
                self.cancel_gesture(document, lease.gesture())?;
                return Err(error.into());
            }
            let status = self.proposal_status(&id)?;
            return Ok(ProposalDecisionResult {
                status,
                gizmo_lease: Some(lease),
            });
        }
        let result = self.edit_local_validated(
            document,
            |session| session.apply(review.command),
            |workspace, projections| {
                for (&consumer, (_, projection)) in projections {
                    if consumer == document {
                        continue;
                    }
                    let tab = &workspace.sessions[&consumer];
                    let after = projection.scene(tab.document.scene());
                    let dangling = check_references(tab.preview_scene(), after);
                    if !dangling.is_empty() {
                        return Err(EditorError::ProposalConsumerReferences {
                            document: consumer,
                            entities: dangling.into_iter().collect(),
                        });
                    }
                }
                Ok(())
            },
        );
        if let Err(error) = result {
            if let EditorError::ProposalConsumerReferences { entities, .. } = &error {
                self.proposals
                    .consumer_conflict(&id, entities, error.to_string());
            }
            return Err(error.into());
        }
        let status = self.proposals.finish(&id, ProposalStateWire::Accepted)?;
        self.proposals.invalidate_consumer_conflicts();
        Ok(ProposalDecisionResult {
            status,
            gizmo_lease: None,
        })
    }
}
