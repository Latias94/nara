use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fmt::Display,
    sync::Arc,
};

use nara_core::{
    DocumentId, EntityUuid,
    editor_ipc::{
        EditorIpcErrorCode as Code, ProposalOpWire, ProposalStateWire as State, SubmitProposalWire,
        VerifyBadgesWire,
    },
};
use nara_scene::authoring::{AuthoringSpatialSnapshot, SceneEntity, SpatialSnapshotEntity};

use super::{
    GizmoLease, NoopSpatialQueryProvider, PlacementChecks, PlacementQuery, SpatialQueryProvider,
    SpatialQueryResult,
};
use crate::{EditorCommand, EditorError, EditorSession};

mod merge;
mod operations;

const RECENT_SCENE_CUTS: usize = 8;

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
            EditorError::GestureActive | EditorError::PairedHistoryBlocked { .. } => Code::Conflict,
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
    proposals: BTreeMap<String, QueuedProposal>,
    recent: VecDeque<Arc<SceneCut>>,
    query: Box<dyn SpatialQueryProvider>,
}

impl Default for ProposalStore {
    fn default() -> Self {
        Self::new(NoopSpatialQueryProvider)
    }
}

struct SceneCut {
    snapshot: AuthoringSpatialSnapshot,
    rows: Vec<SceneEntity>,
}

struct QueuedProposal {
    proposal: SubmitProposalWire,
    digest: String,
    base: Option<Arc<SceneCut>>,
    status: ProposalStatus,
    promoted_from: Option<AuthoringSpatialSnapshot>,
}

pub(crate) struct PreparedReview {
    pub(crate) status: ProposalStatus,
    pub(crate) command: EditorCommand,
}

impl ProposalStore {
    pub fn new(query: impl SpatialQueryProvider + 'static) -> Self {
        Self {
            proposals: BTreeMap::new(),
            recent: VecDeque::new(),
            query: Box::new(query),
        }
    }

    /// Captures a published authoring cut so later submissions based on it can be merged.
    pub fn observe(&mut self, session: &EditorSession) -> AuthoringSpatialSnapshot {
        let snapshot = session.authoring_snapshot();
        self.remember(session, &snapshot);
        snapshot
    }

    /// Submitting the same ID and canonical payload returns its recorded status. The optional
    /// session is the open document named in the submission, if it is still available.
    pub fn submit(
        &mut self,
        proposal: SubmitProposalWire,
        session: Option<&EditorSession>,
    ) -> Result<ProposalStatus, ProposalError> {
        proposal
            .validate_bounds()
            .map_err(|code| ProposalError::new(code, "invalid proposal bounds"))?;
        let digest = proposal.canonical_digest();
        if let Some(existing) = self.proposals.get(&proposal.proposal_id) {
            if digest != existing.digest {
                return Err(ProposalError::new(
                    Code::Conflict,
                    "that proposal ID already has a different payload",
                ));
            }
            return self.status(&proposal.proposal_id, session);
        }
        validate_structure(&proposal)?;
        let session = session
            .filter(|session| session.document().scene().id == proposal.document_id)
            .ok_or(EditorError::DocumentNotOpen(proposal.document_id))?;
        let snapshot = self.observe(session);
        let base = self
            .recent
            .iter()
            .find(|cut| cut.snapshot.base_scene_rev == proposal.base_scene_rev)
            .cloned();
        let status = ProposalStatus {
            proposal_id: proposal.proposal_id.clone(),
            document_id: proposal.document_id,
            state: State::Pending,
            assessed_scene_rev: None,
            conflict_entities: Vec::new(),
            message: None,
            verify_badges: None,
            diffs: Vec::new(),
            placement_checks: Vec::new(),
        };
        let mut entry = QueuedProposal {
            proposal,
            digest,
            base,
            status,
            promoted_from: None,
        };
        let _ = entry.assess(&*self.query, session, &snapshot, None);
        let status = entry.status.clone();
        self.proposals.insert(status.proposal_id.clone(), entry);
        Ok(status)
    }

    pub fn status(
        &mut self,
        id: &str,
        session: Option<&EditorSession>,
    ) -> Result<ProposalStatus, ProposalError> {
        let entry = self.proposals.get_mut(id).ok_or_else(not_found)?;
        let session =
            session.filter(|session| session.document().scene().id == entry.proposal.document_id);
        if let Some(session) = session {
            let snapshot = session.authoring_snapshot();
            if !entry.terminal() {
                let _ = entry.assess(&*self.query, session, &snapshot, None);
            } else {
                entry.invalidate_badges(&snapshot);
                entry
                    .status
                    .verify_badges
                    .clone_from(&entry.proposal.verify_badges);
            }
        } else if !entry.terminal() {
            entry.status.assessed_scene_rev = None;
            entry.status.verify_badges = None;
            entry.status.diffs.clear();
            entry.status.placement_checks.clear();
            entry.status.block(Block::new(
                State::Stale,
                [],
                "the target document is closed",
            ));
        }
        Ok(entry.status.clone())
    }

    pub(crate) fn document(&self, id: &str) -> Result<DocumentId, ProposalError> {
        self.proposals
            .get(id)
            .map(|entry| entry.proposal.document_id)
            .ok_or_else(not_found)
    }

    pub(crate) fn refresh_document(&mut self, session: &EditorSession) {
        let document = session.document().scene().id;
        let entries = self
            .proposals
            .values_mut()
            .filter(|entry| entry.proposal.document_id == document);
        let mut snapshot = None;
        for entry in entries {
            if !entry.terminal() || entry.proposal.verify_badges.is_some() {
                let snapshot = snapshot.get_or_insert_with(|| session.authoring_snapshot());
                if entry.terminal() {
                    entry.invalidate_badges(snapshot);
                    entry
                        .status
                        .verify_badges
                        .clone_from(&entry.proposal.verify_badges);
                } else {
                    let _ = entry.assess(&*self.query, session, snapshot, None);
                }
            }
        }
    }

    pub(crate) fn invalidate_changed_badges(
        &mut self,
        sessions: &BTreeMap<DocumentId, EditorSession>,
    ) {
        let mut snapshots = BTreeMap::new();
        for entry in self
            .proposals
            .values_mut()
            .filter(|entry| entry.proposal.verify_badges.is_some())
        {
            if let Some(session) = sessions.get(&entry.proposal.document_id) {
                let snapshot = snapshots
                    .entry(entry.proposal.document_id)
                    .or_insert_with(|| session.authoring_snapshot());
                entry.invalidate_badges(snapshot);
                entry
                    .status
                    .verify_badges
                    .clone_from(&entry.proposal.verify_badges);
            }
        }
    }

    pub(crate) fn start_promotion(&mut self, id: &str, baseline: AuthoringSpatialSnapshot) {
        if let Some(entry) = self.proposals.get_mut(id) {
            entry.promoted_from = Some(baseline);
        }
    }

    pub(crate) fn finish_promotion(&mut self, id: &str, session: &EditorSession, committed: bool) {
        let Some(entry) = self.proposals.get_mut(id) else {
            return;
        };
        let Some(before) = entry.promoted_from.take() else {
            return;
        };
        if committed {
            let live = session.authoring_snapshot();
            entry.invalidate_badges(&live);
            let mut review = entry.status.clone();
            review.assessed_scene_rev = Some(live.base_scene_rev.clone());
            review
                .verify_badges
                .clone_from(&entry.proposal.verify_badges);
            review.diffs.clear();
            review.placement_checks.clear();
            review.message = None;
            let _ = review.review_spatial(&*self.query, &before, live);
            let _ = self.finish(id, State::Accepted, Some(review));
        }
    }

    pub(crate) fn prepare_review(
        &mut self,
        id: &str,
        session: &EditorSession,
        selected: Option<&BTreeSet<EntityUuid>>,
    ) -> Result<PreparedReview, ProposalError> {
        let entry = self.proposals.get_mut(id).ok_or_else(not_found)?;
        if entry.terminal() {
            return Err(ProposalError::new(
                Code::Conflict,
                "that proposal has already been decided",
            ));
        }
        let snapshot = session.authoring_snapshot();
        entry.assess(&*self.query, session, &snapshot, selected)
    }

    pub(crate) fn finish(
        &mut self,
        id: &str,
        state: State,
        review: Option<ProposalStatus>,
    ) -> Result<ProposalStatus, ProposalError> {
        let entry = self.proposals.get_mut(id).ok_or_else(not_found)?;
        if entry.terminal() && entry.status.state != state {
            return Err(ProposalError::new(
                Code::Conflict,
                "that proposal has already been decided",
            ));
        }
        if let Some(review) = review {
            entry.status = review;
        }
        entry.status.state = state;
        entry.status.conflict_entities.clear();
        entry.status.message = None;
        entry.base = None;
        entry.proposal.ops.clear();
        entry.proposal.expected_entity_revs.clear();
        entry.proposal.spatial_read_revs.clear();
        Ok(entry.status.clone())
    }

    fn remember(&mut self, session: &EditorSession, snapshot: &AuthoringSpatialSnapshot) {
        let cut = self
            .recent
            .iter()
            .position(|cut| cut.snapshot.base_scene_rev == snapshot.base_scene_rev)
            .and_then(|index| self.recent.remove(index))
            .unwrap_or_else(|| {
                Arc::new(SceneCut {
                    snapshot: snapshot.clone(),
                    rows: session.preview_scene().entities.clone(),
                })
            });
        self.recent.push_front(cut);
        self.recent.truncate(RECENT_SCENE_CUTS);
    }
}

fn not_found() -> ProposalError {
    ProposalError::new(Code::NotFound, "proposal not found")
}

impl QueuedProposal {
    fn terminal(&self) -> bool {
        matches!(self.status.state, State::Accepted | State::Rejected)
    }

    fn invalidate_badges(&mut self, snapshot: &AuthoringSpatialSnapshot) {
        if self.proposal.verify_badges.as_ref().is_some_and(|badges| {
            badges.verified_scene_rev.as_deref() != Some(&snapshot.base_scene_rev)
        }) {
            self.proposal.verify_badges = None;
        }
    }

    fn assess(
        &mut self,
        query: &dyn SpatialQueryProvider,
        session: &EditorSession,
        snapshot: &AuthoringSpatialSnapshot,
        selected: Option<&BTreeSet<EntityUuid>>,
    ) -> Result<PreparedReview, ProposalError> {
        self.invalidate_badges(snapshot);
        let mut status = ProposalStatus {
            proposal_id: self.proposal.proposal_id.clone(),
            document_id: self.proposal.document_id,
            state: State::Pending,
            assessed_scene_rev: Some(snapshot.base_scene_rev.clone()),
            conflict_entities: Vec::new(),
            message: None,
            verify_badges: self.proposal.verify_badges.clone(),
            diffs: Vec::new(),
            placement_checks: Vec::new(),
        };
        let result = self
            .prepare(session, snapshot, selected)
            .and_then(|(command, auto_merge)| {
                status.state = if auto_merge {
                    State::AutoMergeable
                } else {
                    State::Pending
                };
                session
                    .preview_proposal(command.clone(), |proposed, next| {
                        let dangling =
                            operations::check_references(session.preview_scene(), proposed);
                        if !dangling.is_empty() {
                            return Err(Block::new(
                                State::Conflict,
                                dangling,
                                "this selection leaves dangling entity references",
                            ));
                        }
                        status.review_spatial(query, snapshot, next)
                    })
                    .map_err(Block::invalid)??;
                Ok(command)
            });
        let result = match result {
            Ok(command) => Ok(PreparedReview {
                status: status.clone(),
                command,
            }),
            Err(block) => {
                let code = block.code;
                let message = block.message.clone();
                status.block(block);
                Err(ProposalError::new(code, message))
            }
        };
        if selected.is_none() {
            self.status = status;
        }
        result
    }

    fn prepare(
        &self,
        session: &EditorSession,
        snapshot: &AuthoringSpatialSnapshot,
        selected: Option<&BTreeSet<EntityUuid>>,
    ) -> Result<(EditorCommand, bool), Block> {
        let proposal = &self.proposal;
        let targets: BTreeSet<_> = proposal.ops.iter().map(operations::target).collect();
        if selected.is_some_and(|subset| subset.is_empty() || !subset.is_subset(&targets)) {
            return Err(Block::invalid(
                "the selection must contain only entities written by this proposal",
            ));
        }
        let selected = selected.unwrap_or(&targets);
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
        let base =
            self.base.as_ref().map(|cut| &cut.snapshot).or_else(|| {
                (proposal.base_scene_rev == snapshot.base_scene_rev).then_some(snapshot)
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
        let writes = operations::lower(session, &ops).map_err(Block::invalid)?;
        let converged = if drifted.is_empty() {
            BTreeSet::new()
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
            merge::check(session, &base.rows, &writes, &drifted).map_err(|overlap| {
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
            .filter_map(|(index, (_, command))| (!converged.contains(&index)).then_some(command))
            .collect();
        if !deletions.is_empty() {
            commands.push(EditorCommand::Delete(deletions.into_iter().collect()));
        }
        Ok((EditorCommand::Batch(commands), !drifted.is_empty()))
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
    fn block(&mut self, block: Block) {
        self.state = block.state;
        self.conflict_entities = block.entities;
        self.message = Some(block.message);
    }

    fn review_spatial(
        &mut self,
        query: &dyn SpatialQueryProvider,
        before: &AuthoringSpatialSnapshot,
        proposed: AuthoringSpatialSnapshot,
    ) -> Result<(), Block> {
        let mut conflicts = Vec::new();
        let mut unknown = false;
        let ids: BTreeSet<_> = before
            .entities
            .iter()
            .chain(&proposed.entities)
            .map(|row| row.entity)
            .collect();
        for entity in ids {
            let old = before.entity(entity);
            let next = proposed.entity(entity);
            if old.map(|row| &row.entity_rev) == next.map(|row| &row.entity_rev) {
                continue;
            }
            self.diffs.push(ProposalDiff {
                entity,
                before: old.cloned(),
                after: next.cloned(),
            });
            let Some(next) = next else {
                continue;
            };
            if old.is_some_and(|old| {
                old.world_transform_2d == next.world_transform_2d
                    && old.world_transform_3d == next.world_transform_3d
                    && old.local_transform_2d == next.local_transform_2d
                    && old.local_transform_3d == next.local_transform_3d
            }) {
                continue;
            }
            let placement = PlacementQuery {
                entity: next,
                before,
                proposed: &proposed,
            };
            let checks = if next.world_transform_2d.is_none() && next.world_transform_3d.is_none() {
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
                PlacementChecks {
                    entity,
                    support: query.support(placement),
                    overlap: query.overlap(placement),
                    reachability: query.reachability(placement),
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
