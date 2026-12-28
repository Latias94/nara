use std::collections::HashMap;

use nara_ecs::{Entity, Res, ResMut};

use crate::NavAreaMask;

/// Algebraic outcome state for an agent's active route.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum PathOutcome {
    #[default]
    Complete,
    Partial,
    Invalidated {
        was_partial: bool,
    },
    Unreachable,
}

impl PathOutcome {
    #[inline]
    pub(crate) const fn is_partial(self) -> bool {
        matches!(
            self,
            Self::Partial | Self::Invalidated { was_partial: true }
        )
    }

    #[inline]
    pub(crate) const fn is_invalidated(self) -> bool {
        matches!(self, Self::Invalidated { .. })
    }

    #[inline]
    pub(crate) const fn invalidate(self) -> Self {
        Self::Invalidated {
            was_partial: self.is_partial(),
        }
    }

    #[inline]
    pub(crate) const fn clear_invalidation(self) -> Self {
        match self {
            Self::Invalidated { was_partial: true } => Self::Partial,
            Self::Invalidated { was_partial: false } => Self::Complete,
            other => other,
        }
    }

    #[cfg(feature = "3d")]
    #[inline]
    pub(crate) const fn is_unreachable(self) -> bool {
        matches!(self, Self::Unreachable)
    }

    #[cfg(feature = "rollback")]
    #[inline]
    pub(crate) const fn digest_tag(self) -> u8 {
        match self {
            Self::Complete => 0,
            Self::Partial => 1,
            Self::Invalidated { was_partial: false } => 2,
            Self::Invalidated { was_partial: true } => 3,
            Self::Unreachable => 4,
        }
    }
}

/// Maximum path searches per fixed tick, independently for each navigation dimension.
/// Changes take effect on the next tick. Zero still admits one search to ensure progress.
#[derive(Debug, Clone, Copy, PartialEq, Eq, nara_ecs::Resource)]
pub struct NavRepathConfig {
    pub searches_per_tick: usize,
}

impl NavRepathConfig {
    #[must_use]
    pub fn new(searches_per_tick: usize) -> Self {
        Self {
            searches_per_tick: searches_per_tick.max(1),
        }
    }
}

impl Default for NavRepathConfig {
    fn default() -> Self {
        Self::new(32)
    }
}

// The first planner to run snapshots the policy for both dimensions. Each
// steering state still owns its queue and counts admissions independently.
#[derive(Default, nara_ecs::Resource)]
pub(crate) struct RepathLatch(Option<(u64, NavRepathConfig)>);

pub(crate) type RepathInputs<'w> = (Option<Res<'w, NavRepathConfig>>, ResMut<'w, RepathLatch>);

impl RepathLatch {
    pub(crate) fn at(&mut self, tick: u64, config: Option<&NavRepathConfig>) -> NavRepathConfig {
        if let Some((latched_tick, policy)) = self.0
            && latched_tick == tick
        {
            return policy;
        }
        let policy = config.copied().unwrap_or_default();
        self.0 = Some((tick, policy));
        policy
    }
}

/// Independent of a particular search result. Retain the entry until it is reached,
/// including across deferred searches and repeated changes to the route home.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Retreat<P> {
    pub anchor: P,
    pub last_position: P,
}

impl<P: Copy + PartialEq> Retreat<P> {
    // An external controller can move a stranded agent back onto navigable ground.
    // Never choose the far bank simply because the stationary pose is within snap range.
    pub(crate) fn search_start(
        retreat: &mut Option<Self>,
        position: P,
        can_project: impl Fn(P) -> bool,
    ) -> P {
        let Some(state) = *retreat else {
            return position;
        };
        if state.last_position != position && !can_project(state.anchor) && can_project(position) {
            *retreat = None;
            position
        } else {
            state.anchor
        }
    }
}

/// One entry per active destination owner. A changed goal never resets its queue age.
/// Older deferrals lead, then first searches, then least recently served. With N continuously
/// eligible agents, even a repeat request is served within ceil(N / searches_per_tick) ticks.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Priority {
    Deferred(u64, usize),
    Initial,
    Serviced(u64, usize),
}

#[derive(Clone, Default, PartialEq)]
pub(crate) struct RepathBudget {
    pub(crate) tick: Option<u64>,
    pub(crate) config: NavRepathConfig,
    pub(crate) attempts: usize,
    pub(crate) history: HashMap<Entity, Priority>,
}

impl RepathBudget {
    pub(crate) fn begin_tick(&mut self, tick: u64, config: NavRepathConfig) {
        if self.tick != Some(tick) {
            self.tick = Some(tick);
            self.config = NavRepathConfig::new(config.searches_per_tick);
            self.attempts = 0;
        }
    }

    pub(crate) fn queue<K: Ord>(
        &self,
        queue: &mut Vec<(Priority, K)>,
        agents: impl Iterator<Item = (Entity, K)>,
    ) {
        queue.clear();
        queue.extend(agents.map(|(entity, key)| (self.priority(entity), key)));
        queue.sort_unstable();
    }

    pub(crate) fn retain(&mut self, mut active: impl FnMut(Entity) -> bool) {
        self.history.retain(|&entity, _| active(entity));
    }

    pub(crate) fn priority(&self, entity: Entity) -> Priority {
        self.history
            .get(&entity)
            .copied()
            .unwrap_or(Priority::Initial)
    }

    pub(crate) fn request(&mut self, entity: Entity) -> RepathRequest<'_> {
        RepathRequest {
            budget: self,
            entity,
        }
    }
}

pub(crate) struct RepathRequest<'a> {
    budget: &'a mut RepathBudget,
    entity: Entity,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RepathReason {
    ExplicitGoal,
    PolicyChange,
    SurfaceUpdate,
    InvalidPath,
    BudgetDeferred,
    WaitingForSurface,
}

/// A request's user policy follows it across standalone and streamed surfaces.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct RepathPolicy {
    pub area_mask: NavAreaMask,
    pub max_snap_distance: f32,
    pub auto_repath: bool,
}

impl RepathPolicy {
    // Explicit requests clear the stamp, so their endpoints must also be checked afresh.
    pub(crate) fn requires_snap_check(self, previous: Option<Self>) -> bool {
        previous.is_none_or(|old| {
            self.max_snap_distance < old.max_snap_distance || !self.max_snap_distance.is_finite()
        })
    }

    #[cfg(feature = "rollback")]
    pub(crate) fn write_digest(
        self,
        digest: &mut nara_input::replay::CanonicalDigest,
    ) -> crate::rollback::DigestResult {
        digest.push_u64(self.area_mask.0);
        digest.push_f32(self.max_snap_distance)?;
        digest.push_bool(self.auto_repath);
        Ok(())
    }
}

/// Surface changes are backend-local (e.g. only watched tiles or relevant carves).
/// Explicit requests, policy edits and work already admitted survive disabled auto repair.
pub(crate) struct Invalidation {
    pub previous: Option<RepathPolicy>,
    pub surface_changed: bool,
    pub invalid: bool,
    pub waiting: bool,
}

pub(crate) struct RouteState<P> {
    pub position: P,
    pub crossing: Option<P>,
    pub invalid: bool,
    pub can_keep: bool,
    pub outcome: PathOutcome,
}

pub(crate) enum Transition<T> {
    PreserveCrossing,
    Deferred,
    Keep,
    Clear(PathOutcome),
    Replace(T, PathOutcome),
    Wait(PathOutcome),
    Retry,
}

impl<T> Transition<T> {
    // Standalone plans keep their old stamp while a crossing or deferred
    // request is pending. Tiled plans also record an explicit search watch.
    pub(crate) fn standalone(
        self,
        invalid: bool,
        has_path: bool,
        replace: impl FnOnce(Option<T>, PathOutcome),
    ) -> Option<bool> {
        match self {
            Self::PreserveCrossing => return None,
            Self::Retry if !invalid && has_path => return Some(true),
            Self::Deferred | Self::Retry => {
                if invalid || matches!(self, Self::Retry) {
                    replace(None, PathOutcome::Complete);
                }
                return None;
            }
            Self::Keep => (),
            Self::Wait(outcome) => {
                replace(None, outcome);
                return Some(true);
            }
            Self::Clear(outcome) => replace(None, outcome),
            Self::Replace(path, outcome) => replace(Some(path), outcome),
        }
        Some(false)
    }
}

impl<P: Copy + PartialEq> RouteState<P> {
    pub(crate) fn transition<T>(
        self,
        request: &mut RepathRequest<'_>,
        replan: bool,
        retreat: &mut Option<Retreat<P>>,
        project: impl Fn(P) -> bool,
        search: impl FnOnce(P) -> crate::runtime::Search<(T, bool)>,
    ) -> Transition<T> {
        use Transition::*;
        if let Some(anchor) = self.crossing {
            if self.invalid {
                // Keep the near bank even when this tick cannot admit the search.
                *retreat = Some(Retreat {
                    anchor,
                    last_position: self.position,
                });
            } else if replan {
                return PreserveCrossing;
            }
        }
        if !replan {
            return if self.invalid {
                Clear(self.outcome.invalidate())
            } else {
                Keep
            };
        }
        if !request.take() {
            return Deferred;
        }
        let start = Retreat::search_start(retreat, self.position, &project);
        let keep = !self.invalid && self.can_keep;
        match search(start) {
            Ok((_, true)) if keep && !self.outcome.is_partial() => Keep,
            Ok((path, partial)) => Replace(
                path,
                if partial {
                    PathOutcome::Partial
                } else {
                    PathOutcome::Complete
                },
            ),
            Err(e) if !project(start) => Wait(if e == hodox::SearchOutcome::Unreachable {
                PathOutcome::Unreachable
            } else {
                PathOutcome::Complete
            }),
            Err(hodox::SearchOutcome::Unreachable) if keep => Keep,
            Err(hodox::SearchOutcome::Unreachable) => Clear(PathOutcome::Unreachable),
            Err(_) => Retry,
        }
    }
}

impl RepathRequest<'_> {
    pub(crate) fn reason(
        &self,
        policy: RepathPolicy,
        change: Invalidation,
    ) -> Option<RepathReason> {
        use RepathReason::*;
        if matches!(self.budget.priority(self.entity), Priority::Deferred(..)) {
            return Some(BudgetDeferred);
        }
        let Some(previous) = change.previous else {
            return Some(ExplicitGoal);
        };
        // Treat signed zero as one distance and avoid retrying an unchanged NaN payload.
        let snap_changed = previous.max_snap_distance != policy.max_snap_distance
            && previous.max_snap_distance.to_bits() != policy.max_snap_distance.to_bits();
        if previous.area_mask != policy.area_mask || snap_changed {
            Some(PolicyChange)
        } else if change.waiting {
            Some(WaitingForSurface)
        } else if !policy.auto_repath {
            None
        } else if change.invalid {
            Some(InvalidPath)
        } else if change.surface_changed || !previous.auto_repath {
            Some(SurfaceUpdate)
        } else {
            None
        }
    }

    /// Admit the entire search, including its start projection, in fair queue order.
    pub(crate) fn take(&mut self) -> bool {
        let tick = self.budget.tick.expect("fixed tick initialized");
        // Keep the within-tick order when a full batch rejoins the queue together.
        let order = self.budget.attempts;
        self.budget.attempts += 1;
        if order >= self.budget.config.searches_per_tick {
            let priority = self
                .budget
                .history
                .entry(self.entity)
                .or_insert(Priority::Initial);
            if !matches!(priority, Priority::Deferred(..)) {
                *priority = Priority::Deferred(tick, order);
            }
            return false;
        }
        self.budget
            .history
            .insert(self.entity, Priority::Serviced(tick, order));
        true
    }
}

#[cfg(test)]
mod outcome_tests {
    use super::*;

    #[test]
    fn incomplete_search_evidence_defers_instead_of_clearing_as_unreachable() {
        use hodox::SearchOutcome::*;
        for evidence in [
            Unknown,
            BudgetExhausted,
            ScratchTooSmall,
            Invalidated,
            Unreachable,
        ] {
            let mut budget = RepathBudget::default();
            budget.begin_tick(1, Default::default());
            let state = RouteState {
                position: (),
                crossing: None,
                invalid: false,
                can_keep: false,
                outcome: PathOutcome::Complete,
            };
            let search: crate::runtime::Search<((), bool)> = Err(evidence);
            let action = state.transition(
                &mut budget.request(Entity::PLACEHOLDER),
                true,
                &mut None,
                |_| true,
                |_| search,
            );
            let public = crate::NavReachability::from_search(search);
            if evidence == Unreachable {
                assert!(matches!(
                    action,
                    Transition::Clear(PathOutcome::Unreachable)
                ));
                assert_eq!(public, crate::NavReachability::Unreachable);
            } else {
                assert!(matches!(action, Transition::Retry));
                assert_eq!(public, crate::NavReachability::Unknown);
            }
        }
    }

    #[test]
    fn partial_survives_temporary_invalidation_and_restores_cleanly() {
        let partial = PathOutcome::Partial;
        let invalidated = partial.invalidate();
        assert!(invalidated.is_invalidated());
        assert!(invalidated.is_partial());
        assert_eq!(invalidated.clear_invalidation(), PathOutcome::Partial);

        let complete = PathOutcome::Complete;
        let invalidated_complete = complete.invalidate();
        assert!(invalidated_complete.is_invalidated());
        assert!(!invalidated_complete.is_partial());
        assert_eq!(
            invalidated_complete.clear_invalidation(),
            PathOutcome::Complete
        );
    }
}
