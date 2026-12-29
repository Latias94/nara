use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fmt::{Display, Write as _},
    sync::Arc,
};

use nara_core::{DocumentId, EntityUuid};
use nara_dev_protocol::editor_ipc::{
    EditorIpcErrorCode as Code, ProposalOpWire, ProposalStateWire as State, SubmitProposalWire,
    VerifyBadgesWire,
};
use nara_scene::authoring::{
    AuthoringSpatialSnapshot, SceneDocument, SceneEntity, SpatialSnapshotEntity, document_digest,
};

use super::{
    LocalSceneSpatialQuery, PlacementChecks, PlacementQuery, SpatialQueryProvider,
    SpatialQueryResult,
};
use crate::{DocumentRevision, EditorCommand, EditorError, EditorSession, GizmoLease};

mod budget;
mod merge;
mod operations;
#[cfg(test)]
mod tests;

pub(crate) use operations::check_references;

const RECENT_SCENE_CUTS: usize = 8;
const MAX_RECENT_BYTES: usize = 32 * 1024 * 1024;
const MAX_ACTIVE_PROPOSALS: usize = 64;
const MAX_ACTIVE_BYTES: usize = 64 * 1024 * 1024;
const MAX_PREVIEW_BYTES: usize = 256 * 1024;
const MAX_RECEIPTS: usize = 256;
const MAX_RECEIPT_CONFLICTS: usize = 256;
const MAX_MESSAGE_BYTES: usize = 1024;

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct ProposalError {
    pub code: Code,
    pub message: String,
}

impl ProposalError {
    pub(crate) fn new(code: Code, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    fn invalid(error: impl Display) -> Self {
        Self::new(Code::InvalidRequest, error.to_string())
    }
}

impl From<EditorError> for ProposalError {
    fn from(error: EditorError) -> Self {
        let code = match error {
            EditorError::DocumentNotOpen(_) => Code::NotFound,
            EditorError::GestureActive
            | EditorError::PairedHistoryBlocked { .. }
            | EditorError::DanglingConsumerReferences { .. } => Code::Conflict,
            _ => Code::InvalidRequest,
        };
        Self::new(code, error.to_string())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProposalDiff {
    pub entity: EntityUuid,
    pub before: Option<SpatialSnapshotEntity>,
    pub after: Option<SpatialSnapshotEntity>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProposalStatus {
    pub proposal_id: String,
    pub document_id: DocumentId,
    pub state: State,
    pub assessed_scene_rev: Option<String>,
    pub conflict_entities: Vec<EntityUuid>,
    pub message: Option<String>,
    pub verify_badges: Option<VerifyBadgesWire>,
    pub diffs: Vec<ProposalDiff>,
    pub placement_checks: Vec<PlacementChecks>,
}

#[derive(Clone, Debug)]
pub struct ProposalDecisionResult {
    pub status: ProposalStatus,
    /// Present for a successful PromoteToGizmo. Commit or cancel using its gesture owner.
    pub gizmo_lease: Option<GizmoLease>,
}

/// Non-destructive proposal queue. The workspace owns publication and paired history admission.
/// Captured scene cuts supply three-way baselines for revisions the editor has seen.
pub struct ProposalStore {
    active: BTreeMap<String, QueuedProposal>,
    receipts: VecDeque<Receipt>,
    active_bytes: usize,
    recent: VecDeque<Arc<SceneCut>>,
    recent_bytes: usize,
    query: ProposalQueries,
    source_preview_active: bool,
    promotion: Option<PromotionReservation>,
}

// Select the local fast path once without changing the host provider contract.
enum ProposalQueries {
    Local(LocalSceneSpatialQuery),
    Host(Box<dyn SpatialQueryProvider>),
}

struct PromotionReservation {
    proposal_id: String,
    document: DocumentId,
    entities: BTreeSet<EntityUuid>,
}

impl Default for ProposalStore {
    fn default() -> Self {
        Self::new(LocalSceneSpatialQuery::default())
    }
}

struct SceneView {
    snapshot: AuthoringSpatialSnapshot,
    revision: String,
    aliases: Option<[u8; 32]>,
}

impl SceneView {
    fn new(session: &EditorSession) -> Self {
        let snapshot = session.authoring_snapshot();
        let assets = &session.document().scene().assets;
        let aliases = (!assets.is_empty()).then(|| {
            let mut bytes = Vec::new();
            for (alias, asset) in assets {
                bytes.extend_from_slice(&(alias.len() as u64).to_le_bytes());
                bytes.extend_from_slice(alias.as_bytes());
                bytes.extend_from_slice(asset.id.as_uuid().as_bytes());
            }
            document_digest(&bytes)
        });
        let revision = if let Some(aliases) = aliases {
            let mut bytes = b"nara.editor.proposal.aliases.v1\0".to_vec();
            bytes.extend_from_slice(snapshot.base_scene_rev.as_bytes());
            bytes.extend_from_slice(&aliases);
            let mut revision = String::with_capacity(64);
            for byte in document_digest(&bytes) {
                write!(&mut revision, "{byte:02x}").expect("write to String");
            }
            revision
        } else {
            snapshot.base_scene_rev.clone()
        };
        Self {
            snapshot,
            revision,
            aliases,
        }
    }

    fn matches_revision(&self, revision: &str) -> bool {
        self.revision == revision || self.snapshot.base_scene_rev == revision
    }
}

struct SceneCut {
    view: SceneView,
    rows: Vec<SceneEntity>,
    bytes: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Assessment {
    revision: DocumentRevision,
    gesture_active: bool,
    source_preview_active: bool,
}

impl Assessment {
    fn new(session: &EditorSession, source_preview_active: bool) -> Self {
        Self {
            revision: session.revision(),
            gesture_active: session.gesture_active(),
            source_preview_active,
        }
    }

    fn is_tentative(self) -> bool {
        self.gesture_active || self.source_preview_active
    }
}

struct QueuedProposal {
    proposal: Arc<SubmitProposalWire>,
    digest: String,
    base: Option<Arc<SceneCut>>,
    base_aliases: Option<[u8; 32]>,
    status: ProposalStatus,
    assessed: Option<Assessment>,
    consumer_conflict: bool,
    reserved_bytes: usize,
}

struct Receipt {
    proposal_id: String,
    document_id: DocumentId,
    digest: String,
    state: State,
    message: Option<String>,
    conflict_entities: Vec<EntityUuid>,
}

impl Receipt {
    fn status(&self) -> ProposalStatus {
        let mut status = ProposalStatus::new(&self.proposal_id, self.document_id);
        status.state = self.state;
        status.message.clone_from(&self.message);
        status.conflict_entities.clone_from(&self.conflict_entities);
        status
    }
}

pub(crate) struct PreparedReview {
    pub(crate) command: EditorCommand,
    // A three-way merge can prove every proposed write already landed.
    pub(crate) converged: bool,
}

impl ProposalStore {
    pub(crate) fn queued_ids(&self) -> impl ExactSizeIterator<Item = &str> {
        self.active.keys().map(String::as_str)
    }

    pub(crate) fn submission(&self, id: &str) -> Option<Arc<SubmitProposalWire>> {
        self.active.get(id).map(|entry| Arc::clone(&entry.proposal))
    }

    pub fn new(query: impl SpatialQueryProvider + 'static) -> Self {
        Self {
            active: BTreeMap::new(),
            receipts: VecDeque::new(),
            active_bytes: 0,
            recent: VecDeque::new(),
            recent_bytes: 0,
            query: match (&query as &dyn std::any::Any).downcast_ref::<LocalSceneSpatialQuery>() {
                Some(local) => ProposalQueries::Local(*local),
                None => ProposalQueries::Host(Box::new(query)),
            },
            source_preview_active: false,
            promotion: None,
        }
    }

    /// Remembers the observed cut for later three-way merges. The editor's scene revision also
    /// commits to the alias bindings. Shared headless revisions pin their aliases on submission
    /// when the editor has no conflicting observation for that revision.
    pub fn observe(&mut self, session: &EditorSession) -> AuthoringSpatialSnapshot {
        let mut live = SceneView::new(session);
        self.remember(session, &live);
        live.snapshot.base_scene_rev = live.revision;
        live.snapshot
    }

    /// A repeated ID and canonical payload returns its status while it is active or its receipt
    /// is retained. Admission is bounded by both active count and retained bytes.
    pub fn submit(
        &mut self,
        proposal: SubmitProposalWire,
        session: Option<&EditorSession>,
    ) -> Result<ProposalStatus, ProposalError> {
        proposal
            .validate_bounds()
            .map_err(|code| ProposalError::new(code, "invalid proposal bounds"))?;
        let payload_bytes = budget::proposal_bytes(&proposal);
        if payload_bytes > MAX_ACTIVE_BYTES {
            return Err(ProposalError::new(
                Code::PayloadTooLarge,
                "proposal exceeds the workspace storage budget",
            ));
        }
        let digest = proposal.canonical_digest();
        let existing = self
            .active
            .get(&proposal.proposal_id)
            .map(|entry| entry.digest.as_str())
            .or_else(|| {
                self.receipt(&proposal.proposal_id)
                    .map(|entry| entry.digest.as_str())
            });
        if let Some(existing) = existing {
            if digest != existing {
                return Err(ProposalError::new(
                    Code::Conflict,
                    "that proposal ID already has a different payload",
                ));
            }
            return self.status(&proposal.proposal_id, session);
        }
        if self.active.len() == MAX_ACTIVE_PROPOSALS {
            return Err(ProposalError::new(
                Code::Conflict,
                "the workspace proposal queue is full",
            ));
        }
        validate_structure(&proposal)?;
        let session = session
            .filter(|session| session.document().scene().id == proposal.document_id)
            .ok_or(EditorError::DocumentNotOpen(proposal.document_id))?;
        let live = SceneView::new(session);
        let base_is_live = live.matches_revision(&proposal.base_scene_rev);
        // Read the previous cuts before remembering the live view. A shared revision can describe
        // several alias tables. A known mismatch makes it stale even when the entity rows match.
        let observed = self
            .recent
            .iter()
            .find(|cut| cut.view.revision == proposal.base_scene_rev)
            .or_else(|| {
                self.recent.iter().find(|cut| {
                    cut.view.snapshot.base_scene_rev == proposal.base_scene_rev
                        && (!base_is_live || cut.view.aliases != live.aliases)
                })
            })
            .cloned();
        let current = self.remember(session, &live);
        let base = observed.or(current.filter(|_| base_is_live));
        let base_aliases = base.as_ref().map_or_else(
            || base_is_live.then_some(live.aliases).flatten(),
            |cut| cut.view.aliases,
        );
        // Charge shared baselines per proposal. Evicting a cut from the observation cache then
        // cannot turn an active proposal into unaccounted storage.
        let reserved_bytes = payload_bytes
            .saturating_add(MAX_PREVIEW_BYTES)
            .saturating_add(base.as_ref().map_or(0, |cut| cut.bytes));
        if reserved_bytes > MAX_ACTIVE_BYTES - self.active_bytes {
            return Err(ProposalError::new(
                Code::PayloadTooLarge,
                "the workspace proposal storage budget is full",
            ));
        }
        let status = ProposalStatus::new(&proposal.proposal_id, proposal.document_id);
        let mut entry = QueuedProposal {
            proposal: Arc::new(proposal),
            digest,
            base,
            base_aliases,
            status,
            assessed: None,
            consumer_conflict: false,
            reserved_bytes,
        };
        let key = Assessment::new(session, self.source_preview_active);
        let _ = entry.assess(&self.query, session, &live, key, None);
        let id = entry.proposal.proposal_id.clone();
        self.active_bytes += reserved_bytes;
        self.active.insert(id.clone(), entry);
        Ok(self.record_assessment(&id))
    }

    pub fn status(
        &mut self,
        id: &str,
        session: Option<&EditorSession>,
    ) -> Result<ProposalStatus, ProposalError> {
        if let Some(receipt) = self.receipt(id) {
            return Ok(receipt.status());
        }
        let entry = self.active.get_mut(id).ok_or_else(not_found)?;
        if let Some(session) =
            session.filter(|session| session.document().scene().id == entry.proposal.document_id)
        {
            let key = Assessment::new(session, self.source_preview_active);
            if entry.assessed != Some(key) {
                let _ = entry.assess(&self.query, session, &SceneView::new(session), key, None);
            }
        } else {
            entry.status.block(Block::new(
                State::Stale,
                [],
                "the target document is closed",
            ));
        }
        Ok(self.record_assessment(id))
    }

    pub(crate) fn document(&self, id: &str) -> Result<DocumentId, ProposalError> {
        self.active
            .get(id)
            .map(|entry| entry.proposal.document_id)
            .or_else(|| self.receipt(id).map(|receipt| receipt.document_id))
            .ok_or_else(not_found)
    }

    pub(crate) fn refresh_document(&mut self, session: &EditorSession) {
        let document = session.document().scene().id;
        let key = Assessment::new(session, self.source_preview_active);
        let mut live = None;
        let mut stale = Vec::new();
        for (id, entry) in self.active.iter_mut().filter(|(_, entry)| {
            entry.proposal.document_id == document && entry.assessed != Some(key)
        }) {
            let live = live.get_or_insert_with(|| SceneView::new(session));
            let _ = entry.assess(&self.query, session, live, key, None);
            if entry.status.state == State::Stale {
                stale.push(id.clone());
            }
        }
        for id in stale {
            self.retire(&id);
        }
    }

    pub(crate) fn close_document(&mut self, document: DocumentId) {
        let ids: Vec<_> = self
            .active
            .iter()
            .filter_map(|(id, entry)| {
                (entry.proposal.document_id == document).then_some(id.clone())
            })
            .collect();
        for id in ids {
            let _ = self.status(&id, None);
        }
    }

    pub(crate) fn set_source_preview(&mut self, active: bool) {
        self.source_preview_active = active;
    }

    pub(crate) fn invalidate_consumer_conflicts(&mut self) {
        for entry in self
            .active
            .values_mut()
            .filter(|entry| entry.consumer_conflict)
        {
            entry.assessed = None;
        }
    }

    pub(crate) fn consumer_conflict(&mut self, id: &str, entities: &[EntityUuid], message: String) {
        if let Some(entry) = self.active.get_mut(id) {
            entry.consumer_conflict = true;
            entry.status.block(Block::new(
                State::Conflict,
                entities.iter().copied(),
                message,
            ));
            entry.status.limit_preview();
        }
    }

    pub(crate) fn validate_promotion(
        &self,
        id: &str,
        document: DocumentId,
        entities: &BTreeSet<EntityUuid>,
    ) -> Result<(), EditorError> {
        if self.promotion.as_ref().is_some_and(|reservation| {
            reservation.proposal_id == id
                && reservation.document == document
                && reservation.entities == *entities
        }) && self
            .active
            .get(id)
            .is_some_and(|entry| entry.proposal.document_id == document)
        {
            Ok(())
        } else {
            Err(EditorError::StaleGesture)
        }
    }

    pub(crate) fn check_promotion(
        &mut self,
        id: &str,
        baseline: &EditorSession,
        candidate: &EditorSession,
    ) -> Result<(), EditorError> {
        let document = candidate.document().scene().id;
        let lease = candidate.gizmo_lease().ok_or(EditorError::StaleGesture)?;
        if lease.proposal_id() != Some(id) || baseline.document().scene().id != document {
            return Err(EditorError::StaleGesture);
        }
        self.validate_promotion(id, document, lease.entities())?;
        let dangling =
            operations::check_references(baseline.preview_scene(), candidate.preview_scene());
        if !dangling.is_empty() {
            return Err(EditorError::DanglingConsumerReferences {
                document,
                entities: dangling.into_iter().collect(),
            });
        }
        let entry = self.active.get_mut(id).ok_or(EditorError::StaleGesture)?;
        let before = baseline.authoring_snapshot();
        let live = SceneView::new(candidate);
        let mut status = ProposalStatus::new(id, entry.proposal.document_id);
        status.assessed_scene_rev = Some(live.revision);
        if let Err(block) = status.review_spatial(
            &self.query,
            &before,
            &live.snapshot,
            baseline.preview_scene(),
            candidate.preview_scene(),
            Some(lease.entities()),
        ) {
            let error = EditorError::GizmoSpatialConflict(block.message.clone());
            status.block(block);
            status.limit_preview();
            entry.status = status;
            entry.assessed = Some(Assessment::new(candidate, self.source_preview_active));
            return Err(error);
        }
        Ok(())
    }

    pub(crate) fn finish_promotion(&mut self, id: &str, document: DocumentId) {
        if self.promotion.as_ref().is_some_and(|reservation| {
            reservation.proposal_id == id && reservation.document == document
        }) {
            let _ = self.finish(id, State::Accepted);
        }
    }

    pub(crate) fn release_promotion(&mut self) {
        self.promotion = None;
    }

    pub(crate) fn prepare_promotion(
        &mut self,
        id: &str,
        session: &EditorSession,
        entities: BTreeSet<EntityUuid>,
    ) -> Result<PreparedReview, ProposalError> {
        if self.promotion.is_some() {
            return Err(EditorError::GestureActive.into());
        }
        let review = self.prepare_review(id, session, Some(&entities))?;
        self.promotion = Some(PromotionReservation {
            proposal_id: id.into(),
            document: session.document().scene().id,
            entities,
        });
        Ok(review)
    }

    pub(crate) fn prepare_review(
        &mut self,
        id: &str,
        session: &EditorSession,
        selected: Option<&BTreeSet<EntityUuid>>,
    ) -> Result<PreparedReview, ProposalError> {
        if self.receipt(id).is_some() {
            return Err(already_decided());
        }
        let entry = self.active.get_mut(id).ok_or_else(not_found)?;
        if entry.proposal.document_id != session.document().scene().id {
            return Err(not_found());
        }
        let key = Assessment::new(session, self.source_preview_active);
        let result = entry.assess(
            &self.query,
            session,
            &SceneView::new(session),
            key,
            selected,
        );
        if entry.status.state == State::Stale {
            self.retire(id);
        }
        result
    }

    pub(crate) fn finish(
        &mut self,
        id: &str,
        state: State,
    ) -> Result<ProposalStatus, ProposalError> {
        if let Some(receipt) = self.receipt(id) {
            return (receipt.state == state)
                .then(|| receipt.status())
                .ok_or_else(already_decided);
        }
        let entry = self.active.get_mut(id).ok_or_else(not_found)?;
        entry.status.state = state;
        entry.status.message = None;
        entry.status.conflict_entities.clear();
        Ok(self.retire(id))
    }

    fn receipt(&self, id: &str) -> Option<&Receipt> {
        self.receipts
            .iter()
            .find(|receipt| receipt.proposal_id == id)
    }

    fn record_assessment(&mut self, id: &str) -> ProposalStatus {
        let status = &self.active[id].status;
        if status.state == State::Stale {
            self.retire(id)
        } else {
            status.clone()
        }
    }

    fn retire(&mut self, id: &str) -> ProposalStatus {
        let entry = self.active.remove(id).expect("active proposal");
        self.active_bytes -= entry.reserved_bytes;
        let ProposalStatus {
            proposal_id,
            document_id,
            state,
            message,
            conflict_entities,
            ..
        } = entry.status;
        let receipt = Receipt {
            proposal_id,
            document_id,
            digest: entry.digest,
            state,
            message: message.map(|message| {
                message[..message.floor_char_boundary(MAX_MESSAGE_BYTES)].to_owned()
            }),
            conflict_entities: conflict_entities
                .into_iter()
                .take(MAX_RECEIPT_CONFLICTS)
                .collect(),
        };
        let status = receipt.status();
        if self.receipts.len() == MAX_RECEIPTS {
            self.receipts.pop_front();
        }
        self.receipts.push_back(receipt);
        status
    }

    fn remember(&mut self, session: &EditorSession, live: &SceneView) -> Option<Arc<SceneCut>> {
        let index = self
            .recent
            .iter()
            .position(|cut| cut.view.revision == live.revision);
        if let Some(cut) = index.and_then(|index| self.recent.remove(index)) {
            self.recent.push_front(Arc::clone(&cut));
            return Some(cut);
        }
        let rows = &session.preview_scene().entities;
        let bytes = budget::cut_bytes(&live.snapshot, rows);
        if bytes > MAX_RECENT_BYTES {
            return None;
        }
        while self.recent.len() >= RECENT_SCENE_CUTS || bytes > MAX_RECENT_BYTES - self.recent_bytes
        {
            let evicted = self.recent.pop_back().expect("nonempty cut cache");
            self.recent_bytes -= evicted.bytes;
        }
        let cut = Arc::new(SceneCut {
            view: SceneView {
                snapshot: live.snapshot.clone(),
                revision: live.revision.clone(),
                aliases: live.aliases,
            },
            rows: rows.clone(),
            bytes,
        });
        self.recent.push_front(Arc::clone(&cut));
        self.recent_bytes += bytes;
        Some(cut)
    }
}

fn not_found() -> ProposalError {
    ProposalError::new(Code::NotFound, "proposal not found")
}

fn already_decided() -> ProposalError {
    ProposalError::new(Code::Conflict, "that proposal has already been decided")
}

impl QueuedProposal {
    fn assess(
        &mut self,
        query: &ProposalQueries,
        session: &EditorSession,
        live: &SceneView,
        key: Assessment,
        selected: Option<&BTreeSet<EntityUuid>>,
    ) -> Result<PreparedReview, ProposalError> {
        let snapshot = &live.snapshot;
        let badges_match = self.base_aliases == live.aliases
            && self
                .proposal
                .verify_badges
                .as_ref()
                .and_then(|badges| badges.verified_scene_rev.as_deref())
                == Some(live.revision.as_str());
        if !badges_match && !key.is_tentative() && self.proposal.verify_badges.is_some() {
            Arc::make_mut(&mut self.proposal).verify_badges = None;
        }
        let mut status = ProposalStatus::new(&self.proposal.proposal_id, self.proposal.document_id);
        status.assessed_scene_rev = Some(live.revision.clone());
        if badges_match {
            status
                .verify_badges
                .clone_from(&self.proposal.verify_badges);
        }
        let result =
            self.prepare(session, live, selected)
                .and_then(|(command, auto_merge, converged)| {
                    status.state = if auto_merge {
                        State::AutoMergeable
                    } else {
                        State::Pending
                    };
                    session
                        .preview_edit(command.clone(), |proposed, next| {
                            let before = session.preview_scene();
                            let dangling = operations::check_references(before, proposed);
                            if !dangling.is_empty() {
                                return Err(Block::new(
                                    State::Conflict,
                                    dangling,
                                    "this selection leaves dangling entity references",
                                ));
                            }
                            status.review_spatial(query, snapshot, &next, before, proposed, None)
                        })
                        .map_err(Block::invalid)??;
                    Ok(PreparedReview { command, converged })
                });
        let result = match result {
            Ok(review) => Ok(review),
            Err(mut block) => {
                if block.state == State::Stale && key.is_tentative() {
                    block.state = State::DeferredByLease;
                    block.message =
                        "an active gesture is previewing changes to the proposal's dependencies"
                            .into();
                }
                let error = ProposalError::new(block.code, block.message.clone());
                status.block(block);
                Err(error)
            }
        };
        if selected.is_none() || status.state == State::Stale {
            status.limit_preview();
            self.status = status;
            self.assessed = Some(key);
            self.consumer_conflict = false;
        }
        result
    }

    fn prepare(
        &self,
        session: &EditorSession,
        live: &SceneView,
        selected: Option<&BTreeSet<EntityUuid>>,
    ) -> Result<(EditorCommand, bool, bool), Block> {
        let snapshot = &live.snapshot;
        let proposal = &self.proposal;
        let targets: BTreeSet<_> = proposal.ops.iter().map(operations::target).collect();
        if selected.is_some_and(|subset| subset.is_empty() || !subset.is_subset(&targets)) {
            return Err(Block::invalid(
                "the selection must contain only entities written by this proposal",
            ));
        }
        let selected = selected.unwrap_or(&targets);
        if self.base_aliases != live.aliases {
            return Err(Block::new(
                State::Stale,
                selected.iter().copied(),
                "the document's asset alias bindings changed",
            ));
        }
        let ops: Vec<_> = proposal
            .ops
            .iter()
            .filter(|op| selected.contains(&operations::target(op)))
            .collect();
        let deletions = operations::delete_targets(&ops);
        let implicit = derived_reads(snapshot, &ops, &deletions);
        if let Some(lease) = session.gizmo_lease() {
            let deferred: Vec<_> = lease
                .entities()
                .iter()
                .copied()
                .filter(|entity| {
                    selected.contains(entity)
                        || implicit.contains(entity)
                        || proposal.spatial_read_revs.contains_key(entity)
                        || proposal.expected_entity_revs.contains_key(entity)
                            && !targets.contains(entity)
                })
                .collect();
            if !deferred.is_empty() {
                return Err(Block::new(
                    State::DeferredByLease,
                    deferred,
                    "an active gizmo gesture holds a proposal target or dependency",
                ));
            }
        }

        let created: BTreeSet<_> = ops
            .iter()
            .filter_map(|op| match op {
                ProposalOpWire::CreateEntity { entity, .. } => Some(*entity),
                _ => None,
            })
            .collect();
        let base = self
            .base
            .as_ref()
            .map(|cut| &cut.view.snapshot)
            .or_else(|| {
                live.matches_revision(&proposal.base_scene_rev)
                    .then_some(snapshot)
            });
        let stale_reads = check_reads(
            proposal, snapshot, base, &targets, &ops, &deletions, implicit,
        );
        if !stale_reads.is_empty() {
            return Err(Block::new(
                State::Stale,
                stale_reads,
                "the proposal's spatial reads or dependencies changed",
            ));
        }
        let mut drifted = BTreeSet::new();
        for &entity in selected {
            if created.contains(&entity) {
                if snapshot.entity(entity).is_some()
                    || base.is_some_and(|cut| cut.entity(entity).is_some())
                {
                    return Err(Block::new(
                        State::Conflict,
                        [entity],
                        "a proposed entity ID already exists",
                    ));
                }
                continue;
            }
            let expected = proposal
                .expected_entity_revs
                .get(&entity)
                .map(String::as_str);
            let current = snapshot.entity_rev(entity);
            if current.is_none() || base.is_some_and(|cut| cut.entity_rev(entity) != expected) {
                return Err(Block::new(
                    State::Stale,
                    [entity],
                    "the proposal target or its baseline revision is unavailable",
                ));
            }
            if current != expected {
                drifted.insert(entity);
            }
        }
        operations::check_deletion_closure(session.document().scene(), &deletions).map_err(
            |omitted| {
                Block::new(
                    State::Conflict,
                    omitted,
                    "the selected deletions must include all authored descendants",
                )
            },
        )?;
        for op in &ops {
            if let ProposalOpWire::CreateEntity {
                entity,
                parent: Some(parent),
                ..
            } = op
            {
                if deletions.contains(parent) {
                    return Err(Block::new(
                        State::Conflict,
                        [*entity, *parent],
                        "the selected new entity would be deleted with its parent",
                    ));
                }
                if !created.contains(parent)
                    && find_row(&session.document().scene().entities, *parent).is_none()
                {
                    return Err(Block::new(
                        State::Conflict,
                        [*entity, *parent],
                        "the selected new entity requires an authored parent or its parent's creation",
                    ));
                }
            }
        }
        let mut writes = operations::lower(session, &ops).map_err(Block::invalid)?;
        let skipped = if drifted.is_empty() {
            BTreeMap::new()
        } else {
            let Some(base) = &self.base else {
                return Err(Block::new(
                    State::Stale,
                    drifted,
                    "the original field values are unavailable for three-way merge",
                ));
            };
            if ops.iter().any(|op| {
                let entity = operations::target(op);
                drifted.contains(&entity)
                    && (operations::is_placement(op)
                        || deletions.contains(&entity)
                        || base
                            .view
                            .snapshot
                            .entity(entity)
                            .zip(snapshot.entity(entity))
                            .is_none_or(|(before, current)| {
                                before.prefab_root != current.prefab_root
                                    || before.prefab_asset != current.prefab_asset
                            }))
            }) {
                return Err(Block::new(
                    State::Stale,
                    drifted,
                    "a structural or spatial write target changed",
                ));
            }
            merge::check(session, &base.rows, &mut writes, &drifted).map_err(|overlap| {
                Block::new(
                    State::Conflict,
                    overlap,
                    "local and proposed changes overlap",
                )
            })?
        };
        let mut commands: Vec<_> = writes
            .into_iter()
            .enumerate()
            .filter_map(|(index, (_, command))| (!skipped.contains_key(&index)).then_some(command))
            .collect();
        if !deletions.is_empty() {
            commands.push(EditorCommand::Delete(deletions.into_iter().collect()));
        }
        let fully_converged = commands.is_empty()
            && !skipped.is_empty()
            && skipped
                .values()
                .all(|reason| *reason == merge::SkippedWrite::AlreadySatisfied);
        Ok((
            EditorCommand::Batch(commands),
            !drifted.is_empty(),
            fully_converged,
        ))
    }
}

fn validate_structure(proposal: &SubmitProposalWire) -> Result<(), ProposalError> {
    let mut creates = BTreeSet::new();
    let mut deletes = BTreeSet::new();
    for op in &proposal.ops {
        match op {
            ProposalOpWire::CreateEntity { entity, .. } if !creates.insert(*entity) => {
                return Err(ProposalError::invalid("duplicate entity creation"));
            }
            ProposalOpWire::DeleteEntity { entity } if !deletes.insert(*entity) => {
                return Err(ProposalError::invalid("duplicate entity deletion"));
            }
            _ => {}
        }
    }
    for op in &proposal.ops {
        let entity = operations::target(op);
        if deletes.contains(&entity) && !matches!(op, ProposalOpWire::DeleteEntity { .. }) {
            return Err(ProposalError::invalid(
                "a proposal cannot edit and delete the same entity",
            ));
        }
        if !creates.contains(&entity) && !proposal.expected_entity_revs.contains_key(&entity) {
            return Err(ProposalError::invalid(format_args!(
                "missing write revision for {entity}"
            )));
        }
    }
    Ok(())
}

fn derived_reads(
    snapshot: &AuthoringSpatialSnapshot,
    ops: &[&ProposalOpWire],
    deletions: &BTreeSet<EntityUuid>,
) -> BTreeSet<EntityUuid> {
    let mut roots: BTreeSet<_> = ops
        .iter()
        .filter_map(|op| match op {
            ProposalOpWire::CreateEntity { parent, .. } => *parent,
            op if operations::is_placement(op) => Some(operations::target(op)),
            _ => None,
        })
        .collect();
    if !deletions.is_empty() {
        let mut children = BTreeMap::<_, Vec<_>>::new();
        for row in &snapshot.entities {
            if let Some(parent) = row.parent {
                children.entry(parent).or_default().push(row.entity);
            }
        }
        let mut seen = deletions.clone();
        let mut pending: Vec<_> = seen.iter().copied().collect();
        while let Some(entity) = pending.pop() {
            roots.insert(entity);
            pending.extend(
                children
                    .remove(&entity)
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|child| seen.insert(*child)),
            );
        }
    }
    snapshot.spatial_read_revs(roots).into_keys().collect()
}

fn check_reads(
    proposal: &SubmitProposalWire,
    live: &AuthoringSpatialSnapshot,
    base: Option<&AuthoringSpatialSnapshot>,
    all_targets: &BTreeSet<EntityUuid>,
    ops: &[&ProposalOpWire],
    deletions: &BTreeSet<EntityUuid>,
    mut implicit: BTreeSet<EntityUuid>,
) -> BTreeSet<EntityUuid> {
    if let Some(base) = base {
        implicit.extend(derived_reads(base, ops, deletions));
    }
    let mut stale: BTreeSet<_> = proposal
        .spatial_read_revs
        .iter()
        .chain(
            proposal
                .expected_entity_revs
                .iter()
                .filter(|(entity, _)| !all_targets.contains(entity)),
        )
        .filter_map(|(&entity, expected)| {
            (live.entity_rev(entity) != Some(expected)
                || base.is_some_and(|base| base.entity_rev(entity) != Some(expected)))
            .then_some(entity)
        })
        .collect();
    stale.extend(implicit.into_iter().filter(|&entity| {
        let expected = base.and_then(|cut| cut.entity_rev(entity)).or_else(|| {
            proposal
                .spatial_read_revs
                .get(&entity)
                .or_else(|| proposal.expected_entity_revs.get(&entity))
                .map(String::as_str)
        });
        expected.is_none() || live.entity_rev(entity) != expected
    }));
    stale
}

struct Block {
    state: State,
    code: Code,
    entities: Vec<EntityUuid>,
    message: String,
}

impl Block {
    fn new(
        state: State,
        entities: impl IntoIterator<Item = EntityUuid>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            state,
            code: Code::Conflict,
            entities: entities.into_iter().collect(),
            message: message.into(),
        }
    }

    fn invalid(error: impl Display) -> Self {
        Self {
            state: State::Conflict,
            code: Code::InvalidRequest,
            entities: Vec::new(),
            message: error.to_string(),
        }
    }
}

impl ProposalStatus {
    fn new(id: &str, document_id: DocumentId) -> Self {
        Self {
            proposal_id: id.to_owned(),
            document_id,
            state: State::Pending,
            assessed_scene_rev: None,
            conflict_entities: Vec::new(),
            message: None,
            verify_badges: None,
            diffs: Vec::new(),
            placement_checks: Vec::new(),
        }
    }

    fn limit_preview(&mut self) {
        if let Some(message) = &mut self.message {
            message.truncate(message.floor_char_boundary(MAX_MESSAGE_BYTES));
            message.shrink_to_fit();
        }
        self.conflict_entities.truncate(MAX_RECEIPT_CONFLICTS);
        self.conflict_entities.shrink_to_fit();
        if budget::preview_bytes(self) > MAX_PREVIEW_BYTES {
            self.diffs = Vec::new();
            self.placement_checks = Vec::new();
            self.message.get_or_insert_with(|| {
                "the proposal preview exceeds the workspace byte limit".into()
            });
        }
    }

    fn block(&mut self, block: Block) {
        self.state = block.state;
        self.conflict_entities = block.entities;
        self.message = Some(block.message);
    }

    fn review_spatial(
        &mut self,
        query: &ProposalQueries,
        before: &AuthoringSpatialSnapshot,
        proposed: &AuthoringSpatialSnapshot,
        before_scene: &SceneDocument,
        proposed_scene: &SceneDocument,
        promoted: Option<&BTreeSet<EntityUuid>>,
    ) -> Result<(), Block> {
        let mut conflicts = Vec::new();
        let mut unknown = false;
        let mut geometry = None;
        let ids: BTreeSet<_> = before
            .entities
            .iter()
            .chain(&proposed.entities)
            .map(|row| row.entity)
            .collect();
        for entity in ids {
            let old = before.entity(entity);
            let next = proposed.entity(entity);
            let changed = old.map(|row| &row.entity_rev) != next.map(|row| &row.entity_rev);
            if changed {
                self.diffs.push(ProposalDiff {
                    entity,
                    before: old.cloned(),
                    after: next.cloned(),
                });
            }
            let Some(next) = next else {
                continue;
            };
            if !promoted.is_some_and(|entities| entities.contains(&entity))
                && (!changed
                    || old.is_some_and(|old| {
                        old.world_affine == next.world_affine
                            && old.local_transform == next.local_transform
                            && !find_row(&before_scene.entities, entity)
                                .zip(find_row(&proposed_scene.entities, entity))
                                .is_some_and(|(before, after)| {
                                    operations::geometry_changed(before, after)
                                })
                    }))
            {
                continue;
            }
            let placement = PlacementQuery {
                entity: next,
                before,
                proposed,
                before_scene,
                proposed_scene,
            };
            let checks = if next.world_affine.is_none() {
                let unknown = SpatialQueryResult::Unknown {
                    reason: "the entity has no resolved world pose".into(),
                };
                PlacementChecks {
                    entity,
                    support: unknown.clone(),
                    overlap: unknown.clone(),
                    reachability: unknown,
                }
            } else {
                let provider: &dyn SpatialQueryProvider = match query {
                    ProposalQueries::Local(local) => geometry
                        .get_or_insert_with(|| super::query::SceneGeometry::new(*local, placement)),
                    ProposalQueries::Host(host) => host.as_ref(),
                };
                PlacementChecks {
                    entity,
                    support: provider.support(placement),
                    overlap: provider.overlap(placement),
                    reachability: provider.reachability(placement),
                }
            };
            for result in checks.results() {
                match result {
                    SpatialQueryResult::Conflict { detail } => {
                        if conflicts.last() != Some(&entity) {
                            conflicts.push(entity);
                        }
                        self.message.get_or_insert_with(|| detail.clone());
                    }
                    SpatialQueryResult::Unknown { .. } => unknown = true,
                    SpatialQueryResult::Clear => {}
                }
            }
            self.placement_checks.push(checks);
        }
        if !conflicts.is_empty() {
            return Err(Block::new(
                State::Conflict,
                conflicts,
                self.message.take().unwrap_or_default(),
            ));
        }
        if unknown {
            self.message = Some("one or more spatial checks are unknown".into());
        }
        Ok(())
    }
}

fn find_row(rows: &[SceneEntity], entity: EntityUuid) -> Option<&SceneEntity> {
    rows.binary_search_by_key(&entity, |row| row.id)
        .ok()
        .map(|index| &rows[index])
}
