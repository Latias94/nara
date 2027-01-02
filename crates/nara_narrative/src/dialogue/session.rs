use crate::{
    blackboard::{
        EmptyContext, NarrativeBlackboard, NarrativeCommand, NarrativeContextView, NarrativeValue,
        OverlayContextView,
    },
    digest::ContentDigest,
    limits::{DEFAULT_MAX_STEP_OPS, MAX_NODE_CHOICES, MAX_PENDING_COMMANDS},
    snapshot::{
        ContentMismatchPolicy, DialogueSessionSnapshot, NarrativeRestoreError,
        PendingNarrativeCommand, ReconcileOutcome,
    },
};
use nara_core::source::AssetProductRef;
use std::collections::{BTreeMap, BTreeSet};

use super::{
    DialogueGraphAsset, DialogueNode, DialogueNodeKind, DialogueStepOutcome, DialogueWaitState,
    NarrativeArgSource, NarrativeStepError, ResolvedChoiceOption,
};

/// Pure-data dialogue execution cursor using only stable asset and node IDs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DialogueSession {
    graph_ref: AssetProductRef,
    content_digest: ContentDigest,
    current_node_id: String,
    wait_state: DialogueWaitState,
    sequence: u64,
    pending_commands: Vec<PendingNarrativeCommand>,
}

impl DialogueSession {
    /// Starts a new dialogue session at `graph.entry_node()`.
    #[must_use]
    pub fn start(graph_ref: AssetProductRef, graph: &DialogueGraphAsset) -> Self {
        Self {
            graph_ref,
            content_digest: graph.content_digest(),
            current_node_id: graph.entry_node().to_owned(),
            wait_state: DialogueWaitState::Ready,
            sequence: 0,
            pending_commands: Vec::new(),
        }
    }

    #[must_use]
    pub const fn graph_ref(&self) -> AssetProductRef {
        self.graph_ref
    }

    #[must_use]
    pub const fn content_digest(&self) -> ContentDigest {
        self.content_digest
    }

    #[must_use]
    pub fn current_node_id(&self) -> &str {
        &self.current_node_id
    }

    #[must_use]
    pub const fn wait_state(&self) -> &DialogueWaitState {
        &self.wait_state
    }

    #[must_use]
    pub const fn sequence(&self) -> u64 {
        self.sequence
    }

    #[must_use]
    pub fn pending_commands(&self) -> &[PendingNarrativeCommand] {
        &self.pending_commands
    }

    #[must_use]
    pub const fn is_finished(&self) -> bool {
        matches!(self.wait_state, DialogueWaitState::Finished)
    }

    /// Captures a persistent, stable-identity snapshot of this session.
    #[must_use]
    pub fn to_snapshot(&self) -> DialogueSessionSnapshot {
        DialogueSessionSnapshot {
            graph: self.graph_ref,
            content_digest: self.content_digest,
            current_node_id: self.current_node_id.clone(),
            wait_state: self.wait_state.clone(),
            committed_sequence: self.sequence,
            pending_commands: self.pending_commands.clone(),
        }
    }

    /// Reconstructs a session from a validated snapshot and reconciles against `graph`.
    pub fn from_snapshot(
        snapshot: &DialogueSessionSnapshot,
        graph: &DialogueGraphAsset,
        context: &dyn NarrativeContextView,
        policy: ContentMismatchPolicy,
    ) -> Result<(Self, ReconcileOutcome), NarrativeRestoreError> {
        snapshot.validate()?;
        let mut session = Self {
            graph_ref: snapshot.graph,
            content_digest: snapshot.content_digest,
            current_node_id: snapshot.current_node_id.clone(),
            wait_state: snapshot.wait_state.clone(),
            sequence: snapshot.committed_sequence,
            pending_commands: snapshot.pending_commands.clone(),
        };
        let outcome = session.reconcile_graph(graph, context, policy)?;
        Ok((session, outcome))
    }

    /// Reconciles this session against a loaded or reloaded `DialogueGraphAsset` under `policy`.
    pub fn reconcile_graph(
        &mut self,
        graph: &DialogueGraphAsset,
        context: &dyn NarrativeContextView,
        policy: ContentMismatchPolicy,
    ) -> Result<ReconcileOutcome, NarrativeRestoreError> {
        if self.content_digest == graph.content_digest() {
            let Some(node) = graph.node(&self.current_node_id) else {
                return Err(NarrativeRestoreError::MissingResumeNode {
                    node_id: self.current_node_id.clone(),
                });
            };
            self.validate_wait_state(graph, node)?;
            return Ok(ReconcileOutcome::ExactMatch);
        }
        match policy {
            ContentMismatchPolicy::Error => Err(NarrativeRestoreError::ContentDigestMismatch {
                asset_id: graph.graph_id().to_owned(),
                expected: self.content_digest,
                actual: graph.content_digest(),
            }),
            ContentMismatchPolicy::ResetToEntry => {
                self.content_digest = graph.content_digest();
                self.current_node_id = graph.entry_node().to_owned();
                self.wait_state = DialogueWaitState::Ready;
                self.pending_commands.clear();
                Ok(ReconcileOutcome::ResetToEntry)
            }
            ContentMismatchPolicy::ResumeIfNodeExists => {
                let Some(node) = graph.node(&self.current_node_id) else {
                    return Err(NarrativeRestoreError::MissingResumeNode {
                        node_id: self.current_node_id.clone(),
                    });
                };
                match &mut self.wait_state {
                    DialogueWaitState::WaitingChoice {
                        available_choice_ids,
                    } => {
                        if let DialogueNodeKind::Choice { options, .. } = &node.kind {
                            let recomputed: Vec<String> = options
                                .iter()
                                .filter(|opt| {
                                    opt.condition
                                        .as_ref()
                                        .is_none_or(|cond| cond.evaluate(context))
                                })
                                .map(|opt| opt.choice_id.clone())
                                .collect();
                            if recomputed.is_empty() {
                                self.wait_state = DialogueWaitState::Ready;
                            } else {
                                *available_choice_ids = recomputed;
                            }
                        } else {
                            self.wait_state = DialogueWaitState::Ready;
                        }
                    }
                    DialogueWaitState::Finished => {
                        if !matches!(node.kind, DialogueNodeKind::End) {
                            self.wait_state = DialogueWaitState::Ready;
                        }
                    }
                    // Pending effects cannot be recomputed or silently discarded on migration.
                    DialogueWaitState::WaitingCommandAck { .. } => {
                        self.validate_wait_state(graph, node)?;
                    }
                    DialogueWaitState::Ready => {}
                }
                self.content_digest = graph.content_digest();
                Ok(ReconcileOutcome::ResumedAtStableNode {
                    node_id: self.current_node_id.clone(),
                })
            }
        }
    }

    fn validate_wait_state(
        &self,
        graph: &DialogueGraphAsset,
        node: &DialogueNode,
    ) -> Result<(), NarrativeRestoreError> {
        let incompat = |reason: &'static str| NarrativeRestoreError::IncompatibleWaitState {
            node_id: self.current_node_id.clone(),
            reason,
        };
        match &self.wait_state {
            DialogueWaitState::Ready => {
                if !self.pending_commands.is_empty() {
                    return Err(incompat("Ready wait_state must not have pending commands"));
                }
            }
            DialogueWaitState::WaitingChoice {
                available_choice_ids,
            } => {
                if !self.pending_commands.is_empty() {
                    return Err(incompat(
                        "WaitingChoice wait_state must not have pending commands",
                    ));
                }
                let DialogueNodeKind::Choice { options, .. } = &node.kind else {
                    return Err(incompat("WaitingChoice requires a Choice node"));
                };
                if available_choice_ids.is_empty() || available_choice_ids.len() > MAX_NODE_CHOICES
                {
                    return Err(incompat(
                        "WaitingChoice requires between 1 and MAX_NODE_CHOICES choice IDs",
                    ));
                }
                let valid_ids: BTreeSet<&str> =
                    options.iter().map(|opt| opt.choice_id.as_str()).collect();
                let mut seen = BTreeSet::new();
                for choice_id in available_choice_ids {
                    if !seen.insert(choice_id.as_str()) {
                        return Err(incompat("WaitingChoice contains duplicate choice_id"));
                    }
                    if !valid_ids.contains(choice_id.as_str()) {
                        return Err(incompat(
                            "WaitingChoice references a choice_id absent from node options",
                        ));
                    }
                }
            }
            DialogueWaitState::WaitingCommandAck { sequence } => {
                if *sequence == 0 || *sequence > self.sequence {
                    return Err(incompat(
                        "WaitingCommandAck sequence must be in 1..=committed_sequence",
                    ));
                }
                let [pending] = self.pending_commands.as_slice() else {
                    return Err(incompat(
                        "WaitingCommandAck requires exactly one matching pending command",
                    ));
                };
                if pending.sequence != *sequence {
                    return Err(incompat(
                        "WaitingCommandAck sequence does not match pending command sequence",
                    ));
                }
                let has_matching_command = graph.nodes().iter().any(|candidate| {
                    matches!(
                        &candidate.kind,
                        DialogueNodeKind::Command { command, next }
                            if next == &self.current_node_id && command == &pending.command
                    )
                });
                if !has_matching_command {
                    return Err(incompat(
                        "WaitingCommandAck does not match any Command node transitioning to current_node_id",
                    ));
                }
            }
            DialogueWaitState::Finished => {
                if !self.pending_commands.is_empty() {
                    return Err(incompat(
                        "Finished wait_state must not have pending commands",
                    ));
                }
                if !matches!(node.kind, DialogueNodeKind::End) {
                    return Err(incompat("Finished wait_state requires an End node"));
                }
            }
        }
        Ok(())
    }

    /// Advances the dialogue until the next yielding/halting node using [`DEFAULT_MAX_STEP_OPS`].
    pub fn step(
        &mut self,
        graph: &DialogueGraphAsset,
        blackboard: &mut NarrativeBlackboard,
    ) -> Result<DialogueStepOutcome, NarrativeStepError> {
        self.step_with_context(graph, blackboard, &EmptyContext)
    }

    /// Read local values first and consult the host for missing keys. Increments start
    /// from the visible value. All writes stay local, so clearing reveals the host value.
    pub fn step_with_context(
        &mut self,
        graph: &DialogueGraphAsset,
        blackboard: &mut NarrativeBlackboard,
        external: &dyn NarrativeContextView,
    ) -> Result<DialogueStepOutcome, NarrativeStepError> {
        self.step_with_context_and_budget(graph, blackboard, external, DEFAULT_MAX_STEP_OPS)
    }

    #[cfg(feature = "runtime")]
    pub(crate) fn step_with_sequence_floor(
        &mut self,
        graph: &DialogueGraphAsset,
        blackboard: &mut NarrativeBlackboard,
        external: &dyn NarrativeContextView,
        sequence_floor: u64,
        other: usize,
    ) -> Result<DialogueStepOutcome, NarrativeStepError> {
        self.step_with_budget_and_floor(
            graph,
            blackboard,
            DEFAULT_MAX_STEP_OPS,
            external,
            sequence_floor,
            other,
        )
    }

    /// Advances the dialogue with an explicit deterministic work budget.
    ///
    /// If the budget is exceeded or any runtime error occurs mid-step, all uncommitted
    /// blackboard mutations applied during this `step()` call are atomically rolled back and the
    /// session cursor remains unchanged.
    pub fn step_with_budget(
        &mut self,
        graph: &DialogueGraphAsset,
        blackboard: &mut NarrativeBlackboard,
        max_ops: u32,
    ) -> Result<DialogueStepOutcome, NarrativeStepError> {
        self.step_with_context_and_budget(graph, blackboard, &EmptyContext, max_ops)
    }

    /// Step with a fallback view and an explicit transactional work budget.
    pub fn step_with_context_and_budget(
        &mut self,
        graph: &DialogueGraphAsset,
        blackboard: &mut NarrativeBlackboard,
        external: &dyn NarrativeContextView,
        max_ops: u32,
    ) -> Result<DialogueStepOutcome, NarrativeStepError> {
        self.step_with_budget_and_floor(graph, blackboard, max_ops, external, 0, 0)
    }

    fn step_with_budget_and_floor(
        &mut self,
        graph: &DialogueGraphAsset,
        blackboard: &mut NarrativeBlackboard,
        max_ops: u32,
        external: &dyn NarrativeContextView,
        sequence_floor: u64,
        other: usize,
    ) -> Result<DialogueStepOutcome, NarrativeStepError> {
        if graph.content_digest() != self.content_digest {
            return Err(NarrativeStepError::ContentDigestMismatch {
                expected: self.content_digest,
                actual: graph.content_digest(),
            });
        }
        match &self.wait_state {
            DialogueWaitState::Ready => {}
            DialogueWaitState::WaitingChoice { .. } => {
                return Err(NarrativeStepError::AwaitingChoice);
            }
            DialogueWaitState::WaitingCommandAck { sequence } => {
                return Err(NarrativeStepError::AwaitingCommandAck {
                    sequence: *sequence,
                });
            }
            DialogueWaitState::Finished => return Err(NarrativeStepError::SessionFinished),
        }

        let admit = |board: &mut NarrativeBlackboard, waiting: usize, undo: &mut Vec<_>| {
            if let Err(actual) =
                crate::limits::SnapshotElements::check(other + board.len() + waiting)
            {
                board.rollback_undo(std::mem::take(undo));
                return Err(NarrativeStepError::CollectionBudgetExceeded { actual });
            }
            Ok(())
        };
        let mut cursor = self.current_node_id.clone();
        let mut ops: u32 = 0;
        let mut undo: Vec<(String, Option<NarrativeValue>)> = Vec::new();

        loop {
            if ops >= max_ops {
                blackboard.rollback_undo(undo);
                return Err(NarrativeStepError::WorkBudgetExceeded { limit: max_ops });
            }
            ops += 1;

            let Some(node) = graph.node(&cursor) else {
                blackboard.rollback_undo(undo);
                return Err(NarrativeStepError::UnknownNode { node_id: cursor });
            };

            let context = &OverlayContextView::new(blackboard, external);
            match &node.kind {
                DialogueNodeKind::Line {
                    speaker_key,
                    text_key,
                    args,
                    plural_count,
                    next,
                } => {
                    let resolved_args = match resolve_args(&node.id, args, context) {
                        Ok(resolved) => resolved,
                        Err(err) => {
                            blackboard.rollback_undo(undo);
                            return Err(err);
                        }
                    };
                    let resolved_plural =
                        match resolve_plural(&node.id, plural_count.as_ref(), context) {
                            Ok(resolved) => resolved,
                            Err(err) => {
                                blackboard.rollback_undo(undo);
                                return Err(err);
                            }
                        };
                    admit(blackboard, 0, &mut undo)?;
                    self.current_node_id = next.clone();
                    self.wait_state = DialogueWaitState::Ready;
                    return Ok(DialogueStepOutcome::Line {
                        node_id: node.id.clone(),
                        speaker_key: speaker_key.clone(),
                        text_key: text_key.clone(),
                        resolved_args,
                        plural_count: resolved_plural,
                    });
                }
                DialogueNodeKind::Choice {
                    prompt_key,
                    prompt_args,
                    prompt_plural_count,
                    options,
                } => {
                    let resolved_prompt_args = match resolve_args(&node.id, prompt_args, context) {
                        Ok(resolved) => resolved,
                        Err(err) => {
                            blackboard.rollback_undo(undo);
                            return Err(err);
                        }
                    };
                    let resolved_prompt_plural =
                        match resolve_plural(&node.id, prompt_plural_count.as_ref(), context) {
                            Ok(resolved) => resolved,
                            Err(err) => {
                                blackboard.rollback_undo(undo);
                                return Err(err);
                            }
                        };
                    let mut available_options = Vec::new();
                    let mut available_ids = Vec::new();
                    for option in options {
                        let visible = option
                            .condition
                            .as_ref()
                            .is_none_or(|cond| cond.evaluate(context));
                        if !visible {
                            continue;
                        }
                        let resolved_args = match resolve_args(&node.id, &option.args, context) {
                            Ok(resolved) => resolved,
                            Err(err) => {
                                blackboard.rollback_undo(undo);
                                return Err(err);
                            }
                        };
                        let resolved_plural =
                            match resolve_plural(&node.id, option.plural_count.as_ref(), context) {
                                Ok(resolved) => resolved,
                                Err(err) => {
                                    blackboard.rollback_undo(undo);
                                    return Err(err);
                                }
                            };
                        available_ids.push(option.choice_id.clone());
                        available_options.push(ResolvedChoiceOption {
                            choice_id: option.choice_id.clone(),
                            text_key: option.text_key.clone(),
                            resolved_args,
                            plural_count: resolved_plural,
                        });
                    }
                    if available_options.is_empty() {
                        blackboard.rollback_undo(undo);
                        return Err(NarrativeStepError::NoAvailableChoices {
                            node_id: node.id.clone(),
                        });
                    }
                    admit(blackboard, available_ids.len(), &mut undo)?;
                    self.current_node_id = node.id.clone();
                    self.wait_state = DialogueWaitState::WaitingChoice {
                        available_choice_ids: available_ids,
                    };
                    return Ok(DialogueStepOutcome::Choices {
                        node_id: node.id.clone(),
                        prompt_key: prompt_key.clone(),
                        prompt_args: resolved_prompt_args,
                        prompt_plural_count: resolved_prompt_plural,
                        options: available_options,
                    });
                }
                DialogueNodeKind::Branch {
                    condition,
                    then_node,
                    else_node,
                } => {
                    cursor = if condition.evaluate(context) {
                        then_node.clone()
                    } else {
                        else_node.clone()
                    };
                }
                DialogueNodeKind::Mutate { mutations, next } => {
                    if let Err(err) =
                        blackboard.apply_batch_recording_undo(mutations, &mut undo, external)
                    {
                        blackboard.rollback_undo(undo);
                        return Err(NarrativeStepError::Blackboard(err));
                    }
                    cursor = next.clone();
                }
                DialogueNodeKind::Command { command, next } => {
                    if self.pending_commands.len() >= MAX_PENDING_COMMANDS {
                        blackboard.rollback_undo(undo);
                        return Err(NarrativeStepError::PendingCommandBufferFull);
                    }
                    let base_seq = self.sequence.max(sequence_floor);
                    let Some(next_seq) = base_seq.checked_add(1) else {
                        blackboard.rollback_undo(undo);
                        return Err(NarrativeStepError::SequenceOverflow);
                    };
                    admit(blackboard, 1 + command.args.len(), &mut undo)?;
                    self.sequence = next_seq;
                    self.current_node_id = next.clone();
                    self.wait_state = DialogueWaitState::WaitingCommandAck { sequence: next_seq };
                    self.pending_commands.push(PendingNarrativeCommand {
                        sequence: next_seq,
                        command: command.clone(),
                    });
                    return Ok(DialogueStepOutcome::Command {
                        node_id: node.id.clone(),
                        sequence: next_seq,
                        command: command.clone(),
                    });
                }
                DialogueNodeKind::Jump { target } => {
                    cursor = target.clone();
                }
                DialogueNodeKind::End => {
                    admit(blackboard, 0, &mut undo)?;
                    self.current_node_id = node.id.clone();
                    self.wait_state = DialogueWaitState::Finished;
                    return Ok(DialogueStepOutcome::Finished {
                        node_id: node.id.clone(),
                    });
                }
            }
        }
    }

    /// Commits a player choice by stable `choice_id`, rejecting stale, unavailable, or duplicate choices.
    pub fn select_choice(
        &mut self,
        graph: &DialogueGraphAsset,
        choice_id: &str,
    ) -> Result<(), NarrativeStepError> {
        self.commit_choice(graph, choice_id, None)
    }

    /// Recheck a displayed option with the same local-first lookup as [`Self::step_with_context`].
    pub fn select_choice_with_context(
        &mut self,
        graph: &DialogueGraphAsset,
        choice_id: &str,
        blackboard: &NarrativeBlackboard,
        external: &dyn NarrativeContextView,
    ) -> Result<(), NarrativeStepError> {
        let context = OverlayContextView::new(blackboard, external);
        self.commit_choice(graph, choice_id, Some(&context))
    }

    fn commit_choice(
        &mut self,
        graph: &DialogueGraphAsset,
        choice_id: &str,
        context: Option<&dyn NarrativeContextView>,
    ) -> Result<(), NarrativeStepError> {
        if graph.content_digest() != self.content_digest {
            return Err(NarrativeStepError::ContentDigestMismatch {
                expected: self.content_digest,
                actual: graph.content_digest(),
            });
        }
        let DialogueWaitState::WaitingChoice {
            available_choice_ids,
        } = &self.wait_state
        else {
            return Err(NarrativeStepError::NotAwaitingChoice);
        };
        if !available_choice_ids.iter().any(|id| id == choice_id) {
            return Err(NarrativeStepError::InvalidChoice {
                node_id: self.current_node_id.clone(),
                choice_id: choice_id.to_owned(),
            });
        }
        let Some(node) = graph.node(&self.current_node_id) else {
            return Err(NarrativeStepError::UnknownNode {
                node_id: self.current_node_id.clone(),
            });
        };
        let DialogueNodeKind::Choice { options, .. } = &node.kind else {
            return Err(NarrativeStepError::InvalidChoice {
                node_id: self.current_node_id.clone(),
                choice_id: choice_id.to_owned(),
            });
        };
        let Some(selected) = options.iter().find(|opt| {
            opt.choice_id == choice_id
                && context.is_none_or(|view| {
                    opt.condition
                        .as_ref()
                        .is_none_or(|cond| cond.evaluate(view))
                })
        }) else {
            return Err(NarrativeStepError::InvalidChoice {
                node_id: self.current_node_id.clone(),
                choice_id: choice_id.to_owned(),
            });
        };
        self.current_node_id = selected.next.clone();
        self.wait_state = DialogueWaitState::Ready;
        Ok(())
    }

    /// Acknowledges a pending command by exact `sequence`, returning the acknowledged command and
    /// unblocking subsequent `step()` calls.
    pub fn ack_command(&mut self, sequence: u64) -> Result<NarrativeCommand, NarrativeStepError> {
        let DialogueWaitState::WaitingCommandAck { sequence: expected } = self.wait_state else {
            return Err(NarrativeStepError::NotAwaitingCommandAck);
        };
        if sequence != expected {
            return Err(NarrativeStepError::UnexpectedCommandAck {
                expected,
                actual: sequence,
            });
        }
        let pos = self
            .pending_commands
            .iter()
            .position(|entry| entry.sequence == sequence)
            .ok_or(NarrativeStepError::UnexpectedCommandAck {
                expected,
                actual: sequence,
            })?;
        let removed = self.pending_commands.remove(pos);
        self.wait_state = DialogueWaitState::Ready;
        Ok(removed.command)
    }
}

fn resolve_args(
    node_id: &str,
    args: &[(String, NarrativeArgSource)],
    context: &dyn NarrativeContextView,
) -> Result<BTreeMap<String, NarrativeValue>, NarrativeStepError> {
    let mut out = BTreeMap::new();
    for (name, source) in args {
        let value =
            source
                .resolve(context)
                .map_err(|key| NarrativeStepError::MissingBlackboardArg {
                    node_id: node_id.to_owned(),
                    arg_name: name.clone(),
                    key,
                })?;
        // A host can compute text outside the blackboard's normal admission path.
        value.validate().map_err(crate::BlackboardError::from)?;
        out.insert(name.clone(), value.into_owned());
    }
    Ok(out)
}

fn resolve_plural(
    node_id: &str,
    source: Option<&NarrativeArgSource>,
    context: &dyn NarrativeContextView,
) -> Result<Option<i64>, NarrativeStepError> {
    let Some(source) = source else {
        return Ok(None);
    };
    let value =
        source
            .resolve(context)
            .map_err(|key| NarrativeStepError::MissingBlackboardArg {
                node_id: node_id.to_owned(),
                arg_name: "plural_count".to_owned(),
                key,
            })?;
    match value.as_ref() {
        NarrativeValue::Int(count) => Ok(Some(*count)),
        other => Err(NarrativeStepError::InvalidPluralCountType {
            node_id: node_id.to_owned(),
            found: other.kind_name(),
        }),
    }
}
