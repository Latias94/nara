use crate::{
    blackboard::{NarrativeCommand, NarrativeCondition, NarrativeMutation},
    dialogue::NarrativeArgSource,
    digest::ContentDigest,
    limits::{
        MAX_MUTATIONS_PER_NODE, MAX_NODE_ARGS, MAX_OBJECTIVE_TARGET, MAX_QUEST_PREREQUISITES,
        MAX_QUEST_REWARD_COMMANDS, MAX_QUEST_STAGES, MAX_QUESTS, MAX_STAGE_OBJECTIVES,
        NarrativeValidationError, validate_identifier,
    },
};
use nara_core::wire::WireError;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use thiserror::Error;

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
    /// [`QuestTracker::evaluate`](crate::quest::QuestTracker::evaluate).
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
