//! Pure-data quest catalogs (`QuestCatalogAsset`) and deterministic progression (`QuestTracker`).
//!
//! ## Deterministic Conflict & Terminal Rules
//! - **Terminal-state immutability**: Once a quest transitions to [`QuestState::Completed`] or
//!   [`QuestState::Failed`], all subsequent `start_quest`, `record_progress`, and `evaluate` calls
//!   leave it unchanged and never re-emit events or rewards.
//! - **Failure-before-Completion precedence**: If both a failure condition (quest-level or active
//!   stage-level) and completion criteria hold on the same evaluation pass, **Failure takes
//!   deterministic precedence over Completion**.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use nara_core::wire::WireError;
use nara_reflect::SchemaValue;
use thiserror::Error;

use crate::{
    blackboard::{
        BlackboardError, NarrativeBlackboard, NarrativeCommand, NarrativeCondition,
        NarrativeMutation,
    },
    dialogue::NarrativeArgSource,
    digest::ContentDigest,
    limits::{
        DEFAULT_MAX_QUEST_CASCADE_OPS, MAX_MUTATIONS_PER_NODE, MAX_NODE_ARGS, MAX_OBJECTIVE_TARGET,
        MAX_QUEST_PREREQUISITES, MAX_QUEST_REWARD_COMMANDS, MAX_QUEST_SCAN_OPS, MAX_QUEST_STAGES,
        MAX_QUEST_TRACKER_ENTRIES, MAX_QUESTS, MAX_STAGE_OBJECTIVES, NarrativeValidationError,
        SnapshotElements, validate_identifier,
    },
};

/// One trackable objective inside a [`QuestStageDef`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct QuestObjectiveDef {
    pub objective_id: String,
    pub description_key: String,
    pub target_count: i64,
    /// Optional integer blackboard key whose value automatically drives objective progress during
    /// [`QuestTracker::evaluate`].
    #[cfg_attr(feature = "serde", serde(default))]
    pub progress_key: Option<String>,
    /// Optional format arguments used when validating/rendering `description_key`.
    #[cfg_attr(feature = "serde", serde(default))]
    pub args: Vec<(String, NarrativeArgSource)>,
    /// Optional plural count source used when validating/rendering `description_key`.
    #[cfg_attr(feature = "serde", serde(default))]
    pub plural_count: Option<NarrativeArgSource>,
}

/// One sequential stage inside a [`QuestDef`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct QuestStageDef {
    pub stage_id: String,
    pub title_key: String,
    pub objectives: Vec<QuestObjectiveDef>,
    /// Additional condition that must hold alongside all objectives reaching `target_count`.
    #[cfg_attr(feature = "serde", serde(default))]
    pub completion_condition: Option<NarrativeCondition>,
    /// Optional stage-scoped failure condition (checked before stage completion).
    #[cfg_attr(feature = "serde", serde(default))]
    pub failure_condition: Option<NarrativeCondition>,
    #[cfg_attr(feature = "serde", serde(default))]
    pub on_enter: Vec<NarrativeMutation>,
    #[cfg_attr(feature = "serde", serde(default))]
    pub on_complete: Vec<NarrativeMutation>,
}

/// Pure-data definition of one quest in a [`QuestCatalogAsset`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct QuestDef {
    pub quest_id: String,
    pub title_key: String,
    pub description_key: String,
    #[cfg_attr(feature = "serde", serde(default))]
    pub prerequisites: Vec<String>,
    #[cfg_attr(feature = "serde", serde(default))]
    pub auto_start: bool,
    #[cfg_attr(feature = "serde", serde(default))]
    pub start_condition: Option<NarrativeCondition>,
    pub stages: Vec<QuestStageDef>,
    #[cfg_attr(feature = "serde", serde(default))]
    pub completion_condition: Option<NarrativeCondition>,
    #[cfg_attr(feature = "serde", serde(default))]
    pub failure_condition: Option<NarrativeCondition>,
    #[cfg_attr(feature = "serde", serde(default))]
    pub on_complete: Vec<NarrativeMutation>,
    #[cfg_attr(feature = "serde", serde(default))]
    pub on_fail: Vec<NarrativeMutation>,
    #[cfg_attr(feature = "serde", serde(default))]
    pub reward_commands: Vec<NarrativeCommand>,
}

impl QuestDef {
    #[must_use]
    pub fn first_stage(&self) -> &QuestStageDef {
        &self.stages[0]
    }

    #[must_use]
    pub fn stage(&self, stage_id: &str) -> Option<&QuestStageDef> {
        self.stages.iter().find(|s| s.stage_id == stage_id)
    }

    #[must_use]
    pub fn stage_index(&self, stage_id: &str) -> Option<usize> {
        self.stages.iter().position(|s| s.stage_id == stage_id)
    }
}

/// Static validation errors for [`QuestCatalogAsset`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum QuestValidationError {
    #[error(transparent)]
    Validation(#[from] NarrativeValidationError),
    #[error("quest catalog has {actual} quests, exceeding limit {MAX_QUESTS}")]
    TooManyQuests { actual: usize },
    #[error("duplicate quest id '{quest_id}'")]
    DuplicateQuestId { quest_id: String },
    #[error(
        "quest '{quest_id}' declares {actual} prerequisites, exceeding limit {MAX_QUEST_PREREQUISITES}"
    )]
    TooManyPrerequisites { quest_id: String, actual: usize },
    #[error("quest '{quest_id}' declares duplicate prerequisite '{prerequisite}'")]
    DuplicatePrerequisite {
        quest_id: String,
        prerequisite: String,
    },
    #[error("quest '{quest_id}' references unknown prerequisite '{prerequisite}'")]
    UnknownPrerequisite {
        quest_id: String,
        prerequisite: String,
    },
    #[error("quest prerequisite cycle detected involving quest '{quest_id}'")]
    PrerequisiteCycle { quest_id: String },
    #[error(
        "quest '{quest_id}' must define between 1 and {MAX_QUEST_STAGES} stages (got {actual})"
    )]
    InvalidStageCount { quest_id: String, actual: usize },
    #[error("quest '{quest_id}' contains duplicate stage id '{stage_id}'")]
    DuplicateStageId { quest_id: String, stage_id: String },
    #[error(
        "quest '{quest_id}' stage '{stage_id}' must define between 1 and {MAX_STAGE_OBJECTIVES} objectives (got {actual})"
    )]
    InvalidObjectiveCount {
        quest_id: String,
        stage_id: String,
        actual: usize,
    },
    #[error(
        "quest '{quest_id}' stage '{stage_id}' contains duplicate objective id '{objective_id}'"
    )]
    DuplicateObjectiveId {
        quest_id: String,
        stage_id: String,
        objective_id: String,
    },
    #[error(
        "quest '{quest_id}' stage '{stage_id}' objective '{objective_id}' target_count {target_count} must be in 1..={MAX_OBJECTIVE_TARGET}"
    )]
    InvalidObjectiveTarget {
        quest_id: String,
        stage_id: String,
        objective_id: String,
        target_count: i64,
    },
    #[error(
        "quest '{quest_id}' stage '{stage_id}' objective '{objective_id}' has {actual} args, exceeding limit {MAX_NODE_ARGS}"
    )]
    TooManyObjectiveArgs {
        quest_id: String,
        stage_id: String,
        objective_id: String,
        actual: usize,
    },
    #[error(
        "quest '{quest_id}' stage '{stage_id}' objective '{objective_id}' has duplicate arg '{arg_name}'"
    )]
    DuplicateObjectiveArg {
        quest_id: String,
        stage_id: String,
        objective_id: String,
        arg_name: String,
    },
    #[error(
        "quest '{quest_id}' defines {actual} mutations in {hook}, exceeding limit {MAX_MUTATIONS_PER_NODE}"
    )]
    TooManyMutations {
        quest_id: String,
        hook: &'static str,
        actual: usize,
    },
    #[error(
        "quest '{quest_id}' defines {actual} reward commands, exceeding limit {MAX_QUEST_REWARD_COMMANDS}"
    )]
    TooManyRewardCommands { quest_id: String, actual: usize },
    #[error("encoded quest catalog exceeds NQST v1 size limit of {limit} bytes (needed {actual})")]
    PayloadTooLarge { limit: usize, actual: usize },
    #[error("quest catalog wire encoding failed: {0}")]
    Wire(#[from] WireError),
}

/// Validated, immutable quest catalog with acyclic prerequisite DAG and canonical BLAKE3 digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuestCatalogAsset {
    catalog_id: String,
    quests: Vec<QuestDef>,
    quest_index: BTreeMap<String, usize>,
    content_digest: ContentDigest,
}

impl QuestCatalogAsset {
    /// Validates quests, budgets, and prerequisite acyclicity, canonicalizes quest order by
    /// `quest_id`, and computes the BLAKE3 `content_digest` over canonical `NQST v1` wire bytes.
    pub fn new(
        catalog_id: impl Into<String>,
        mut quests: Vec<QuestDef>,
    ) -> Result<Self, QuestValidationError> {
        let catalog_id = catalog_id.into();
        validate_identifier(&catalog_id, "quest catalog_id")?;
        if quests.len() > MAX_QUESTS {
            return Err(QuestValidationError::TooManyQuests {
                actual: quests.len(),
            });
        }
        quests.sort_unstable_by(|a, b| a.quest_id.cmp(&b.quest_id));
        let mut quest_index = BTreeMap::new();
        for (idx, quest) in quests.iter().enumerate() {
            validate_identifier(&quest.quest_id, "quest_id")?;
            if quest_index.insert(quest.quest_id.clone(), idx).is_some() {
                return Err(QuestValidationError::DuplicateQuestId {
                    quest_id: quest.quest_id.clone(),
                });
            }
        }
        validate_quest_semantics(&quests, &quest_index)?;
        let cooked_bytes =
            crate::wire::encode_quest_parts(&catalog_id, &quests).map_err(|err| match err {
                WireError::LimitExceeded { limit, actual } => {
                    QuestValidationError::PayloadTooLarge { limit, actual }
                }
                other => QuestValidationError::Wire(other),
            })?;
        let content_digest = ContentDigest::blake3(&cooked_bytes);
        Ok(Self {
            catalog_id,
            quests,
            quest_index,
            content_digest,
        })
    }

    pub(crate) fn from_canonical_wire(
        catalog_id: String,
        quests: Vec<QuestDef>,
        raw_wire_bytes: &[u8],
    ) -> Result<Self, QuestValidationError> {
        validate_identifier(&catalog_id, "quest catalog_id")?;
        if quests.len() > MAX_QUESTS {
            return Err(QuestValidationError::TooManyQuests {
                actual: quests.len(),
            });
        }
        let mut quest_index = BTreeMap::new();
        for (idx, quest) in quests.iter().enumerate() {
            validate_identifier(&quest.quest_id, "quest_id")?;
            if quest_index.insert(quest.quest_id.clone(), idx).is_some() {
                return Err(QuestValidationError::DuplicateQuestId {
                    quest_id: quest.quest_id.clone(),
                });
            }
        }
        validate_quest_semantics(&quests, &quest_index)?;
        Ok(Self {
            catalog_id,
            quests,
            quest_index,
            content_digest: ContentDigest::blake3(raw_wire_bytes),
        })
    }

    #[must_use]
    pub fn catalog_id(&self) -> &str {
        &self.catalog_id
    }

    #[must_use]
    pub fn quests(&self) -> &[QuestDef] {
        &self.quests
    }

    #[must_use]
    pub fn quest(&self, quest_id: &str) -> Option<&QuestDef> {
        self.quest_index.get(quest_id).map(|&idx| &self.quests[idx])
    }

    #[must_use]
    pub const fn content_digest(&self) -> ContentDigest {
        self.content_digest
    }
}

fn validate_quest_mutations(
    quest_id: &str,
    hook: &'static str,
    mutations: &[NarrativeMutation],
) -> Result<(), QuestValidationError> {
    if mutations.len() > MAX_MUTATIONS_PER_NODE {
        return Err(QuestValidationError::TooManyMutations {
            quest_id: quest_id.to_owned(),
            hook,
            actual: mutations.len(),
        });
    }
    for mutation in mutations {
        mutation.validate()?;
    }
    Ok(())
}

fn validate_quest_semantics(
    quests: &[QuestDef],
    quest_index: &BTreeMap<String, usize>,
) -> Result<(), QuestValidationError> {
    let mut indegree = vec![0usize; quests.len()];
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); quests.len()];

    for (idx, quest) in quests.iter().enumerate() {
        validate_identifier(&quest.title_key, "quest title_key")?;
        validate_identifier(&quest.description_key, "quest description_key")?;
        if quest.prerequisites.len() > MAX_QUEST_PREREQUISITES {
            return Err(QuestValidationError::TooManyPrerequisites {
                quest_id: quest.quest_id.clone(),
                actual: quest.prerequisites.len(),
            });
        }
        let mut seen_prereqs = BTreeSet::new();
        for prereq in &quest.prerequisites {
            validate_identifier(prereq, "quest prerequisite")?;
            if !seen_prereqs.insert(prereq.as_str()) {
                return Err(QuestValidationError::DuplicatePrerequisite {
                    quest_id: quest.quest_id.clone(),
                    prerequisite: prereq.clone(),
                });
            }
            let Some(&prereq_idx) = quest_index.get(prereq) else {
                return Err(QuestValidationError::UnknownPrerequisite {
                    quest_id: quest.quest_id.clone(),
                    prerequisite: prereq.clone(),
                });
            };
            if prereq_idx == idx {
                return Err(QuestValidationError::PrerequisiteCycle {
                    quest_id: quest.quest_id.clone(),
                });
            }
            dependents[prereq_idx].push(idx);
            indegree[idx] += 1;
        }

        if let Some(cond) = &quest.start_condition {
            cond.validate()?;
        }
        if let Some(cond) = &quest.completion_condition {
            cond.validate()?;
        }
        if let Some(cond) = &quest.failure_condition {
            cond.validate()?;
        }
        validate_quest_mutations(&quest.quest_id, "on_complete", &quest.on_complete)?;
        validate_quest_mutations(&quest.quest_id, "on_fail", &quest.on_fail)?;
        if quest.reward_commands.len() > MAX_QUEST_REWARD_COMMANDS {
            return Err(QuestValidationError::TooManyRewardCommands {
                quest_id: quest.quest_id.clone(),
                actual: quest.reward_commands.len(),
            });
        }
        for cmd in &quest.reward_commands {
            cmd.validate()?;
        }

        if quest.stages.is_empty() || quest.stages.len() > MAX_QUEST_STAGES {
            return Err(QuestValidationError::InvalidStageCount {
                quest_id: quest.quest_id.clone(),
                actual: quest.stages.len(),
            });
        }
        let mut seen_stages = BTreeSet::new();
        for stage in &quest.stages {
            validate_identifier(&stage.stage_id, "quest stage_id")?;
            if !seen_stages.insert(stage.stage_id.as_str()) {
                return Err(QuestValidationError::DuplicateStageId {
                    quest_id: quest.quest_id.clone(),
                    stage_id: stage.stage_id.clone(),
                });
            }
            validate_identifier(&stage.title_key, "quest stage title_key")?;
            if let Some(cond) = &stage.completion_condition {
                cond.validate()?;
            }
            if let Some(cond) = &stage.failure_condition {
                cond.validate()?;
            }
            validate_quest_mutations(&quest.quest_id, "stage.on_enter", &stage.on_enter)?;
            validate_quest_mutations(&quest.quest_id, "stage.on_complete", &stage.on_complete)?;

            if stage.objectives.is_empty() || stage.objectives.len() > MAX_STAGE_OBJECTIVES {
                return Err(QuestValidationError::InvalidObjectiveCount {
                    quest_id: quest.quest_id.clone(),
                    stage_id: stage.stage_id.clone(),
                    actual: stage.objectives.len(),
                });
            }
            let mut seen_objectives = BTreeSet::new();
            for obj in &stage.objectives {
                validate_identifier(&obj.objective_id, "quest objective_id")?;
                if !seen_objectives.insert(obj.objective_id.as_str()) {
                    return Err(QuestValidationError::DuplicateObjectiveId {
                        quest_id: quest.quest_id.clone(),
                        stage_id: stage.stage_id.clone(),
                        objective_id: obj.objective_id.clone(),
                    });
                }
                validate_identifier(&obj.description_key, "quest objective description_key")?;
                if !(1..=MAX_OBJECTIVE_TARGET).contains(&obj.target_count) {
                    return Err(QuestValidationError::InvalidObjectiveTarget {
                        quest_id: quest.quest_id.clone(),
                        stage_id: stage.stage_id.clone(),
                        objective_id: obj.objective_id.clone(),
                        target_count: obj.target_count,
                    });
                }
                if let Some(key) = &obj.progress_key {
                    validate_identifier(key, "quest objective progress_key")?;
                }
                if obj.args.len() > MAX_NODE_ARGS {
                    return Err(QuestValidationError::TooManyObjectiveArgs {
                        quest_id: quest.quest_id.clone(),
                        stage_id: stage.stage_id.clone(),
                        objective_id: obj.objective_id.clone(),
                        actual: obj.args.len(),
                    });
                }
                let mut seen_args = BTreeSet::new();
                for (name, source) in &obj.args {
                    validate_identifier(name, "quest objective arg name")?;
                    if !seen_args.insert(name.as_str()) {
                        return Err(QuestValidationError::DuplicateObjectiveArg {
                            quest_id: quest.quest_id.clone(),
                            stage_id: stage.stage_id.clone(),
                            objective_id: obj.objective_id.clone(),
                            arg_name: name.clone(),
                        });
                    }
                    source.validate()?;
                }
                if let Some(plural) = &obj.plural_count {
                    plural.validate_plural_count()?;
                }
            }
        }
    }

    // Kahn's topological sort verifying the prerequisite graph is a strict DAG.
    let mut ready = VecDeque::new();
    for (idx, &deg) in indegree.iter().enumerate() {
        if deg == 0 {
            ready.push_back(idx);
        }
    }
    while let Some(node) = ready.pop_front() {
        for &next in &dependents[node] {
            indegree[next] -= 1;
            if indegree[next] == 0 {
                ready.push_back(next);
            }
        }
    }
    if let Some(mut node) = indegree.iter().position(|&deg| deg > 0) {
        // Blocked quests can precede the cycle. Follow residual prerequisites
        // until the repeated node identifies the start of the cyclic suffix.
        let mut visited = vec![None; quests.len()];
        let mut path = Vec::new();
        let start = loop {
            if let Some(start) = visited[node] {
                break start;
            }
            visited[node] = Some(path.len());
            path.push(node);
            node = quests[node]
                .prerequisites
                .iter()
                .map(|id| quest_index[id])
                .filter(|&idx| indegree[idx] > 0)
                .min()
                .expect("positive indegree requires a remaining prerequisite");
        };
        // Both catalog constructors index quests in lexical order.
        let cycle_idx = *path[start..].iter().min().expect("nonempty cycle");
        return Err(QuestValidationError::PrerequisiteCycle {
            quest_id: quests[cycle_idx].quest_id.clone(),
        });
    }
    Ok(())
}

/// Persistent state of a single quest.
#[derive(Debug, Clone, Default, PartialEq, Eq, SchemaValue)]
#[schema(crate = "nara_reflect")]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum QuestState {
    #[default]
    #[schema(discriminant = 0)]
    Inactive,
    #[schema(discriminant = 1)]
    Active {
        stage_id: String,
        progress: BTreeMap<String, i64>,
    },
    #[schema(discriminant = 2)]
    Completed,
    #[schema(discriminant = 3)]
    Failed,
}

impl QuestState {
    #[must_use]
    pub const fn is_terminal(&self) -> bool {
        matches!(self, Self::Completed | Self::Failed)
    }

    #[must_use]
    pub const fn is_active(&self) -> bool {
        matches!(self, Self::Active { .. })
    }
}

/// Deterministic event emitted by [`QuestTracker`] transitions.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "runtime", derive(nara_ecs::Message))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum QuestEvent {
    Started {
        quest_id: String,
        stage_id: String,
    },
    ObjectiveProgressed {
        quest_id: String,
        stage_id: String,
        objective_id: String,
        progress: i64,
        target: i64,
    },
    StageAdvanced {
        quest_id: String,
        from_stage_id: String,
        to_stage_id: String,
    },
    Completed {
        quest_id: String,
        reward_commands: Vec<NarrativeCommand>,
    },
    Failed {
        quest_id: String,
    },
}

/// Errors returned while mutating or evaluating a [`QuestTracker`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum QuestError {
    #[error("unknown quest '{quest_id}'")]
    UnknownQuest { quest_id: String },
    #[error("unknown stage '{stage_id}' on quest '{quest_id}'")]
    UnknownStage { quest_id: String, stage_id: String },
    #[error("unknown objective '{objective_id}' on quest '{quest_id}' stage '{stage_id}'")]
    UnknownObjective {
        quest_id: String,
        stage_id: String,
        objective_id: String,
    },
    #[error("quest '{quest_id}' prerequisite '{prerequisite}' is not completed")]
    PrerequisitesNotMet {
        quest_id: String,
        prerequisite: String,
    },
    #[error("quest '{quest_id}' start condition is not satisfied")]
    StartConditionNotMet { quest_id: String },
    #[error("quest tracker exceeded capacity of {MAX_QUEST_TRACKER_ENTRIES} quests")]
    TrackerCapacityExceeded,
    #[error("quest transition requires {actual} snapshot elements")]
    CollectionBudgetExceeded { actual: usize },
    #[error("integer overflow updating objective '{objective_id}' on quest '{quest_id}'")]
    ProgressOverflow {
        quest_id: String,
        objective_id: String,
    },
    #[error("quest evaluation cascade exceeded work budget of {limit} operations")]
    CascadeBudgetExceeded { limit: u32 },
    #[error("quest evaluation exceeded scan budget of {MAX_QUEST_SCAN_OPS} visits")]
    ScanBudgetExceeded,
    #[error("narrative effect sequence exhausted")]
    SequenceOverflow,
    #[error("quest catalog capacity exceeded")]
    CatalogCapacityExceeded,
    #[error("quest catalog '{catalog_id}' changed identity or content without reconciliation")]
    CatalogMismatch { catalog_id: String },
    #[error("quest '{quest_id}' belongs to multiple catalogs")]
    QuestIdConflict { quest_id: String },
    #[error(transparent)]
    Blackboard(#[from] BlackboardError),
}

struct ScanBudget(usize);

impl ScanBudget {
    fn charge(&mut self) -> Result<(), QuestError> {
        self.0 = self
            .0
            .checked_sub(1)
            .ok_or(QuestError::ScanBudgetExceeded)?;
        Ok(())
    }

    fn all<T>(
        &mut self,
        items: &[T],
        mut predicate: impl FnMut(&T) -> bool,
    ) -> Result<bool, QuestError> {
        for item in items {
            self.charge()?;
            if !predicate(item) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn condition(
        &mut self,
        condition: Option<&NarrativeCondition>,
        blackboard: &NarrativeBlackboard,
        default: bool,
    ) -> Result<bool, QuestError> {
        match condition {
            Some(condition) => condition.try_evaluate(blackboard, || self.charge()),
            None => Ok(default),
        }
    }
}

/// Deterministic tracker over quest states keyed by stable `quest_id`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QuestTracker {
    elements: SnapshotElements,
    states: BTreeMap<String, QuestState>,
}

impl QuestTracker {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn from_states(states: BTreeMap<String, QuestState>) -> Result<Self, usize> {
        let elements = SnapshotElements::count(states.values()).admit(0)?;
        Ok(Self { states, elements })
    }

    #[cfg(feature = "runtime")]
    pub(crate) fn elements(&self) -> SnapshotElements {
        self.elements
    }

    fn projected_elements(
        &self,
        id: &str,
        next: &QuestState,
    ) -> Result<SnapshotElements, QuestError> {
        let old = self.states.get(id).map_or(0, SnapshotElements::quest);
        self.elements
            .replace(old, SnapshotElements::quest(next))
            .admit(0)
            .map_err(|actual| QuestError::CollectionBudgetExceeded { actual })
    }

    fn transition(&mut self, id: &str, next: QuestState) -> Result<(), QuestError> {
        self.elements = self.projected_elements(id, &next)?;
        self.states.insert(id.to_owned(), next);
        Ok(())
    }

    fn enter_stage(
        &mut self,
        id: &str,
        stage: &QuestStageDef,
        blackboard: &mut NarrativeBlackboard,
        undo: &mut Vec<(String, Option<crate::NarrativeValue>)>,
        other: usize,
    ) -> Result<(), QuestError> {
        let next = QuestState::Active {
            stage_id: stage.stage_id.clone(),
            progress: initial_stage_progress(stage),
        };
        let elements = self.projected_elements(id, &next)?;
        blackboard.apply_batch_recording_undo(&stage.on_enter, undo)?;
        self.elements = elements
            .admit(other + blackboard.len())
            .map_err(|actual| QuestError::CollectionBudgetExceeded { actual })?;
        self.states.insert(id.to_owned(), next);
        Ok(())
    }

    #[must_use]
    pub fn states(&self) -> &BTreeMap<String, QuestState> {
        &self.states
    }

    #[must_use]
    pub fn state(&self, quest_id: &str) -> &QuestState {
        self.states.get(quest_id).unwrap_or(&QuestState::Inactive)
    }

    #[must_use]
    pub fn is_completed(&self, quest_id: &str) -> bool {
        matches!(self.state(quest_id), QuestState::Completed)
    }

    #[must_use]
    pub fn is_failed(&self, quest_id: &str) -> bool {
        matches!(self.state(quest_id), QuestState::Failed)
    }

    #[must_use]
    pub fn prerequisites_met(&self, quest: &QuestDef) -> bool {
        quest
            .prerequisites
            .iter()
            .all(|prereq| self.is_completed(prereq))
    }

    /// Explicitly starts a quest if it is currently [`QuestState::Inactive`], prerequisites are
    /// [`QuestState::Completed`], and `start_condition` holds.
    ///
    /// Terminal (`Completed`/`Failed`) or already-`Active` quests are ignored idempotently and
    /// return an empty event list.
    pub fn start_quest(
        &mut self,
        catalog: &QuestCatalogAsset,
        quest_id: &str,
        blackboard: &mut NarrativeBlackboard,
    ) -> Result<Vec<QuestEvent>, QuestError> {
        self.start_quest_within(catalog, quest_id, blackboard, 0)
    }

    pub(crate) fn start_quest_within(
        &mut self,
        catalog: &QuestCatalogAsset,
        quest_id: &str,
        blackboard: &mut NarrativeBlackboard,
        other: usize,
    ) -> Result<Vec<QuestEvent>, QuestError> {
        let Some(quest) = catalog.quest(quest_id) else {
            return Err(QuestError::UnknownQuest {
                quest_id: quest_id.to_owned(),
            });
        };
        if !matches!(self.state(quest_id), QuestState::Inactive) {
            return Ok(Vec::new());
        }
        if !self.states.contains_key(quest_id) && self.states.len() >= MAX_QUEST_TRACKER_ENTRIES {
            return Err(QuestError::TrackerCapacityExceeded);
        }
        for prereq in &quest.prerequisites {
            if !self.is_completed(prereq) {
                return Err(QuestError::PrerequisitesNotMet {
                    quest_id: quest_id.to_owned(),
                    prerequisite: prereq.clone(),
                });
            }
        }
        if let Some(cond) = &quest.start_condition
            && !cond.evaluate(blackboard)
        {
            return Err(QuestError::StartConditionNotMet {
                quest_id: quest_id.to_owned(),
            });
        }
        let first = quest.first_stage();
        let mut undo = Vec::new();
        if let Err(error) = self.enter_stage(quest_id, first, blackboard, &mut undo, other) {
            blackboard.rollback_undo(undo);
            return Err(error);
        }
        Ok(vec![QuestEvent::Started {
            quest_id: quest.quest_id.clone(),
            stage_id: first.stage_id.clone(),
        }])
    }

    /// Records an incremental progress delta against an objective on an active quest's current
    /// stage. Clamps progress to `0..=target_count` using checked arithmetic.
    ///
    /// Terminal or inactive quests ignore duplicate progress updates and return `Ok(None)`.
    pub fn record_progress(
        &mut self,
        catalog: &QuestCatalogAsset,
        quest_id: &str,
        objective_id: &str,
        delta: i64,
    ) -> Result<Option<QuestEvent>, QuestError> {
        self.record_progress_within(catalog, quest_id, objective_id, delta, 0)
    }

    pub(crate) fn record_progress_within(
        &mut self,
        catalog: &QuestCatalogAsset,
        quest_id: &str,
        objective_id: &str,
        delta: i64,
        other: usize,
    ) -> Result<Option<QuestEvent>, QuestError> {
        let Some(quest) = catalog.quest(quest_id) else {
            return Err(QuestError::UnknownQuest {
                quest_id: quest_id.to_owned(),
            });
        };
        let Some(QuestState::Active { stage_id, progress }) = self.states.get_mut(quest_id) else {
            return Ok(None);
        };
        let Some(stage) = quest.stage(stage_id) else {
            return Err(QuestError::UnknownStage {
                quest_id: quest.quest_id.clone(),
                stage_id: stage_id.clone(),
            });
        };
        let Some(obj) = stage
            .objectives
            .iter()
            .find(|obj| obj.objective_id == objective_id)
        else {
            return Err(QuestError::UnknownObjective {
                quest_id: quest.quest_id.clone(),
                stage_id: stage.stage_id.clone(),
                objective_id: objective_id.to_owned(),
            });
        };
        let current = *progress.get(objective_id).unwrap_or(&0);
        let raw_next = current
            .checked_add(delta)
            .ok_or_else(|| QuestError::ProgressOverflow {
                quest_id: quest.quest_id.clone(),
                objective_id: objective_id.to_owned(),
            })?;
        let clamped = raw_next.clamp(0, obj.target_count);
        if clamped == current {
            return Ok(None);
        }
        if !progress.contains_key(objective_id) {
            validate_insertion(catalog, stage, progress)?;
            self.elements = self
                .elements
                .replace(0, 1)
                .admit(other)
                .map_err(|actual| QuestError::CollectionBudgetExceeded { actual })?;
        }
        progress.insert(objective_id.to_owned(), clamped);
        Ok(Some(QuestEvent::ObjectiveProgressed {
            quest_id: quest.quest_id.clone(),
            stage_id: stage.stage_id.clone(),
            objective_id: obj.objective_id.clone(),
            progress: clamped,
            target: obj.target_count,
        }))
    }

    /// Deterministically cascades auto-starts, blackboard-linked objective progress, failure
    /// checks (with Failure taking precedence over Completion), stage advancement, and quest
    /// completion using [`DEFAULT_MAX_QUEST_CASCADE_OPS`].
    pub fn evaluate(
        &mut self,
        catalog: &QuestCatalogAsset,
        blackboard: &mut NarrativeBlackboard,
    ) -> Result<Vec<QuestEvent>, QuestError> {
        self.evaluate_with_budget(catalog, blackboard, DEFAULT_MAX_QUEST_CASCADE_OPS)
    }

    /// Same as [`Self::evaluate`] with an explicit transition budget. Scans are independently
    /// bounded by [`MAX_QUEST_SCAN_OPS`], including when no transition fires.
    ///
    /// If the budget is exceeded or a mutation errors mid-cascade, both `self` and `blackboard`
    /// are atomically rolled back to their pre-evaluation state.
    pub fn evaluate_with_budget(
        &mut self,
        catalog: &QuestCatalogAsset,
        blackboard: &mut NarrativeBlackboard,
        max_ops: u32,
    ) -> Result<Vec<QuestEvent>, QuestError> {
        self.evaluate_with_limits(catalog, blackboard, max_ops, 0)
    }

    pub(crate) fn evaluate_with_limits(
        &mut self,
        catalog: &QuestCatalogAsset,
        blackboard: &mut NarrativeBlackboard,
        max_ops: u32,
        other: usize,
    ) -> Result<Vec<QuestEvent>, QuestError> {
        let saved = self.clone();
        let mut undo: Vec<(String, Option<crate::blackboard::NarrativeValue>)> = Vec::new();
        let mut events = Vec::new();
        let mut ops: u32 = 0;
        let mut scans = ScanBudget(MAX_QUEST_SCAN_OPS);

        let consume_op = |ops: &mut u32| -> Result<(), QuestError> {
            if *ops >= max_ops {
                return Err(QuestError::CascadeBudgetExceeded { limit: max_ops });
            }
            *ops += 1;
            Ok(())
        };

        let result: Result<(), QuestError> = (|| {
            loop {
                let mut changed = false;
                for quest in catalog.quests() {
                    scans.charge()?;
                    let current_state = self.state(&quest.quest_id).clone();
                    match current_state {
                        QuestState::Completed | QuestState::Failed => continue,
                        QuestState::Inactive => {
                            if !quest.auto_start {
                                continue;
                            }
                            if !scans.all(&quest.prerequisites, |id| self.is_completed(id))?
                                || !scans.condition(
                                    quest.start_condition.as_ref(),
                                    blackboard,
                                    true,
                                )?
                            {
                                continue;
                            }
                            consume_op(&mut ops)?;
                            if !self.states.contains_key(&quest.quest_id)
                                && self.states.len() >= MAX_QUEST_TRACKER_ENTRIES
                            {
                                return Err(QuestError::TrackerCapacityExceeded);
                            }
                            let first = quest.first_stage();
                            self.enter_stage(&quest.quest_id, first, blackboard, &mut undo, other)?;
                            events.push(QuestEvent::Started {
                                quest_id: quest.quest_id.clone(),
                                stage_id: first.stage_id.clone(),
                            });
                            changed = true;
                        }
                        QuestState::Active {
                            stage_id,
                            mut progress,
                        } => {
                            let Some(stage_idx) = quest.stage_index(&stage_id) else {
                                return Err(QuestError::UnknownStage {
                                    quest_id: quest.quest_id.clone(),
                                    stage_id,
                                });
                            };
                            let stage = &quest.stages[stage_idx];

                            // 1. Sync blackboard-driven objective progress deterministically.
                            let mut progress_updated = false;
                            for obj in &stage.objectives {
                                scans.charge()?;
                                if let Some(key) = &obj.progress_key
                                    && let Some(val) = blackboard.get_int(key)
                                {
                                    let clamped = val.clamp(0, obj.target_count);
                                    let current = *progress.get(&obj.objective_id).unwrap_or(&0);
                                    if clamped != current {
                                        consume_op(&mut ops)?;
                                        if !progress.contains_key(&obj.objective_id) {
                                            validate_insertion(catalog, stage, &progress)?;
                                        }
                                        progress.insert(obj.objective_id.clone(), clamped);
                                        events.push(QuestEvent::ObjectiveProgressed {
                                            quest_id: quest.quest_id.clone(),
                                            stage_id: stage.stage_id.clone(),
                                            objective_id: obj.objective_id.clone(),
                                            progress: clamped,
                                            target: obj.target_count,
                                        });
                                        progress_updated = true;
                                        changed = true;
                                    }
                                }
                            }
                            if progress_updated {
                                self.transition(
                                    &quest.quest_id,
                                    QuestState::Active {
                                        stage_id: stage_id.clone(),
                                        progress: progress.clone(),
                                    },
                                )?;
                            }

                            // 2. Explicit Conflict Precedence: Failure BEFORE Completion.
                            if scans.condition(
                                quest.failure_condition.as_ref(),
                                blackboard,
                                false,
                            )? || scans.condition(
                                stage.failure_condition.as_ref(),
                                blackboard,
                                false,
                            )? {
                                consume_op(&mut ops)?;
                                blackboard.apply_batch_recording_undo(&quest.on_fail, &mut undo)?;
                                self.transition(&quest.quest_id, QuestState::Failed)?;
                                events.push(QuestEvent::Failed {
                                    quest_id: quest.quest_id.clone(),
                                });
                                changed = true;
                                continue;
                            }

                            // 3. Stage completion check.
                            let all_objectives_done = scans.all(&stage.objectives, |obj| {
                                *progress.get(&obj.objective_id).unwrap_or(&0) >= obj.target_count
                            })?;
                            if !all_objectives_done
                                || !scans.condition(
                                    stage.completion_condition.as_ref(),
                                    blackboard,
                                    true,
                                )?
                            {
                                continue;
                            }

                            let is_final_stage = stage_idx + 1 == quest.stages.len();
                            if is_final_stage {
                                if !scans.condition(
                                    quest.completion_condition.as_ref(),
                                    blackboard,
                                    true,
                                )? {
                                    continue;
                                }
                                consume_op(&mut ops)?;
                                blackboard
                                    .apply_batch_recording_undo(&stage.on_complete, &mut undo)?;
                                blackboard
                                    .apply_batch_recording_undo(&quest.on_complete, &mut undo)?;
                                self.transition(&quest.quest_id, QuestState::Completed)?;
                                events.push(QuestEvent::Completed {
                                    quest_id: quest.quest_id.clone(),
                                    reward_commands: quest.reward_commands.clone(),
                                });
                                changed = true;
                            } else {
                                consume_op(&mut ops)?;
                                blackboard
                                    .apply_batch_recording_undo(&stage.on_complete, &mut undo)?;
                                let next_stage = &quest.stages[stage_idx + 1];
                                self.enter_stage(
                                    &quest.quest_id,
                                    next_stage,
                                    blackboard,
                                    &mut undo,
                                    other,
                                )?;
                                events.push(QuestEvent::StageAdvanced {
                                    quest_id: quest.quest_id.clone(),
                                    from_stage_id: stage.stage_id.clone(),
                                    to_stage_id: next_stage.stage_id.clone(),
                                });
                                changed = true;
                            }
                        }
                    }
                }
                if !changed {
                    break;
                }
            }
            self.elements
                .admit(other + blackboard.len())
                .map_err(|actual| QuestError::CollectionBudgetExceeded { actual })?;
            Ok(())
        })();

        if let Err(err) = result {
            *self = saved;
            blackboard.rollback_undo(undo);
            return Err(err);
        }
        Ok(events)
    }
}

// The incoming ID was resolved in this stage. Existing sparse progress must also
// belong to it before either manual or blackboard-driven growth can proceed.
fn validate_insertion(
    catalog: &QuestCatalogAsset,
    stage: &QuestStageDef,
    progress: &BTreeMap<String, i64>,
) -> Result<(), QuestError> {
    if progress.len() >= MAX_STAGE_OBJECTIVES
        || progress
            .keys()
            .any(|id| !stage.objectives.iter().any(|obj| &obj.objective_id == id))
    {
        return Err(QuestError::CatalogMismatch {
            catalog_id: catalog.catalog_id().to_owned(),
        });
    }
    Ok(())
}

pub(crate) fn initial_stage_progress(stage: &QuestStageDef) -> BTreeMap<String, i64> {
    stage
        .objectives
        .iter()
        .map(|obj| (obj.objective_id.clone(), 0))
        .collect()
}
