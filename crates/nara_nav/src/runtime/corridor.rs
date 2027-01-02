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
    // A cut retires the logical faces even when every remaining segment is clear.
    // Bind the same destination and directed actions to the new triangulation.
    pub(crate) fn refresh_cut(
        &self,
        corridor: &LiveCorridor,
        sequence: u64,
        start: SurfaceLocation<V>,
        filter: &NavQueryFilter,
    ) -> Option<Planned<V>> {
        if !self.history.only_carves_since(sequence) {
            return None;
        }
        let layer = |key: hodox::identity::SurfaceKey| (key.island, key.incarnation, key.sheet);
        if layer(start.key) != layer(corridor.first_surface()?) {
            return None;
        }
        let last = corridor.last_surface()?;
        let pose = self.world.view().island(last.island)?.pose;
        let goal = pose.local_to_world(V::from_xyz(corridor.local_goal()));
        let end = self.nearest(goal, 1e-6, filter)?;
        if layer(end.key) != layer(last) {
            return None;
        }
        let (output, _) = self.plan(start, goal, Some(end), filter, false).ok()?;
        let direction = |c: hodox::identity::LinkCrossingKey| (c.link, c.reverse);
        output
            .path
            .corridor
            .link_crossings()
            .map(direction)
            .eq(corridor.link_crossings().map(direction))
            .then_some(output)
    }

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

pub(crate) struct SurfaceStepResult<P> {
    pub point: P,
    #[cfg_attr(not(feature = "2d"), expect(dead_code))]
    pub blocked: bool,
    pub replaced: bool,
}

macro_rules! agent_motion {
    ($query:ty, $point:ident, $narrow:ident) => {
        /// Remaining logical faces, starting with the live face.
        pub fn corridor_surfaces(&self) -> impl Iterator<Item = hodox::identity::SurfaceKey> + '_ {
            self.path.iter()
                .filter(|_| !self.outcome.is_invalidated())
                .flat_map(|path| path.corridor.surfaces())
        }
        // Refresh before issuing an ECS steering intent, including stationary agents
        // that will never reach the displacement callback this tick.
        fn refresh_retained(&mut self, nav: &$query, position: $point, filter: &crate::NavQueryFilter) {
            if self.resumed.is_some() || self.committed_progress.is_some() || self.retreat.is_some() {
                return;
            }
            let Some(path) = &self.path else { return };
            if path.sequence == nav.runtime.history.seq
                || path.corridor.revalidate(&nav.view(), nav.runtime.filter(filter))
                    != hodox::CorridorStatus::TopologyChanged
            {
                return;
            }
            let start = if self.next == 0 {
                path.waypoint(0).unwrap_or(position)
            } else {
                position
            };
            let output = nav.runtime.nearest(nav.source_point(start), 1e-6, filter)
                .and_then(|location| nav.runtime.refresh_cut(&path.corridor, path.sequence, location, filter));
            self.path = output.and_then(|output| nav.live_path(output));
            self.current_face = self.path.as_ref().and_then(|path| path.corridor.current_surface());
            self.next = usize::from(self.next > 0 && self.path.is_some());
            if self.path.is_none() { self.failed_step(); }
        }
        pub(super) fn surface_step(
            &mut self,
            nav: &$query,
            from: $point,
            end: $point,
            filter: &crate::NavQueryFilter,
            apply: crate::runtime::ApplyStep,
        ) -> Option<crate::runtime::SurfaceStepResult<$point>> {
            let mut replaced = false;
            use crate::runtime::ApplyStep;
            let mut apply_visit = |agent: &mut Self,
                                   location: hodox::SurfaceLocation<hodox::verim::$point>,
                                   visits: &[hodox::SurfaceVisit],
                                   walk_filter: &crate::NavQueryFilter| {
                if !agent.has_path() {
                    agent.current_face = Some(location.key);
                    return;
                }
                let lookahead = agent.next_waypoint().map(|p| nav.source_point(p));
                let Some(path) = agent.path.as_mut() else {
                    agent.current_face = Some(location.key);
                    return;
                };
                if path.sequence != nav.runtime.history.seq
                    && path.corridor.revalidate(&nav.view(), nav.runtime.filter(filter))
                        == hodox::CorridorStatus::TopologyChanged
                {
                    agent.current_face = Some(location.key);
                    replaced = true;
                    agent.path = nav.runtime
                        .refresh_cut(&path.corridor, path.sequence, location, filter)
                        .and_then(|output| nav.live_path(output));
                    agent.next = usize::from(agent.path.is_some());
                    if agent.path.is_none() {
                        agent.current_face = None;
                        agent.failed_step();
                    }
                    return;
                }
                thread_local! {
                    static STEPS: std::cell::RefCell<Vec<hodox::NavPathStep<hodox::verim::$point>>> = const { std::cell::RefCell::new(Vec::new()) };
                }
                let departed = walk_filter.area_mask != filter.area_mask;
                let mut candidate = departed.then(|| path.corridor.clone());
                let corridor = candidate.as_mut().unwrap_or(&mut path.corridor);
                let update = STEPS.with_borrow_mut(|steps| {
                    nav.runtime.move_corridor(corridor, location, visits, lookahead, steps, walk_filter)
                });
                match update {
                    Ok(None) => {
                        if departed
                            && corridor.revalidate(&nav.view(), nav.runtime.filter(filter))
                                == hodox::CorridorStatus::Blocked
                        {
                            agent.failed_step();
                            return;
                        }
                        if let Some(updated) = candidate {
                            path.corridor = updated;
                        }
                        agent.current_face = Some(location.key);
                        if path.sequence != nav.runtime.history.seq || departed {
                            path.sequence = nav.runtime.history.seq;
                            #[cfg(feature = "rollback")]
                            {
                                path.recipe = Some(nav.runtime.recipe(filter));
                            }
                        }
                    }
                    Ok(Some((output, repriced))) => {
                        if departed
                            && output.path.corridor.revalidate(&nav.view(), nav.runtime.filter(filter))
                                == hodox::CorridorStatus::Blocked
                        {
                            agent.failed_step();
                            return;
                        }
                        #[cfg(feature = "rollback")]
                        let mut output = output;
                        #[cfg(feature = "rollback")]
                        if departed {
                            output.recipe = nav.runtime.recipe(filter);
                        }
                        agent.current_face = Some(location.key);
                        replaced = true;
                        agent.path = nav.live_path(output);
                        agent.next = usize::from(agent.path.is_some());
                        if agent.path.is_none() || (repriced && agent.auto_repath) {
                            agent.request_repath();
                        }
                    }
                    // Explicit routes may wait at a closed launch until it reopens.
                    Err(hodox::CorridorMoveOutcome::Blocked)
                        if agent.target.is_none() && path.corridor.next_link().is_some() =>
                    {
                        agent.current_face = Some(location.key);
                    }
                    Err(_) => {
                        if !departed {
                            agent.current_face = Some(location.key);
                        }
                        agent.failed_step();
                    }
                }
            };
            let mut reached = self.current_face;
            let mut observed = false;
            let mut result = nav.constrain_step(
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
                    observed = true;
                    apply_visit(self, location, visits, filter);
                },
            );
            // An external edit can cross a portal just before the filter closes
            // the departure area. Only retry with all areas open when the start
            // itself is rejected by the live filter and the landing is admitted.
            if apply == ApplyStep::Observe
                && !observed
                && result.is_none()
                && filter.area_mask != crate::NavAreaMask::ALL
            {
                let mut departure = filter.clone();
                departure.area_mask = crate::NavAreaMask::ALL;
                let mut retry = self.current_face;
                let live = nav.runtime.filter(filter);
                if let Some(step) = nav.constrain_step(
                    from,
                    end,
                    &departure,
                    &mut retry,
                    |point, location, visits| {
                        if point.$narrow() == end.$narrow()
                            && nav.view().query().validate_location(location, live).is_some()
                        {
                            observed = true;
                            apply_visit(self, location, visits, &departure);
                        }
                    },
                ) && observed
                {
                    result = Some(step);
                }
            }
            if result.is_none() && apply == ApplyStep::Commit {
                self.failed_step();
            }
            result.map(|(point, blocked)| crate::runtime::SurfaceStepResult { point, blocked, replaced })
        }
        pub(super) fn failed_step(&mut self) {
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
