use std::sync::Arc;

use glam::DVec2;
use nara_core::Vec2;
use nara_ecs::{Component, SystemSet};
use nara_scene::spatial::Transform;

use crate::{
    MotionMode, NavAreaMask, NavMesh2dQuery, NavPath2d, NavPathStatus, NavQueryFilter, nonnegative,
    repath::{Invalidation, RepathPolicy, RepathRequest, Retreat},
    velocity_step,
};

#[cfg(feature = "rollback")]
mod rollback;
mod simulation;
pub use simulation::NavSteeringState2d;
pub(crate) use simulation::{pose_query_builder, update};

/// Runs planning and motion in [`nara_app::FixedSimSet::NavPlan`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, SystemSet)]
pub struct Nav2dUpdateSet;

mod obstacle;
pub use obstacle::{NavObstacle2d, NavObstacleShape2d, NavPolygon2d};

/// A manual waypoint cursor or an autonomous world-space XY agent.
/// Length defaults are sized for games using one scene unit per pixel.
#[derive(Clone, Debug, Component)]
#[cfg_attr(feature = "rollback", derive(PartialEq))]
#[require(Transform)]
pub struct NavAgent2d {
    pub speed: f32,
    /// Speed change in scene units per second squared. Zero allows an immediate speed change.
    pub acceleration: f32,
    /// Distance to the final waypoint at which the agent reports arrival.
    pub arrival_distance: f32,
    pub radius: f32,
    pub area_mask: NavAreaMask,
    pub max_snap_distance: f32,
    /// Explicit destinations, repath requests and changes to area mask or snap distance
    /// always request a search. Disable this to stop on invalidation without automatic repair.
    pub auto_repath: bool,
    pub motion_mode: MotionMode,
    pub enabled: bool,
    pub neighbor_distance: f32,
    pub time_horizon: f32,
    pub avoidance_priority: u8,
    /// Group bits visible to other steering agents.
    pub avoidance_layers: u32,
    /// Groups this agent avoids. Passive obstacles always apply.
    pub avoidance_mask: u32,
    current_face: Option<hodox::identity::SurfaceKey>,
    path: Option<NavPath2d>,
    // Set only by a committed step, a confirmed external pose or a saved crossing.
    committed_progress: Option<f32>,
    resumed: Option<Box<crate::traversal::Resumed<Vec2, DVec2>>>,
    next: usize,
    target: Option<Vec2>,
    plan: Option<Plan>,
    outcome: crate::repath::PathOutcome,
    retreat: Option<Retreat<Vec2>>,
    velocity: Vec2,
    desired_velocity: Vec2,
    motion_remainder: Option<(Vec2, DVec2)>,
}

#[derive(Clone, Debug)]
#[cfg_attr(feature = "rollback", derive(PartialEq))]
struct Plan {
    generation: Arc<()>,
    publication: Arc<()>,
    carve_revision: Arc<()>,
    filter_revision: Arc<()>,
    effective_mask: NavAreaMask,
    policy: RepathPolicy,
    waiting_for_surface: bool,
    blocked_direct: Option<Vec2>,
}

#[derive(Clone, Copy)]
struct Travel {
    preferred: DVec2,
    desired: DVec2,
    distance: f64,
    approach: bool,
    crossing: bool,
}

crate::traversal::traversal!(
    NavAgent2d,
    Vec2,
    DVec2,
    as_dvec2,
    as_vec2,
    ActiveOffMeshLink2d,
    NavMesh2dQuery,
    crate::NavMesh2dQuery
);

impl Default for NavAgent2d {
    fn default() -> Self {
        Self {
            speed: 120.0,
            acceleration: 480.0,
            arrival_distance: 0.5,
            radius: 12.0,
            area_mask: NavAreaMask::ALL,
            max_snap_distance: 16.0,
            auto_repath: true,
            motion_mode: MotionMode::default(),
            enabled: true,
            neighbor_distance: 96.0,
            time_horizon: 2.0,
            avoidance_priority: 50,
            avoidance_layers: 1,
            avoidance_mask: u32::MAX,
            current_face: None,
            path: None,
            committed_progress: None,
            resumed: None,
            next: 0,
            target: None,
            plan: None,
            outcome: crate::repath::PathOutcome::Complete,
            retreat: None,
            velocity: Vec2::ZERO,
            desired_velocity: Vec2::ZERO,
            motion_remainder: None,
        }
    }
}

impl NavAgent2d {
    crate::runtime::agent_motion!(crate::NavMesh2dQuery, DVec2, as_vec2);
    pub(crate) fn translate_origin(&mut self, delta: Vec2) {
        if let Some((applied, remainder)) = &mut self.motion_remainder {
            let precise = applied.as_dvec2() + *remainder + delta.as_dvec2();
            *applied += delta;
            *remainder = precise - applied.as_dvec2();
        }
        if let Some(active) = &mut self.resumed {
            if let Some(pose) = &mut active.external_pose {
                *pose += delta.as_dvec2();
            }
            active.launch += delta.as_dvec2();
            active.start += delta.as_dvec2();
            active.end += delta.as_dvec2();
            active.link.start = active.start.as_vec2();
            active.link.end = active.end.as_vec2();
        }
        if let Some(target) = &mut self.target {
            *target += delta;
        }
        if let Some(retreat) = &mut self.retreat {
            retreat.anchor += delta;
            retreat.last_position += delta;
        }
        if let Some(path) = &mut self.path {
            path.translate_origin(delta);
        }
        if let Some(plan) = &mut self.plan
            && let Some(blocked) = &mut plan.blocked_direct
        {
            *blocked += delta;
        }
    }

    #[must_use]
    pub fn autonomous(target: Vec2) -> Self {
        let mut agent = Self::default().with_motion_mode(MotionMode::Transform);
        agent.set_destination(target);
        agent
    }

    /// Requests a world-space destination without changing [`Self::motion_mode`].
    /// A nonfinite destination stops the agent.
    pub fn set_destination(&mut self, target: Vec2) {
        if !target.is_finite() {
            self.stop();
            return;
        }
        if self.target != Some(target) {
            self.target = Some(target);
            self.retarget_route(target.as_dvec2());
        }
    }

    /// Requests a fresh route to the current destination on a subsequent fixed tick.
    pub fn request_repath(&mut self) {
        if self.target.is_some() {
            self.plan = None;
            if !self.has_path() {
                self.reset_route();
            }
        }
    }

    /// Clears the destination, path, and published velocity.
    pub fn stop(&mut self) {
        self.target = None;
        self.retreat = None;
        self.motion_remainder = None;
        self.plan = None;
        self.reset_route();
        self.velocity = Vec2::ZERO;
        self.desired_velocity = Vec2::ZERO;
    }

    /// Installs a path and clears the destination. Fixed steering uses the active mesh.
    pub fn follow_path(&mut self, path: NavPath2d) {
        self.stop();
        self.current_face = path.corridor.current_surface();
        self.path = Some(path);
    }

    #[must_use]
    pub fn destination(&self) -> Option<Vec2> {
        self.target
    }

    #[must_use]
    pub fn has_path(&self) -> bool {
        !self.remaining().is_empty()
    }

    #[must_use]
    pub fn is_finished(&self) -> bool {
        !self.has_path() && (self.target.is_none() || self.path.is_some())
    }

    #[must_use]
    pub fn is_partial(&self) -> bool {
        self.outcome.is_partial()
    }

    #[must_use]
    pub fn path_status(&self) -> NavPathStatus {
        use crate::repath::PathOutcome;
        use NavPathStatus::*;
        if self.target.is_some() && self.path.is_none() && self.resumed.is_none() {
            match &self.plan {
                None => return Pending,
                Some(plan) if plan.waiting_for_surface => return WaitingForSurface,
                _ => {}
            }
        }
        match self.outcome {
            PathOutcome::Invalidated { .. } => Invalidated,
            PathOutcome::Partial => Partial,
            PathOutcome::Complete | PathOutcome::Unreachable => {
                if self.has_path() {
                    Following
                } else if self.path.is_some() {
                    Arrived
                } else if self.target.is_some() {
                    Unreachable
                } else {
                    Idle
                }
            }
        }
    }

    #[must_use]
    pub fn velocity(&self) -> Vec2 {
        self.velocity
    }

    #[must_use]
    pub fn desired_velocity(&self) -> Vec2 {
        self.desired_velocity
    }

    #[must_use]
    pub fn remaining(&self) -> &[Vec2] {
        if let Some(resumed) = &self.resumed {
            return std::slice::from_ref(&resumed.link.end);
        }
        self.path
            .as_ref()
            .map_or(&[], |path| &path.points()[self.next..])
    }

    #[must_use]
    pub fn remaining_distance(&self, position: Vec2) -> f32 {
        let precise = self.precise_position(position);
        if let Some(resumed) = &self.resumed {
            return (precise.distance(resumed.end) + resumed.after_exit) as f32;
        }
        self.remaining()
            .iter()
            .fold((0.0, precise), |(distance, from), &point| {
                let point = point.as_dvec2();
                (distance + from.distance(point), point)
            })
            .0 as f32
    }

    fn distance_after_exit(&self, end: Vec2) -> f64 {
        self.resumed
            .as_ref()
            .map_or_else(|| f64::from(self.remaining_distance(end)), |r| r.after_exit)
    }

    /// Advances the cursor without consulting live policy. The caller applies the
    /// returned position. Use [Self::advance_with_query] for dynamic links.
    #[must_use]
    pub fn advance(&mut self, position: Vec2, distance: f32) -> Vec2 {
        self.follow(position, distance, None)
    }

    /// Stop at the first unavailable link. Only committed crossings may drain.
    #[must_use]
    pub fn advance_with_query(
        &mut self,
        query: &NavMesh2dQuery,
        position: Vec2,
        distance: f32,
    ) -> Vec2 {
        self.follow(position, distance, Some(query))
    }

    fn follow(&mut self, position: Vec2, distance: f32, query: Option<&NavMesh2dQuery>) -> Vec2 {
        if !position.is_finite() || !distance.is_finite() || distance <= 0. {
            return position;
        }
        let mut position = self.precise_position(position);
        let mut budget = f64::from(distance);
        let mut check_ground = true;
        loop {
            if check_ground
                && let (Some(nav), Some(path)) = (query, &self.path)
                && self.resumed.is_none()
                && self.committed_progress.is_none()
                && (path.carve_changed(nav) || !path.poses_current(nav))
            {
                let mut filter = nav.filter().clone();
                filter.area_mask.0 &= self.area_mask.0;
                if !nav.remaining_is_open(path, self.next, position, &filter) {
                    self.outcome = self.outcome.invalidate();
                    break;
                } else if self.outcome.is_invalidated() {
                    self.outcome = self.outcome.clear_invalidation();
                }
            }
            if self.controller_owns_pose() && query.is_none() {
                break;
            }
            if let Some(query) = query
                && (!self.permits_link_step(query) || self.begin_traversal(query))
            {
                break;
            }
            let Some(waypoint) = self.next_waypoint() else {
                break;
            };
            let offset = waypoint - position;
            let distance = offset.length();
            let mut proposed = position + offset.clamp_length_max(budget);
            if self.next > 0
                && self.link_entry().is_none()
                && distance > 0.
                && let Some(nav) = query
            {
                let mut filter = nav.filter().clone();
                filter.area_mask.0 &= self.area_mask.0;
                let Some(crate::runtime::SurfaceStepResult {
                    point,
                    blocked,
                    replaced,
                }) = self.surface_step(
                    nav,
                    position,
                    proposed,
                    &filter,
                    crate::runtime::ApplyStep::Commit,
                )
                else {
                    break;
                };
                if blocked && point.as_vec2() != proposed.as_vec2() {
                    position = point;
                    break;
                }
                if replaced {
                    position = point;
                    if distance >= budget {
                        break;
                    }
                    budget -= distance;
                    continue;
                }
                proposed = point;
            }
            if distance > budget {
                if budget > 0. {
                    position = proposed;
                    self.commit_link_motion(position, false);
                }
                break;
            }
            budget -= distance;
            if self.next == 0 {
                self.retreat = None;
            }
            check_ground = self.link_entry().is_some();
            position = waypoint;
            if let Some(span) = &self.resumed
                && !self.finish_crossing(span.end)
            {
                break;
            }
            if let Some(path) = &mut self.path
                && path.active_link(self.next).is_some()
                && let Some((key, _)) = path.corridor.next_link()
                && path.corridor.complete_next_link(key)
            {
                self.current_face = path.corridor.current_surface();
            }
            self.committed_progress = None;
            self.next += 1;
        }
        let applied = position.as_vec2();
        self.motion_remainder = self
            .has_path()
            .then_some((applied, position - applied.as_dvec2()));
        applied
    }

    #[must_use]
    pub fn with_speed(mut self, speed: f32) -> Self {
        self.speed = speed;
        self
    }

    #[must_use]
    pub fn with_acceleration(mut self, acceleration: f32) -> Self {
        self.acceleration = acceleration;
        self
    }

    #[must_use]
    pub fn with_radius(mut self, radius: f32) -> Self {
        self.radius = radius;
        self
    }

    #[must_use]
    pub fn with_arrival_distance(mut self, distance: f32) -> Self {
        self.arrival_distance = distance;
        self
    }

    #[must_use]
    pub fn with_motion_mode(mut self, mode: MotionMode) -> Self {
        self.motion_mode = mode;
        self
    }

    #[must_use]
    pub fn with_max_snap_distance(mut self, distance: f32) -> Self {
        self.max_snap_distance = distance;
        self
    }

    #[must_use]
    pub fn with_auto_repath(mut self, enabled: bool) -> Self {
        self.auto_repath = enabled;
        self
    }

    fn reset_route(&mut self) {
        self.current_face = None;
        self.path = None;
        self.committed_progress = None;
        self.resumed = None;
        self.next = 0;
        self.outcome = crate::repath::PathOutcome::Complete;
    }

    fn next_waypoint(&self) -> Option<DVec2> {
        if let Some(span) = &self.resumed {
            return Some(span.end);
        }
        self.path.as_ref()?.waypoint(self.next)
    }

    fn link_segment(&self) -> Option<(DVec2, DVec2)> {
        if let Some(span) = &self.resumed {
            return Some((span.start, span.end));
        }
        let path = self.path.as_ref()?;
        Some((
            path.waypoint(path.active_link(self.next)?.start_index)?,
            path.waypoint(self.next)?,
        ))
    }

    fn within_entry_tolerance(target: DVec2, offset: DVec2) -> bool {
        // Each coordinate was rounded independently to f32. A distant X must
        // never relax the Y bound at a corner or an off-mesh link.
        let tolerance = target.abs().max(DVec2::ONE) * f64::from(f32::EPSILON);
        offset.abs().cmple(tolerance).all()
    }

    fn link_entry(&self) -> Option<Vec2> {
        if let Some(resumed) = &self.resumed {
            return Some(resumed.link.start);
        }
        let path = self.path.as_ref()?;
        path.points()
            .get(path.active_link(self.next)?.start_index)
            .copied()
    }

    fn consume_waypoints(&mut self, position: DVec2) {
        if self.retreat.is_some_and(|r| r.anchor == position.as_vec2()) {
            self.retreat = None;
        }
        while let Some(target) = self.next_waypoint() {
            let reached =
                if self.remaining().len() == 1 && self.next != 0 && self.link_entry().is_none() {
                    target.distance(position) <= nonnegative(self.arrival_distance)
                } else {
                    Self::within_entry_tolerance(target, target - position)
                };
            if !reached {
                break;
            }
            if self.next == 0 {
                self.retreat = None;
            }
            if let Some(span) = &self.resumed
                && !self.finish_crossing(span.end)
            {
                break;
            }
            if let Some(path) = &mut self.path
                && path.active_link(self.next).is_some()
                && let Some((key, _)) = path.corridor.next_link()
                && path.corridor.complete_next_link(key)
            {
                self.current_face = path.corridor.current_surface();
            }
            self.committed_progress = None;
            self.next += 1;
        }
    }

    fn policy(&self) -> RepathPolicy {
        RepathPolicy {
            area_mask: self.area_mask,
            max_snap_distance: self.max_snap_distance,
            auto_repath: self.auto_repath,
        }
    }

    fn refresh_plan(
        &mut self,
        nav: &NavMesh2dQuery,
        filter: &NavQueryFilter,
        position: Vec2,
        target: Vec2,
        budget: &mut RepathRequest<'_>,
    ) {
        let snap = nonnegative(self.max_snap_distance) as f32;
        let plan = self.plan.as_ref();
        let surface_changed = plan.is_some_and(|p| !Arc::ptr_eq(&p.generation, nav.generation()));
        let filter_changed =
            plan.is_some_and(|p| !Arc::ptr_eq(&p.filter_revision, nav.filter_revision()));
        let revised = surface_changed || filter_changed;
        let edited = plan.is_some_and(|p| !Arc::ptr_eq(&p.publication, nav.publication()));
        let carved = plan.is_some_and(|p| !Arc::ptr_eq(&p.carve_revision, nav.carve_revision()));
        let policy = self.policy();
        let check_snap = policy.requires_snap_check(plan.map(|p| p.policy));
        let crossing = self.committed_progress.and_then(|_| self.link_entry());
        if crossing.is_some()
            && edited
            && !revised
            && !check_snap
            && plan.is_some_and(|p| p.effective_mask == filter.area_mask)
            && let Some(active) = self.active_off_mesh_link()
            && nav
                .resolve_crossing(&active, true, filter)
                .is_some_and(|binding| binding.allowed)
            && nav
                .off_mesh_link_policy(active.id)
                .is_some_and(|policy| policy.permits(true))
        {
            // Recheck the remainder after landing, even if a later bridge disappeared.
            return;
        }
        let invalid = self.path.as_ref().is_some_and(|path| {
            surface_changed
                || !path.poses_current(nav)
                || !nav.remaining_links_open(
                    path,
                    self.next,
                    self.committed_progress.is_some(),
                    filter,
                )
                || (check_snap
                    && ((!self.outcome.is_partial()
                        && path
                            .points()
                            .last()
                            .is_some_and(|p| p.distance(target) > snap))
                        || (self.next == 0
                            && self.retreat.is_none()
                            && path.points()[0].distance(position) > snap)))
                || ((carved
                    || filter_changed
                    || plan.is_none_or(|p| p.effective_mask.0 & !filter.area_mask.0 != 0))
                    && !nav.remaining_is_open(
                        path,
                        self.next,
                        self.precise_position(position),
                        filter,
                    ))
        });
        let replan = budget
            .reason(
                policy,
                Invalidation {
                    previous: plan.map(|p| p.policy),
                    surface_changed: revised
                        || (edited && (self.outcome.is_partial() || self.path.is_none()))
                        || (carved
                            && self.remaining().len() > 1
                            && plan.and_then(|p| p.blocked_direct).is_some_and(|start| {
                                nav.raycast_outcome(start, target, filter)
                                    == crate::NavRaycastOutcome2d::Clear
                            })
                            && nav.raycast_outcome(position, target, filter)
                                == crate::NavRaycastOutcome2d::Clear),
                    invalid,
                    waiting: plan.is_some_and(|p| p.waiting_for_surface),
                },
            )
            .is_some();
        if replan || revised || edited || invalid {
            use crate::repath::RouteState;
            let state = RouteState {
                position,
                crossing,
                invalid,
                can_keep: self.has_path() && !check_snap,
                outcome: self.outcome,
            };
            let action = state.transition(
                budget,
                replan,
                &mut self.retreat,
                |point| nav.can_project_start(point, snap, filter),
                |start| {
                    nav.search(start, target, snap, filter, true)
                        .map(|r| (r.path, r.is_partial))
                },
            );
            let Some(waiting_for_surface) =
                action.standalone(invalid, self.has_path(), |path, outcome| {
                    self.reset_route();
                    self.current_face = path.as_ref().and_then(|p| p.corridor.current_surface());
                    self.path = path;
                    self.outcome = outcome;
                })
            else {
                if self.path.is_none() {
                    self.plan = None;
                }
                return;
            };
            self.plan = Some(Plan {
                generation: Arc::clone(nav.generation()),
                publication: nav.publication().clone(),
                carve_revision: nav.carve_revision().clone(),
                filter_revision: Arc::clone(nav.filter_revision()),
                effective_mask: filter.area_mask,
                policy,
                waiting_for_surface,
                // Compare the same direct segment on the next carve publication.
                blocked_direct: (self.remaining().len() > 1
                    && matches!(
                        nav.raycast_outcome(position, target, filter),
                        crate::NavRaycastOutcome2d::Hit(_)
                    ))
                .then_some(position),
            });
        } else if let Some(plan) = self.plan.as_mut() {
            plan.policy = policy;
        }
    }

    fn prepare(
        &mut self,
        nav: &NavMesh2dQuery,
        filter: &NavQueryFilter,
        position: Vec2,
        dt: f64,
        budget: &mut RepathRequest<'_>,
    ) -> Option<Travel> {
        if !self.controller_owns_pose()
            && self.motion_mode == MotionMode::Velocity
            && (self.link_entry().is_some() || self.retreat.is_some())
        {
            self.commit_link_motion(position.as_dvec2(), true);
            self.consume_waypoints(position.as_dvec2());
        }
        if self.committed_progress.is_some()
            && self.path.as_ref().is_some_and(|path| !path.belongs_to(nav))
            && let Some(target) = self.target
            && let Some(active) = self.active_off_mesh_link()
            && nav.off_mesh_link_policy(active.id).is_some()
        {
            self.retarget_route(target.as_dvec2());
        }
        if let Some(active) = &mut self.resumed {
            let allowed = Self::bind_crossing(active, nav, filter) == Ok(true);
            if allowed && active.kind != crate::NavTraversalKind::Linear {
                if self.outcome.is_invalidated() {
                    self.outcome = self.outcome.clear_invalidation();
                }
                return None;
            }
            if !allowed {
                if active.bound
                    && self.target.is_none()
                    && self.committed_progress.is_some()
                    && active.kind != crate::NavTraversalKind::Linear
                {
                    // Keep the validated launch for cancellation after closure or despawn.
                    self.outcome = self.outcome.invalidate();
                    return None;
                }
                if !active.bound || self.target.is_none() {
                    self.stop();
                    self.outcome = self.outcome.invalidate();
                    return None;
                }
                if self.committed_progress.is_some() {
                    self.retreat = Some(Retreat {
                        anchor: active.launch.as_vec2(),
                        last_position: position,
                    });
                }
                self.reset_route();
            }
        }
        if self.resumed.is_none()
            && let Some(target) = self.target
        {
            self.refresh_plan(nav, filter, position, target, budget);
        }
        if self.has_path()
            && let Some(retreat) = &mut self.retreat
        {
            retreat.last_position = position;
        }
        let position = self.precise_position(position);
        if self.target.is_none() && self.resumed.is_none() {
            let path = self.path.as_ref()?;
            if !path.belongs_to(nav)
                || !nav.remaining_links_open(
                    path,
                    self.next,
                    self.committed_progress.is_some(),
                    filter,
                )
                || self.next == 0
                    && path.points()[0].as_dvec2().distance(position)
                        > nonnegative(self.max_snap_distance)
            {
                self.plan = None;
                self.outcome = self.outcome.invalidate();
                return None;
            }
            // An explicit path has no search to refresh its filter stamp. Validate the
            // remaining segments once per filter, including the first use of the path.
            if self.plan.as_ref().is_none_or(|plan| {
                !Arc::ptr_eq(&plan.publication, nav.publication())
                    || plan.effective_mask != filter.area_mask
                    || !Arc::ptr_eq(&plan.filter_revision, nav.filter_revision())
            }) {
                self.outcome = if nav.remaining_is_open(path, self.next, position, filter) {
                    self.outcome.clear_invalidation()
                } else {
                    self.outcome.invalidate()
                };
                self.plan = Some(Plan {
                    generation: Arc::clone(nav.generation()),
                    publication: nav.publication().clone(),
                    carve_revision: nav.carve_revision().clone(),
                    filter_revision: Arc::clone(nav.filter_revision()),
                    effective_mask: filter.area_mask,
                    policy: self.policy(),
                    waiting_for_surface: false,
                    blocked_direct: None,
                });
            }
            if self.outcome.is_invalidated() {
                return None;
            }
        }
        self.refresh_retained(nav, position, filter);
        self.consume_waypoints(position);
        if self.resumed.is_none() && self.link_entry().is_some() && !self.permits_link_step(nav) {
            self.outcome = self.outcome.invalidate();
            return None;
        }
        if self.begin_traversal(nav) {
            return None;
        }
        let waypoint = self.next_waypoint()?;
        let offset = waypoint - position;
        let distance = offset.length();
        let direction = offset.try_normalize()?;
        let speed = nonnegative(self.speed);
        if speed == 0.0 {
            return None;
        }
        let desired = speed.min(distance / dt);
        let acceleration = nonnegative(self.acceleration);
        let current = self.velocity.as_dvec2().dot(direction).max(0.0);
        let preferred = velocity_step(
            current,
            desired,
            acceleration * dt,
            speed.min(distance / dt),
        );
        Some(Travel {
            preferred: direction * preferred,
            desired: direction * desired,
            distance,
            approach: self.next == 0,
            crossing: self.link_entry().is_some(),
        })
    }

    fn precise_position(&self, position: Vec2) -> DVec2 {
        position.as_dvec2()
            + self
                .motion_remainder
                .filter(|(applied, _)| *applied == position)
                .map_or(DVec2::ZERO, |(_, remainder)| remainder)
    }
}
