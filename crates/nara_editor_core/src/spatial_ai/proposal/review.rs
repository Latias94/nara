//! Validate a selected write set against the live scene and its observed baseline.

use super::*;

impl QueuedProposal {
    pub(super) fn assess(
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
        let result = self
            .prepare(session, live, selected)
            .and_then(|(review, state)| {
                status.state = state;
                session
                    .preview_edit(review.command.clone(), |proposed, next| {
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
                Ok(review)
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
    ) -> Result<(PreparedReview, State), Block> {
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
        let (created, deletions) =
            structural_targets(ops.iter().copied()).map_err(Block::invalid)?;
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
        let drifted = check_targets(proposal, snapshot, base, selected, &created)?;
        check_hierarchy(session.document().scene(), &ops, &deletions, &created)?;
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
        let state = if drifted.is_empty() {
            State::Pending
        } else {
            State::AutoMergeable
        };
        Ok((
            PreparedReview {
                command: EditorCommand::Batch(commands),
                converged: fully_converged,
            },
            state,
        ))
    }
}

fn check_targets(
    proposal: &SubmitProposalWire,
    snapshot: &AuthoringSpatialSnapshot,
    base: Option<&AuthoringSpatialSnapshot>,
    selected: &BTreeSet<EntityUuid>,
    created: &BTreeSet<EntityUuid>,
) -> Result<BTreeSet<EntityUuid>, Block> {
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
    Ok(drifted)
}

fn check_hierarchy(
    scene: &SceneDocument,
    ops: &[&ProposalOpWire],
    deletions: &BTreeSet<EntityUuid>,
    created: &BTreeSet<EntityUuid>,
) -> Result<(), Block> {
    operations::check_deletion_closure(scene, deletions).map_err(|omitted| {
        Block::new(
            State::Conflict,
            omitted,
            "the selected deletions must include all authored descendants",
        )
    })?;
    for op in ops {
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
            if !created.contains(parent) && find_row(&scene.entities, *parent).is_none() {
                return Err(Block::new(
                    State::Conflict,
                    [*entity, *parent],
                    "the selected new entity requires an authored parent or its parent's creation",
                ));
            }
        }
    }
    Ok(())
}

fn structural_targets<'a>(
    ops: impl IntoIterator<Item = &'a ProposalOpWire>,
) -> Result<(BTreeSet<EntityUuid>, BTreeSet<EntityUuid>), ProposalError> {
    let mut creates = BTreeSet::new();
    let mut deletes = BTreeSet::new();
    for op in ops {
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
    Ok((creates, deletes))
}

pub(super) fn validate_structure(proposal: &SubmitProposalWire) -> Result<(), ProposalError> {
    let (creates, deletes) = structural_targets(&proposal.ops)?;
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

pub(super) fn derived_reads(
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
        let mut pending: Vec<_> = deletions.iter().copied().collect();
        while let Some(entity) = pending.pop() {
            roots.insert(entity);
            // Each adjacency list is consumed once, even for overlapping deletion roots.
            if let Some(descendants) = children.remove(&entity) {
                pending.extend(descendants);
            }
        }
    }
    snapshot.spatial_read_revs(roots).into_keys().collect()
}

pub(super) fn check_reads(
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
