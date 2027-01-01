//! Pure-data dialogue graphs (`DialogueGraphAsset`) and deterministic stepping (`DialogueSession`).

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use nara_core::{source::AssetProductRef, wire::WireError};
use nara_reflect::SchemaValue;
use thiserror::Error;

use crate::{
    blackboard::{
        BlackboardError, NarrativeBlackboard, NarrativeCommand, NarrativeCondition,
        NarrativeMutation, NarrativeValue,
    },
    digest::ContentDigest,
    limits::{
        DEFAULT_MAX_STEP_OPS, MAX_DIALOGUE_NODES, MAX_MUTATIONS_PER_NODE, MAX_NODE_ARGS,
        MAX_NODE_CHOICES, MAX_PENDING_COMMANDS, NarrativeValidationError, validate_identifier,
    },
    snapshot::{
        ContentMismatchPolicy, DialogueSessionSnapshot, NarrativeRestoreError,
        PendingNarrativeCommand, ReconcileOutcome,
    },
};

/// Source of a dynamic argument interpolated into a localized dialogue line, choice, or objective.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum NarrativeArgSource {
    Literal(NarrativeValue),
    BlackboardKey(String),
}

impl NarrativeArgSource {
    pub fn validate(&self) -> Result<(), NarrativeValidationError> {
        match self {
            Self::Literal(value) => value.validate(),
            Self::BlackboardKey(key) => validate_identifier(key, "arg blackboard key"),
        }
    }

    pub fn validate_plural_count(&self) -> Result<(), NarrativeValidationError> {
        self.validate()?;
        if let Self::Literal(value @ (NarrativeValue::Bool(_) | NarrativeValue::Text(_))) = self {
            return Err(NarrativeValidationError::InvalidPluralCountLiteral {
                found: value.kind_name(),
            });
        }
        Ok(())
    }

    pub(crate) fn resolve(
        &self,
        blackboard: &NarrativeBlackboard,
    ) -> Result<NarrativeValue, String> {
        match self {
            Self::Literal(value) => Ok(value.clone()),
            Self::BlackboardKey(key) => blackboard.get(key).cloned().ok_or_else(|| key.clone()),
        }
    }
}

/// One selectable option inside a [`DialogueNodeKind::Choice`] node.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct DialogueChoiceOption {
    pub choice_id: String,
    pub text_key: String,
    #[cfg_attr(feature = "serde", serde(default))]
    pub args: Vec<(String, NarrativeArgSource)>,
    #[cfg_attr(feature = "serde", serde(default))]
    pub plural_count: Option<NarrativeArgSource>,
    #[cfg_attr(feature = "serde", serde(default))]
    pub condition: Option<NarrativeCondition>,
    pub next: String,
}

/// Behavior of a node inside a [`DialogueGraphAsset`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub enum DialogueNodeKind {
    Line {
        #[cfg_attr(feature = "serde", serde(default))]
        speaker_key: Option<String>,
        text_key: String,
        #[cfg_attr(feature = "serde", serde(default))]
        args: Vec<(String, NarrativeArgSource)>,
        #[cfg_attr(feature = "serde", serde(default))]
        plural_count: Option<NarrativeArgSource>,
        next: String,
    },
    Choice {
        #[cfg_attr(feature = "serde", serde(default))]
        prompt_key: Option<String>,
        #[cfg_attr(feature = "serde", serde(default))]
        prompt_args: Vec<(String, NarrativeArgSource)>,
        #[cfg_attr(feature = "serde", serde(default))]
        prompt_plural_count: Option<NarrativeArgSource>,
        options: Vec<DialogueChoiceOption>,
    },
    Branch {
        condition: NarrativeCondition,
        then_node: String,
        else_node: String,
    },
    Mutate {
        mutations: Vec<NarrativeMutation>,
        next: String,
    },
    Command {
        command: NarrativeCommand,
        next: String,
    },
    Jump {
        target: String,
    },
    End,
}

impl DialogueNodeKind {
    /// True for nodes that yield control back to the caller or halt execution.
    #[must_use]
    pub const fn is_yielding_or_halting(&self) -> bool {
        matches!(
            self,
            Self::Line { .. } | Self::Choice { .. } | Self::Command { .. } | Self::End
        )
    }
}

/// One node in a [`DialogueGraphAsset`] addressed by its stable string `id`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct DialogueNode {
    pub id: String,
    pub kind: DialogueNodeKind,
}

/// Static validation errors for [`DialogueGraphAsset`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DialogueValidationError {
    #[error(transparent)]
    Validation(#[from] NarrativeValidationError),
    #[error("dialogue graph must contain at least one node")]
    EmptyGraph,
    #[error("dialogue graph has {actual} nodes, exceeding limit {MAX_DIALOGUE_NODES}")]
    TooManyNodes { actual: usize },
    #[error("duplicate dialogue node id '{node_id}'")]
    DuplicateNodeId { node_id: String },
    #[error("entry node '{entry_node}' does not exist in dialogue graph")]
    MissingEntryNode { entry_node: String },
    #[error("node '{node_id}' references unknown target node '{target}'")]
    DanglingTarget { node_id: String, target: String },
    #[error(
        "choice node '{node_id}' must define between 1 and {MAX_NODE_CHOICES} options (got {actual})"
    )]
    InvalidChoiceCount { node_id: String, actual: usize },
    #[error("choice node '{node_id}' contains duplicate choice id '{choice_id}'")]
    DuplicateChoiceId { node_id: String, choice_id: String },
    #[error("node '{node_id}' defines {actual} format args, exceeding limit {MAX_NODE_ARGS}")]
    TooManyArgs { node_id: String, actual: usize },
    #[error("node '{node_id}' contains duplicate format arg '{arg_name}'")]
    DuplicateArgName { node_id: String, arg_name: String },
    #[error(
        "mutate node '{node_id}' defines {actual} mutations, exceeding limit {MAX_MUTATIONS_PER_NODE}"
    )]
    TooManyMutations { node_id: String, actual: usize },
    #[error("pure-logic cycle with no Line/Choice/Command/End exit detected at node '{node_id}'")]
    UnboundedLogicCycle { node_id: String },
    #[error("encoded dialogue graph exceeds NDLG v1 size limit of {limit} bytes (needed {actual})")]
    PayloadTooLarge { limit: usize, actual: usize },
    #[error("dialogue graph wire encoding failed: {0}")]
    Wire(#[from] WireError),
}

/// Validated, immutable dialogue graph addressed exclusively by stable string node IDs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DialogueGraphAsset {
    graph_id: String,
    entry_node: String,
    nodes: Vec<DialogueNode>,
    node_index: BTreeMap<String, usize>,
    content_digest: ContentDigest,
}

impl DialogueGraphAsset {
    /// Validates nodes, targets, budgets, and static termination, canonicalizes node order by
    /// `node.id`, and computes the BLAKE3 `content_digest` over canonical `NDLG v1` wire bytes.
    pub fn new(
        graph_id: impl Into<String>,
        entry_node: impl Into<String>,
        mut nodes: Vec<DialogueNode>,
    ) -> Result<Self, DialogueValidationError> {
        let graph_id = graph_id.into();
        let entry_node = entry_node.into();
        validate_identifier(&graph_id, "dialogue graph_id")?;
        validate_identifier(&entry_node, "dialogue entry_node")?;

        if nodes.is_empty() {
            return Err(DialogueValidationError::EmptyGraph);
        }
        if nodes.len() > MAX_DIALOGUE_NODES {
            return Err(DialogueValidationError::TooManyNodes {
                actual: nodes.len(),
            });
        }

        // Canonical sort by stable node ID before duplicate check so wire encoding is deterministic.
        nodes.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        let mut node_index = BTreeMap::new();
        for (idx, node) in nodes.iter().enumerate() {
            validate_identifier(&node.id, "dialogue node id")?;
            if node_index.insert(node.id.clone(), idx).is_some() {
                return Err(DialogueValidationError::DuplicateNodeId {
                    node_id: node.id.clone(),
                });
            }
        }

        if !node_index.contains_key(&entry_node) {
            return Err(DialogueValidationError::MissingEntryNode { entry_node });
        }

        validate_dialogue_semantics(&nodes, &node_index)?;

        let cooked_bytes = crate::wire::encode_dialogue_parts(&graph_id, &entry_node, &nodes)
            .map_err(|err| match err {
                WireError::LimitExceeded { limit, actual } => {
                    DialogueValidationError::PayloadTooLarge { limit, actual }
                }
                other => DialogueValidationError::Wire(other),
            })?;
        let content_digest = ContentDigest::blake3(&cooked_bytes);

        Ok(Self {
            graph_id,
            entry_node,
            nodes,
            node_index,
            content_digest,
        })
    }

    pub(crate) fn from_canonical_wire(
        graph_id: String,
        entry_node: String,
        nodes: Vec<DialogueNode>,
        raw_wire_bytes: &[u8],
    ) -> Result<Self, DialogueValidationError> {
        validate_identifier(&graph_id, "dialogue graph_id")?;
        validate_identifier(&entry_node, "dialogue entry_node")?;
        if nodes.is_empty() {
            return Err(DialogueValidationError::EmptyGraph);
        }
        if nodes.len() > MAX_DIALOGUE_NODES {
            return Err(DialogueValidationError::TooManyNodes {
                actual: nodes.len(),
            });
        }
        let mut node_index = BTreeMap::new();
        for (idx, node) in nodes.iter().enumerate() {
            validate_identifier(&node.id, "dialogue node id")?;
            if node_index.insert(node.id.clone(), idx).is_some() {
                return Err(DialogueValidationError::DuplicateNodeId {
                    node_id: node.id.clone(),
                });
            }
        }
        if !node_index.contains_key(&entry_node) {
            return Err(DialogueValidationError::MissingEntryNode { entry_node });
        }
        validate_dialogue_semantics(&nodes, &node_index)?;
        Ok(Self {
            graph_id,
            entry_node,
            nodes,
            node_index,
            content_digest: ContentDigest::blake3(raw_wire_bytes),
        })
    }

    #[must_use]
    pub fn graph_id(&self) -> &str {
        &self.graph_id
    }

    #[must_use]
    pub fn entry_node(&self) -> &str {
        &self.entry_node
    }

    #[must_use]
    pub fn nodes(&self) -> &[DialogueNode] {
        &self.nodes
    }

    #[must_use]
    pub fn node(&self, node_id: &str) -> Option<&DialogueNode> {
        self.node_index.get(node_id).map(|&idx| &self.nodes[idx])
    }

    #[must_use]
    pub const fn content_digest(&self) -> ContentDigest {
        self.content_digest
    }
}

fn validate_args_list(
    node_id: &str,
    args: &[(String, NarrativeArgSource)],
) -> Result<(), DialogueValidationError> {
    if args.len() > MAX_NODE_ARGS {
        return Err(DialogueValidationError::TooManyArgs {
            node_id: node_id.to_owned(),
            actual: args.len(),
        });
    }
    let mut seen = BTreeSet::new();
    for (name, source) in args {
        validate_identifier(name, "format arg name")?;
        if !seen.insert(name.as_str()) {
            return Err(DialogueValidationError::DuplicateArgName {
                node_id: node_id.to_owned(),
                arg_name: name.clone(),
            });
        }
        source.validate()?;
    }
    Ok(())
}

fn validate_dialogue_semantics(
    nodes: &[DialogueNode],
    node_index: &BTreeMap<String, usize>,
) -> Result<(), DialogueValidationError> {
    let check_target = |node_id: &str, target: &str| -> Result<usize, DialogueValidationError> {
        validate_identifier(target, "dialogue target node id")?;
        node_index
            .get(target)
            .copied()
            .ok_or_else(|| DialogueValidationError::DanglingTarget {
                node_id: node_id.to_owned(),
                target: target.to_owned(),
            })
    };

    // Reverse edges from pure-logic transitions (Branch, Mutate, Jump) to detect any pure-logic
    // subgraph / SCC that cannot reach a yielding or halting exit (Line, Choice, Command, End).
    let mut reverse_logic_edges: Vec<Vec<usize>> = vec![Vec::new(); nodes.len()];
    let mut can_reach_exit = vec![false; nodes.len()];
    let mut queue = VecDeque::new();

    for (idx, node) in nodes.iter().enumerate() {
        match &node.kind {
            DialogueNodeKind::Line {
                speaker_key,
                text_key,
                args,
                plural_count,
                next,
            } => {
                if let Some(speaker) = speaker_key {
                    validate_identifier(speaker, "speaker_key")?;
                }
                validate_identifier(text_key, "line text_key")?;
                validate_args_list(&node.id, args)?;
                if let Some(plural) = plural_count {
                    plural.validate_plural_count()?;
                }
                check_target(&node.id, next)?;
                can_reach_exit[idx] = true;
                queue.push_back(idx);
            }
            DialogueNodeKind::Choice {
                prompt_key,
                prompt_args,
                prompt_plural_count,
                options,
            } => {
                if let Some(prompt) = prompt_key {
                    validate_identifier(prompt, "choice prompt_key")?;
                }
                validate_args_list(&node.id, prompt_args)?;
                if let Some(plural) = prompt_plural_count {
                    plural.validate_plural_count()?;
                }
                if options.is_empty() || options.len() > MAX_NODE_CHOICES {
                    return Err(DialogueValidationError::InvalidChoiceCount {
                        node_id: node.id.clone(),
                        actual: options.len(),
                    });
                }
                let mut seen_choices = BTreeSet::new();
                for option in options {
                    validate_identifier(&option.choice_id, "choice_id")?;
                    if !seen_choices.insert(option.choice_id.as_str()) {
                        return Err(DialogueValidationError::DuplicateChoiceId {
                            node_id: node.id.clone(),
                            choice_id: option.choice_id.clone(),
                        });
                    }
                    validate_identifier(&option.text_key, "choice text_key")?;
                    validate_args_list(&node.id, &option.args)?;
                    if let Some(plural) = &option.plural_count {
                        plural.validate_plural_count()?;
                    }
                    if let Some(cond) = &option.condition {
                        cond.validate()?;
                    }
                    check_target(&node.id, &option.next)?;
                }
                can_reach_exit[idx] = true;
                queue.push_back(idx);
            }
            DialogueNodeKind::Branch {
                condition,
                then_node,
                else_node,
            } => {
                condition.validate()?;
                let then_idx = check_target(&node.id, then_node)?;
                let else_idx = check_target(&node.id, else_node)?;
                let static_outcome = condition.static_bool();
                if static_outcome != Some(false) {
                    reverse_logic_edges[then_idx].push(idx);
                }
                if static_outcome != Some(true) {
                    reverse_logic_edges[else_idx].push(idx);
                }
            }
            DialogueNodeKind::Mutate { mutations, next } => {
                if mutations.len() > MAX_MUTATIONS_PER_NODE {
                    return Err(DialogueValidationError::TooManyMutations {
                        node_id: node.id.clone(),
                        actual: mutations.len(),
                    });
                }
                for mutation in mutations {
                    mutation.validate()?;
                }
                let next_idx = check_target(&node.id, next)?;
                reverse_logic_edges[next_idx].push(idx);
            }
            DialogueNodeKind::Command { command, next } => {
                command.validate()?;
                check_target(&node.id, next)?;
                can_reach_exit[idx] = true;
                queue.push_back(idx);
            }
            DialogueNodeKind::Jump { target } => {
                let target_idx = check_target(&node.id, target)?;
                reverse_logic_edges[target_idx].push(idx);
            }
            DialogueNodeKind::End => {
                can_reach_exit[idx] = true;
                queue.push_back(idx);
            }
        }
    }

    // Reverse BFS from all yielding/halting nodes across pure-logic transitions.
    while let Some(current) = queue.pop_front() {
        for &prev in &reverse_logic_edges[current] {
            if !can_reach_exit[prev] {
                can_reach_exit[prev] = true;
                queue.push_back(prev);
            }
        }
    }

    for (idx, reachable) in can_reach_exit.iter().enumerate() {
        if !reachable {
            return Err(DialogueValidationError::UnboundedLogicCycle {
                node_id: nodes[idx].id.clone(),
            });
        }
    }

    Ok(())
}

/// Explicit wait state of a [`DialogueSession`].
#[derive(Debug, Clone, PartialEq, Eq, SchemaValue)]
#[schema(crate = "nara_reflect")]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum DialogueWaitState {
    #[schema(discriminant = 0)]
    Ready,
    #[schema(discriminant = 1)]
    WaitingChoice { available_choice_ids: Vec<String> },
    #[schema(discriminant = 2)]
    WaitingCommandAck { sequence: u64 },
    #[schema(discriminant = 3)]
    Finished,
}

/// One resolved choice option returned by [`DialogueStepOutcome::Choices`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedChoiceOption {
    pub choice_id: String,
    pub text_key: String,
    pub resolved_args: BTreeMap<String, NarrativeValue>,
    pub plural_count: Option<i64>,
}

/// Observable deterministic output of [`DialogueSession::step`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DialogueStepOutcome {
    Line {
        node_id: String,
        speaker_key: Option<String>,
        text_key: String,
        resolved_args: BTreeMap<String, NarrativeValue>,
        plural_count: Option<i64>,
    },
    Choices {
        node_id: String,
        prompt_key: Option<String>,
        prompt_args: BTreeMap<String, NarrativeValue>,
        prompt_plural_count: Option<i64>,
        options: Vec<ResolvedChoiceOption>,
    },
    Command {
        node_id: String,
        sequence: u64,
        command: NarrativeCommand,
    },
    Finished {
        node_id: String,
    },
}

/// Errors returned while stepping, choosing, or acknowledging commands in a [`DialogueSession`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum NarrativeStepError {
    #[error("dialogue step requires {actual} snapshot elements")]
    CollectionBudgetExceeded { actual: usize },
    #[error(
        "dialogue graph content digest mismatch (session expects {expected}, asset has {actual})"
    )]
    ContentDigestMismatch {
        expected: ContentDigest,
        actual: ContentDigest,
    },
    #[error("dialogue session is waiting for a player choice")]
    AwaitingChoice,
    #[error("dialogue session is waiting for command ack sequence {sequence}")]
    AwaitingCommandAck { sequence: u64 },
    #[error("dialogue session is not currently waiting for a choice")]
    NotAwaitingChoice,
    #[error("dialogue session is not currently waiting for a command ack")]
    NotAwaitingCommandAck,
    #[error("dialogue session has already finished")]
    SessionFinished,
    #[error("choice '{choice_id}' is unavailable or invalid at node '{node_id}'")]
    InvalidChoice { node_id: String, choice_id: String },
    #[error("command ack sequence mismatch (expected {expected}, got {actual})")]
    UnexpectedCommandAck { expected: u64, actual: u64 },
    #[error("node '{node_id}' does not exist in dialogue graph")]
    UnknownNode { node_id: String },
    #[error("choice node '{node_id}' has zero available choices under the current blackboard")]
    NoAvailableChoices { node_id: String },
    #[error("node '{node_id}' format arg '{arg_name}' references missing blackboard key '{key}'")]
    MissingBlackboardArg {
        node_id: String,
        arg_name: String,
        key: String,
    },
    #[error("node '{node_id}' plural count expects an Int value, found {found}")]
    InvalidPluralCountType {
        node_id: String,
        found: &'static str,
    },
    #[error("step work budget of {limit} operations exceeded; mutations rolled back")]
    WorkBudgetExceeded { limit: u32 },
    #[error("dialogue command sequence counter exhausted")]
    SequenceOverflow,
    #[error("pending command buffer exceeded limit {MAX_PENDING_COMMANDS}")]
    PendingCommandBufferFull,
    #[error(transparent)]
    Blackboard(#[from] BlackboardError),
}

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
        blackboard: &NarrativeBlackboard,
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
        let outcome = session.reconcile_graph(graph, blackboard, policy)?;
        Ok((session, outcome))
    }

    /// Reconciles this session against a loaded or reloaded `DialogueGraphAsset` under `policy`.
    pub fn reconcile_graph(
        &mut self,
        graph: &DialogueGraphAsset,
        blackboard: &NarrativeBlackboard,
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
                                        .is_none_or(|cond| cond.evaluate(blackboard))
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
        self.step_with_budget(graph, blackboard, DEFAULT_MAX_STEP_OPS)
    }

    #[cfg(feature = "runtime")]
    pub(crate) fn step_with_sequence_floor(
        &mut self,
        graph: &DialogueGraphAsset,
        blackboard: &mut NarrativeBlackboard,
        sequence_floor: u64,
        other: usize,
    ) -> Result<DialogueStepOutcome, NarrativeStepError> {
        self.step_with_budget_and_floor(
            graph,
            blackboard,
            DEFAULT_MAX_STEP_OPS,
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
        self.step_with_budget_and_floor(graph, blackboard, max_ops, 0, 0)
    }

    fn step_with_budget_and_floor(
        &mut self,
        graph: &DialogueGraphAsset,
        blackboard: &mut NarrativeBlackboard,
        max_ops: u32,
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

            match &node.kind {
                DialogueNodeKind::Line {
                    speaker_key,
                    text_key,
                    args,
                    plural_count,
                    next,
                } => {
                    let resolved_args = match resolve_args(&node.id, args, blackboard) {
                        Ok(resolved) => resolved,
                        Err(err) => {
                            blackboard.rollback_undo(undo);
                            return Err(err);
                        }
                    };
                    let resolved_plural =
                        match resolve_plural(&node.id, plural_count.as_ref(), blackboard) {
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
                    let resolved_prompt_args = match resolve_args(&node.id, prompt_args, blackboard)
                    {
                        Ok(resolved) => resolved,
                        Err(err) => {
                            blackboard.rollback_undo(undo);
                            return Err(err);
                        }
                    };
                    let resolved_prompt_plural =
                        match resolve_plural(&node.id, prompt_plural_count.as_ref(), blackboard) {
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
                            .is_none_or(|cond| cond.evaluate(blackboard));
                        if !visible {
                            continue;
                        }
                        let resolved_args = match resolve_args(&node.id, &option.args, blackboard) {
                            Ok(resolved) => resolved,
                            Err(err) => {
                                blackboard.rollback_undo(undo);
                                return Err(err);
                            }
                        };
                        let resolved_plural = match resolve_plural(
                            &node.id,
                            option.plural_count.as_ref(),
                            blackboard,
                        ) {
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
                    cursor = if condition.evaluate(blackboard) {
                        then_node.clone()
                    } else {
                        else_node.clone()
                    };
                }
                DialogueNodeKind::Mutate { mutations, next } => {
                    if let Err(err) = blackboard.apply_batch_recording_undo(mutations, &mut undo) {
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
        let Some(selected) = options.iter().find(|opt| opt.choice_id == choice_id) else {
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
    blackboard: &NarrativeBlackboard,
) -> Result<BTreeMap<String, NarrativeValue>, NarrativeStepError> {
    let mut out = BTreeMap::new();
    for (name, source) in args {
        let value =
            source
                .resolve(blackboard)
                .map_err(|key| NarrativeStepError::MissingBlackboardArg {
                    node_id: node_id.to_owned(),
                    arg_name: name.clone(),
                    key,
                })?;
        out.insert(name.clone(), value);
    }
    Ok(out)
}

fn resolve_plural(
    node_id: &str,
    source: Option<&NarrativeArgSource>,
    blackboard: &NarrativeBlackboard,
) -> Result<Option<i64>, NarrativeStepError> {
    let Some(source) = source else {
        return Ok(None);
    };
    let value =
        source
            .resolve(blackboard)
            .map_err(|key| NarrativeStepError::MissingBlackboardArg {
                node_id: node_id.to_owned(),
                arg_name: "plural_count".to_owned(),
                key,
            })?;
    match value {
        NarrativeValue::Int(count) => Ok(Some(count)),
        other => Err(NarrativeStepError::InvalidPluralCountType {
            node_id: node_id.to_owned(),
            found: other.kind_name(),
        }),
    }
}
