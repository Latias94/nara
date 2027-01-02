use crate::{
    blackboard::{
        BlackboardError, EmptyContext, NarrativeBlackboard, NarrativeCommand, NarrativeCondition,
        NarrativeContextView, OverlayContextView,
    },
    limits::{
        DEFAULT_MAX_QUEST_CASCADE_OPS, MAX_QUEST_SCAN_OPS, MAX_QUEST_TRACKER_ENTRIES,
        MAX_STAGE_OBJECTIVES, SnapshotElements,
    },
};
use nara_reflect::SchemaValue;
use std::collections::BTreeMap;
use thiserror::Error;

use super::{QuestCatalogAsset, QuestDef, QuestStageDef};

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
        context: &dyn NarrativeContextView,
        default: bool,
    ) -> Result<bool, QuestError> {
        match condition {
            Some(condition) => condition.try_evaluate(context, || self.charge()),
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
        external: &dyn NarrativeContextView,
        undo: &mut Vec<(String, Option<crate::NarrativeValue>)>,
        other: usize,
    ) -> Result<(), QuestError> {
        let next = QuestState::Active {
            stage_id: stage.stage_id.clone(),
            progress: initial_stage_progress(stage),
        };
        let elements = self.projected_elements(id, &next)?;
        blackboard.apply_batch_recording_undo(&stage.on_enter, undo, external)?;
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
        self.start_quest_with_context(catalog, quest_id, blackboard, &EmptyContext)
    }

    /// Consult the host for the start guard and stage mutations.
    pub fn start_quest_with_context(
        &mut self,
        catalog: &QuestCatalogAsset,
        quest_id: &str,
        blackboard: &mut NarrativeBlackboard,
        external: &dyn NarrativeContextView,
    ) -> Result<Vec<QuestEvent>, QuestError> {
        self.start_quest_within(catalog, quest_id, blackboard, external, 0)
    }

    pub(crate) fn start_quest_within(
        &mut self,
        catalog: &QuestCatalogAsset,
        quest_id: &str,
        blackboard: &mut NarrativeBlackboard,
        external: &dyn NarrativeContextView,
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
            && !cond.evaluate(&OverlayContextView::new(blackboard, external))
        {
            return Err(QuestError::StartConditionNotMet {
                quest_id: quest_id.to_owned(),
            });
        }
        let first = quest.first_stage();
        let mut undo = Vec::new();
        if let Err(error) =
            self.enter_stage(quest_id, first, blackboard, external, &mut undo, other)
        {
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
        self.evaluate_with_context(catalog, blackboard, &EmptyContext)
    }

    /// Evaluate guards and objective counters against local state over the host view.
    pub fn evaluate_with_context(
        &mut self,
        catalog: &QuestCatalogAsset,
        blackboard: &mut NarrativeBlackboard,
        external: &dyn NarrativeContextView,
    ) -> Result<Vec<QuestEvent>, QuestError> {
        self.evaluate_with_context_and_budget(
            catalog,
            blackboard,
            external,
            DEFAULT_MAX_QUEST_CASCADE_OPS,
        )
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
        self.evaluate_with_context_and_budget(catalog, blackboard, &EmptyContext, max_ops)
    }

    /// Evaluate with a fallback view and an explicit cascade budget.
    pub fn evaluate_with_context_and_budget(
        &mut self,
        catalog: &QuestCatalogAsset,
        blackboard: &mut NarrativeBlackboard,
        external: &dyn NarrativeContextView,
        max_ops: u32,
    ) -> Result<Vec<QuestEvent>, QuestError> {
        self.evaluate_with_limits(catalog, blackboard, external, max_ops, 0)
    }

    pub(crate) fn evaluate_with_limits(
        &mut self,
        catalog: &QuestCatalogAsset,
        blackboard: &mut NarrativeBlackboard,
        external: &dyn NarrativeContextView,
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
                    let context = &OverlayContextView::new(blackboard, external);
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
                                    context,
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
                            self.enter_stage(
                                &quest.quest_id,
                                first,
                                blackboard,
                                external,
                                &mut undo,
                                other,
                            )?;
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
                                    && let Some(val) = context.get(key).and_then(|v| v.as_int())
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
                            if scans.condition(quest.failure_condition.as_ref(), context, false)?
                                || scans.condition(
                                    stage.failure_condition.as_ref(),
                                    context,
                                    false,
                                )?
                            {
                                consume_op(&mut ops)?;
                                blackboard.apply_batch_recording_undo(
                                    &quest.on_fail,
                                    &mut undo,
                                    external,
                                )?;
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
                                    context,
                                    true,
                                )?
                            {
                                continue;
                            }

                            let is_final_stage = stage_idx + 1 == quest.stages.len();
                            if is_final_stage {
                                if !scans.condition(
                                    quest.completion_condition.as_ref(),
                                    context,
                                    true,
                                )? {
                                    continue;
                                }
                                consume_op(&mut ops)?;
                                blackboard.apply_batch_recording_undo(
                                    &stage.on_complete,
                                    &mut undo,
                                    external,
                                )?;
                                blackboard.apply_batch_recording_undo(
                                    &quest.on_complete,
                                    &mut undo,
                                    external,
                                )?;
                                self.transition(&quest.quest_id, QuestState::Completed)?;
                                events.push(QuestEvent::Completed {
                                    quest_id: quest.quest_id.clone(),
                                    reward_commands: quest.reward_commands.clone(),
                                });
                                changed = true;
                            } else {
                                consume_op(&mut ops)?;
                                blackboard.apply_batch_recording_undo(
                                    &stage.on_complete,
                                    &mut undo,
                                    external,
                                )?;
                                let next_stage = &quest.stages[stage_idx + 1];
                                self.enter_stage(
                                    &quest.quest_id,
                                    next_stage,
                                    blackboard,
                                    external,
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
