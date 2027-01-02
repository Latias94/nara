use crate::{
    blackboard::{
        NarrativeCommand, NarrativeCondition, NarrativeContextView, NarrativeMutation,
        NarrativeValue,
    },
    digest::ContentDigest,
    limits::{
        MAX_DIALOGUE_NODES, MAX_MUTATIONS_PER_NODE, MAX_NODE_ARGS, MAX_NODE_CHOICES,
        NarrativeValidationError, validate_identifier,
    },
};
use nara_core::wire::WireError;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use thiserror::Error;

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

    pub(crate) fn resolve<'a>(
        &'a self,
        context: &'a dyn NarrativeContextView,
    ) -> Result<Cow<'a, NarrativeValue>, String> {
        match self {
            Self::Literal(value) => Ok(Cow::Borrowed(value)),
            Self::BlackboardKey(key) => context.get(key).ok_or_else(|| key.clone()),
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
