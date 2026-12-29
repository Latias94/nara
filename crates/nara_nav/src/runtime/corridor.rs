use super::*;
use hodox::{CorridorMoveOutcome, NavPathStep, PathCorridor, SurfaceVisit};

/// Vec::clone discards spare capacity. Restore headroom on checkpoint forks too.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct LiveCorridor(PathCorridor);
impl LiveCorridor {
    fn reserve(&mut self, extra: usize) {
        self.0
            .reserve_for(self.len() + extra, self.tile_keys().count() + extra);
    }
    #[cfg(feature = "rollback")]
    pub(crate) fn restore<V: SurfacePoint>(
        state: &hodox::CorridorState,
        view: &hodox::NavView<V>,
        filter: hodox::filter::NavQueryFilter,
    ) -> Option<Self> {
        let mut route = Self::default();
        route.reserve(state.visits.len() + 8);
        (route.rebind_into(state, view, filter) == hodox::CorridorStatus::Valid).then_some(route)
    }
}
impl From<PathCorridor> for LiveCorridor {
    fn from(path: PathCorridor) -> Self {
        let mut route = Self(path);
        if !route.is_empty() {
            route.reserve(8);
        }
        route
    }
}
impl Clone for LiveCorridor {
    fn clone(&self) -> Self {
        Self::from(self.0.clone())
    }
}
impl std::ops::Deref for LiveCorridor {
    type Target = PathCorridor;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl std::ops::DerefMut for LiveCorridor {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl<V: SurfacePoint> Runtime<V> {
    // Movement is already constrained. Consume the exact crossings, never infer
    // a route from a nearest face at the end of a step.
    pub(crate) fn move_corridor(
        &self,
        corridor: &mut LiveCorridor,
        location: SurfaceLocation<V>,
        visits: &[SurfaceVisit],
        lookahead: Option<V>,
        steps: &mut Vec<NavPathStep<V>>,
        filter: &NavQueryFilter,
    ) -> Result<Option<(Planned<V>, bool)>, CorridorMoveOutcome> {
        use CorridorMoveOutcome::*;
        let view = self.world.view();
        let f = self.filter(filter);
        let mut outcome = corridor.move_position(location, visits, &view, f);
        if outcome == ScratchTooSmall {
            corridor.reserve(visits.len());
            outcome = corridor.move_position(location, visits, &view, f);
        }
        match outcome {
            Valid if visits.len() == 1 => return Ok(None),
            Valid | Spliced | CostChanged => (),
            Blocked | Invalidated | ScratchTooSmall => return Err(outcome),
        }
        let query = view.query();
        let budget = QueryBudget(u32::MAX);
        let changed = Workspace::run(V::HAS_ELEVATION, |scratch, n| {
            steps.clear();
            steps.reserve(n);
            // On ordinary portal crossings, compare just the first live
            // corner. Leave the cursor to consume a reached waypoint.
            if outcome == Valid
                && let Some(target) = lookahead
            {
                if (target.xyz() - location.point.xyz()).length()
                    <= crate::traversal::WAYPOINT_TOLERANCE
                {
                    return Ok(false);
                }
                let status = query.pull_funnel_from(location, corridor, 2, budget, scratch, steps);
                if status != SearchOutcome::Complete {
                    return Err(status);
                }
                if matches!(steps.get(1),Some(NavPathStep::Surface(p)) if p.xyz()==target.xyz()) {
                    return Ok(false);
                }
            }
            // Live lookahead ends at the first off-mesh action. A full pull
            // uses the start just committed by move_position and retains all
            // later actions, their landing markers and the original goal.
            let status = if corridor.next_link().is_some() {
                query.pull_funnel(corridor, budget, scratch, steps)
            } else {
                query.pull_funnel_from(location, corridor, usize::MAX, budget, scratch, steps)
            };
            if status == SearchOutcome::Complete {
                Ok(true)
            } else {
                Err(status)
            }
        })
        .map_err(|error| match error {
            SearchOutcome::ScratchTooSmall => ScratchTooSmall,
            _ => Invalidated,
        })?;
        if !changed {
            return Ok(None);
        }
        // Reverse splices can put a corner behind an avoiding agent. Keep its
        // forward target when it is still visible on this flat walking leg.
        if let Some(target) = lookahead
            && outcome != CostChanged
        {
            let index = steps
                .iter()
                .map_while(|step| match step {
                    NavPathStep::Surface(p) if p.xyz().y == target.xyz().y => Some(p),
                    _ => None,
                })
                .position(|p| (p.xyz() - target.xyz()).length() < 1e-7);
            if let Some(i) = index.filter(|&i| i > 1) {
                let ray = query.nav_raycast_from(location, target, f);
                if ray.outcome == hodox::NavRaycastOutcome::Clear
                    && (ray.position.xyz() - target.xyz()).length() < 1e-7
                {
                    steps.drain(1..i);
                }
            }
        }
        let path = PathOutput {
            steps: std::mem::take(steps),
            corridor: std::mem::take(&mut corridor.0),
            cost: 0.,
        };
        Ok(Some((
            Planned {
                path,
                #[cfg(feature = "rollback")]
                recipe: self.recipe(filter),
            },
            outcome == CostChanged,
        )))
    }
}

/// Predicted controller velocities are not evidence that the controller moved.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum ApplyStep {
    Commit,
    Predict,
    Observe,
}

macro_rules! agent_motion {
    ($query:ty, $point:ident, $narrow:ident) => {
        /// Remaining logical faces, starting with the live face.
        pub fn corridor_surfaces(&self) -> impl Iterator<Item = hodox::identity::SurfaceKey> + '_ {
            self.path.iter().flat_map(|path| path.corridor.surfaces())
        }
        pub(super) fn surface_step(
            &mut self,
            nav: &$query,
            from: $point,
            end: $point,
            filter: &crate::NavQueryFilter,
            apply: crate::runtime::ApplyStep,
        ) -> Option<($point, bool)> {
            use crate::runtime::ApplyStep;
            let mut reached = self.current_face;
            let result = nav.constrain_step(
                from,
                end,
                filter,
                &mut reached,
                |point, location, visits| {
                    if apply == ApplyStep::Predict
                        || (apply == ApplyStep::Observe && point.$narrow() != end.$narrow())
                    {
                        return;
                    }
                    self.current_face = Some(location.key);
                    let lookahead = self.next_waypoint().map(|p| nav.source_point(p));
                    let Some(path) = self.path.as_mut() else {
                        return;
                    };
                    // A carve can retessellate a distant part of the same tile.
                    // The planner has checked the retained segments in that case,
                    // but their old face IDs cannot describe the new triangles.
                    if nav.retained_after_carve(path) {
                        return;
                    }
                    thread_local! {
                        static STEPS: std::cell::RefCell<Vec<hodox::NavPathStep<hodox::verim::$point>>> = const { std::cell::RefCell::new(Vec::new()) };
                    }
                    let update = STEPS.with_borrow_mut(|steps| {
                        nav.runtime.move_corridor(&mut path.corridor, location, visits, lookahead, steps, filter)
                    });
                    match update {
                        Ok(None) => {
                            if path.sequence != nav.runtime.history.seq {
                                path.sequence = nav.runtime.history.seq;
                                #[cfg(feature = "rollback")]
                                {
                                    path.recipe = Some(nav.runtime.recipe(filter));
                                }
                            }
                        }
                        Ok(Some((output, repriced))) => {
                            self.path = nav.live_path(output);
                            self.next = usize::from(self.path.is_some());
                            if self.path.is_none() || (repriced && self.auto_repath) {
                                self.request_repath();
                            }
                        }
                        // Explicit routes may wait at a closed launch until it reopens.
                        Err(hodox::CorridorMoveOutcome::Blocked)
                            if self.target.is_none() && path.corridor.next_link().is_some() => (),
                        Err(_) => self.failed_step(),
                    }
                },
            );
            if result.is_none() && apply == ApplyStep::Commit {
                self.failed_step();
            }
            result
        }
        fn failed_step(&mut self) {
            self.outcome = self.outcome.invalidate();
            if self.target.is_some() {
                self.path = None;
                self.current_face = None;
                if self.auto_repath {
                    self.request_repath();
                }
            }
        }
    };
}
pub(crate) use agent_motion;
