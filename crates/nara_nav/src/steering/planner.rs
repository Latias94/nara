use crate::{nonnegative, velocity_step};

use std::sync::Arc;

use glam::DVec3;
use nara_core::Vec3;

use crate::{
    MotionMode, NavMesh3dQuery, NavQueryFilter, TiledNavMesh3d,
    repath::{Invalidation, RepathPolicy, RepathRequest, Retreat},
};

use crate::tiled::query::{CorridorCursor, SearchWatch};

use super::{NavAgent3d, PlanStamp, StandalonePlan, TiledPlan};

use crate::traversal::WAYPOINT_TOLERANCE;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Travel {
    Approach,
    Surface,
    Link,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Steering {
    pub(super) target: DVec3,
    pub(super) preferred: DVec3,
    pub(super) desired: DVec3,
    pub(super) travel: Travel,
}

impl NavAgent3d {
    crate::runtime::agent_motion!(crate::NavMesh3dQuery, DVec3, as_vec3);
    pub(super) fn prepare(
        &mut self,
        nav: &NavMesh3dQuery,
        tiled: Option<&TiledNavMesh3d>,
        filter: &NavQueryFilter,
        position: Vec3,
        dt: f64,
        budget: &mut RepathRequest<'_>,
    ) -> Option<Steering> {
        if let Some((expected, cursor)) = self.external_step.take()
            && waypoint_reached(expected.as_dvec3(), position.as_dvec3())
        {
            self.corridor = cursor;
        }
        // Confirm external landings before checking whether the crossed edge still exists.
        if !self.controller_owns_pose()
            && self.motion_mode == MotionMode::Velocity
            && (self.link_entry().is_some() || self.retreat.is_some())
        {
            self.commit_link_motion(position.as_dvec3(), true);
            self.consume_waypoints(position.as_dvec3());
        }
        if tiled.is_none()
            && self.committed_progress.is_some()
            && self
                .path
                .as_ref()
                .is_some_and(|path| !nav.crossing_bindings_current(path))
            && let Some(target) = self.target
            && let Some(active) = self.active_off_mesh_link()
            && nav.off_mesh_link_policy(active.id).is_some()
        {
            self.retarget_route(target);
        }
        if let Some(active) = &mut self.resumed {
            let allowed = Self::bind_crossing(active, super::crossing_surface(nav, tiled), filter)
                == Ok(true);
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
                        anchor: active.launch,
                        last_position: position.as_dvec3(),
                    });
                }
                self.reset_route();
            }
        }
        if self.resumed.is_none()
            && let Some(target) = self.target
        {
            if let Some(tiled) = tiled {
                self.update_tiled_plan(tiled, filter, position, target, budget);
            } else {
                self.update_plan(nav, filter, position, target, budget);
            }
        } else if self.resumed.is_none() {
            let path = self.path.as_ref()?;
            let open = if let Some(tiled) = tiled {
                tiled.remaining_is_open(
                    path,
                    self.corridor,
                    filter,
                    self.next,
                    self.committed_progress.is_some(),
                )
            } else {
                nav.route_is_open(
                    path,
                    self.committed_progress.is_some(),
                    self.next,
                    self.precise_position(position),
                    filter,
                )
            };
            if !open {
                self.outcome = self.outcome.invalidate();
                return None;
            }
            if self.outcome.is_invalidated() {
                self.outcome = self.outcome.clear_invalidation();
            }
        }
        let position = self.precise_position(position);
        if self.has_path()
            && let Some(retreat) = &mut self.retreat
        {
            retreat.last_position = position;
        }
        if tiled.is_none() {
            self.refresh_retained(nav, position, filter);
        }
        self.consume_waypoints(position);
        if self.resumed.is_none()
            && self.link_entry().is_some()
            && !self.permits_link_step(super::crossing_surface(nav, tiled))
        {
            self.outcome = self.outcome.invalidate();
            return None;
        }
        if self.begin_traversal(super::crossing_surface(nav, tiled)) {
            return None;
        }
        let target = self.next_waypoint()?;
        let speed = nonnegative(self.speed);
        if speed == 0.0 {
            return None;
        }

        let travel = if self.next == 0 {
            Travel::Approach
        } else if self.link_entry().is_some() {
            Travel::Link
        } else {
            Travel::Surface
        };
        let offset = target - position;
        let distance = offset.length();
        if (tiled.is_some() || self.target.is_none())
            && travel == Travel::Approach
            && self.retreat.is_none()
            && distance > f64::from(self.max_snap_distance).max(WAYPOINT_TOLERANCE)
        {
            if self.target.is_some() {
                self.invalidate_tiled_route();
            } else {
                self.outcome = self.outcome.invalidate();
            }
            return None;
        }
        let heading = offset.normalize_or_zero();
        let remaining = self.route_distance(position);
        let stopping = nonnegative(self.stopping_distance);
        let acceleration = nonnegative(self.acceleration);
        let arrival_speed = if stopping > 0.0 {
            speed * (remaining / stopping).min(1.0).sqrt()
        } else {
            speed
        };
        let braking_speed = if acceleration > 0.0 {
            (2.0 * acceleration * remaining).sqrt()
        } else {
            speed
        };
        let requested = arrival_speed.min(braking_speed).min(distance / dt);
        // Advance along the next segment, with acceleration measured in that direction.
        let current = self.velocity.as_dvec3().dot(heading).max(0.0);
        let preferred = velocity_step(
            current,
            requested,
            acceleration * dt,
            speed.min(distance / dt),
        );
        Some(Steering {
            target,
            preferred: heading * preferred,
            desired: heading * requested,
            travel,
        })
    }

    pub(super) fn link_entry(&self) -> Option<DVec3> {
        if let Some(resumed) = &self.resumed {
            return Some(resumed.start);
        }
        let path = self.path.as_ref()?;
        path.waypoint(path.active_link(self.next)?.start_index)
    }

    fn outside_snap(&self, position: DVec3, goal: DVec3) -> bool {
        let snap = f64::from(self.max_snap_distance);
        let Some(path) = &self.path else {
            return false;
        };
        (self.next == 0
            && self.retreat.is_none()
            && path
                .waypoint(0)
                .is_some_and(|p| p.distance(position) > snap))
            || (!self.outcome.is_partial()
                && path
                    .waypoint(path.points().len() - 1)
                    .is_some_and(|p| p.distance(goal) > snap))
    }

    pub(super) fn commit_travel(&mut self, to: DVec3, corridor: Option<CorridorCursor>) {
        if let Some(cursor) = corridor {
            self.corridor = cursor;
        }
        if let Some(retreat) = &mut self.retreat {
            retreat.last_position = to;
        }
        self.commit_link_motion(to, false);
        self.consume_waypoints(to);
    }

    pub(super) fn consume_waypoints(&mut self, position: DVec3) {
        if self
            .retreat
            .is_some_and(|r| waypoint_reached(r.anchor, position))
        {
            self.retreat = None;
        }
        while self.next_waypoint().is_some_and(|point| {
            let at_entry = self.resumed.is_none()
                && self
                    .path
                    .as_ref()
                    .is_some_and(|path| path.active_link(self.next + 1).is_some());
            let reached = if at_entry {
                Self::within_entry_tolerance(point, position - point)
            } else {
                waypoint_reached(point, position)
            };
            reached
                && (self.resumed.is_some()
                    || self.remaining().len() > 1
                    || self
                        .path
                        .as_ref()
                        .and_then(|path| path.tiled_corridor())
                        .is_none_or(|corridor| {
                            corridor.at_goal(self.landing_cursor().unwrap_or(self.corridor))
                        }))
        }) {
            if self.next == 0 {
                self.retreat = None;
            }
            if let Some(span) = &self.resumed
                && !self.finish_crossing(span.end)
            {
                break;
            }
            if let Some(cursor) = self.landing_cursor() {
                self.corridor = cursor;
            }
            if let Some(path) = &mut self.path
                && path.tiled_corridor().is_none()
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

    // Changing the backend is a surface update, not an explicit goal. Preserve pending
    // first projections and policy changes even while all streamed tiles are unloaded.
    fn previous_request(&self) -> (Option<RepathPolicy>, bool) {
        match &self.plan {
            None => (None, false),
            Some(PlanStamp::Standalone(p)) => (Some(p.policy), p.waiting_for_surface),
            Some(PlanStamp::Tiled(p)) => (Some(p.policy), p.waiting_for_surface || p.needs_search),
        }
    }

    fn update_plan(
        &mut self,
        nav: &NavMesh3dQuery,
        filter: &NavQueryFilter,
        position: Vec3,
        goal: DVec3,
        budget: &mut RepathRequest<'_>,
    ) {
        let plan = match &self.plan {
            Some(PlanStamp::Standalone(plan)) => Some(plan),
            _ => None,
        };
        let position = self.precise_position(position);
        let removed = plan.is_some_and(|p| {
            !Arc::ptr_eq(&p.removal_revision.token, &nav.removal_revision().token)
        });
        let revised = plan.is_none_or(|p| {
            !Arc::ptr_eq(&p.revision, nav.revision())
                || (removed
                    && !nav.only_removed_since(&p.removal_revision)
                    && (self.outcome.is_partial()
                        || !self
                            .path
                            .as_ref()
                            .is_some_and(|path| nav.isolated_route(path))))
        });
        let carve_changed =
            plan.is_none_or(|plan| !Arc::ptr_eq(&plan.surface_revision, nav.carve_revision()));
        let policy = self.policy();
        let (previous, waiting) = self.previous_request();
        let changed =
            revised || carve_changed || previous.is_some_and(|p| p.area_mask != policy.area_mask);
        let crossing = self.committed_progress.and_then(|_| self.link_entry());
        let check_snap = policy.requires_snap_check(previous);
        let invalid = check_snap && self.outside_snap(position, goal)
            || self.path.as_ref().is_some_and(|path| {
                if changed {
                    !nav.route_is_open(
                        path,
                        self.committed_progress.is_some(),
                        self.next,
                        self.retreat.map_or(position, |r| r.anchor),
                        filter,
                    )
                } else {
                    (removed || nav.has_restrictions())
                        && !nav.remaining_links_open(
                            path,
                            self.committed_progress.is_some(),
                            self.next,
                            filter,
                        )
                }
            });
        let replan = budget
            .reason(
                policy,
                Invalidation {
                    previous,
                    surface_changed: revised
                        || (carve_changed && (self.outcome.is_partial() || self.path.is_none())),
                    invalid,
                    waiting,
                },
            )
            .is_some();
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
            |point| nav.can_project_start(point, policy.max_snap_distance, filter),
            |start| {
                nav.find_path_precise(start, goal, policy.max_snap_distance, filter, true)
                    .map(|r| (r.path, r.is_partial))
            },
        );
        let Some(waiting_for_surface) =
            action.standalone(invalid, self.has_path(), |path, outcome| {
                self.reset_route();
                self.current_face = path.as_ref().and_then(|p| p.first_face());
                self.path = path;
                self.outcome = outcome;
            })
        else {
            if self.path.is_none() {
                self.plan = None;
            }
            return;
        };
        if replan || changed || removed {
            self.plan = Some(PlanStamp::Standalone(StandalonePlan {
                revision: Arc::clone(nav.revision()),
                removal_revision: nav.removal_revision().clone(),
                surface_revision: Arc::clone(nav.carve_revision()),
                policy,
                waiting_for_surface,
            }));
        } else if let Some(PlanStamp::Standalone(stamp)) = self.plan.as_mut() {
            stamp.policy = policy;
        }
    }

    fn update_tiled_plan(
        &mut self,
        nav: &TiledNavMesh3d,
        filter: &NavQueryFilter,
        position: Vec3,
        goal: DVec3,
        budget: &mut RepathRequest<'_>,
    ) {
        let policy = self.policy();
        let (previous, waiting) = self.previous_request();
        let switched = matches!(self.plan, Some(PlanStamp::Standalone(_)));
        let position = self.precise_position(position);
        let unstamped = self.plan.is_none();
        let mut plan = if let Some(PlanStamp::Tiled(plan)) = self.plan.take() {
            plan
        } else {
            TiledPlan {
                identity: Arc::clone(nav.identity()),
                filter_revision: Arc::clone(nav.filter_revision()),
                surface_revision: nav.surface_revision(),
                surface_publication: Arc::clone(nav.surface_publication()),
                policy,
                watch: SearchWatch::default(),
                needs_search: false,
                waiting_for_surface: false,
            }
        };
        let scene_changed = switched || !Arc::ptr_eq(&plan.identity, nav.identity());
        let filter_changed = !Arc::ptr_eq(&plan.filter_revision, nav.filter_revision());
        let revision_changed = plan.surface_revision != nav.surface_revision();
        let publication_changed =
            !Arc::ptr_eq(&plan.surface_publication, nav.surface_publication());
        let changed = unstamped
            || scene_changed
            || filter_changed
            || revision_changed
            || publication_changed
            || plan.policy.area_mask != policy.area_mask;
        let check_snap = policy.requires_snap_check(previous);
        let invalid = check_snap && self.outside_snap(position, goal)
            || changed
                && self.path.as_ref().is_some_and(|path| {
                    !nav.remaining_is_open(
                        path,
                        self.corridor,
                        filter,
                        self.next,
                        self.committed_progress.is_some(),
                    )
                });
        if !invalid && self.committed_progress.is_some() {
            // Preserve pending surface and policy changes for the first grounded tick.
            self.plan = Some(PlanStamp::Tiled(plan));
            return;
        }
        let crossing = self.committed_progress.and_then(|_| self.link_entry());
        let watched_change = self.auto_repath
            && (invalid || self.path.is_none())
            && (publication_changed && !revision_changed
                || nav.changed_since(plan.surface_revision, |coord| plan.watch.observes(coord)));
        plan.needs_search = budget
            .reason(
                policy,
                Invalidation {
                    previous,
                    surface_changed: scene_changed || filter_changed || watched_change,
                    invalid,
                    waiting,
                },
            )
            .is_some();
        use crate::repath::{RouteState, Transition};
        let state = RouteState {
            position,
            crossing,
            invalid,
            can_keep: self.has_path() && !check_snap,
            outcome: self.outcome,
        };
        let action = state.transition(
            budget,
            plan.needs_search,
            &mut self.retreat,
            |point| nav.can_project_start(point, policy.max_snap_distance, filter),
            |start| {
                plan.watch = SearchWatch::default();
                nav.find_path_observed(
                    start,
                    goal,
                    policy.max_snap_distance,
                    filter,
                    Some(&mut plan.watch),
                )
                .map(|path| (path, false))
            },
        );
        plan.waiting_for_surface = matches!(action, Transition::Wait(_));
        plan.needs_search = matches!(action, Transition::Deferred | Transition::Retry);
        match action {
            Transition::Deferred | Transition::Retry if invalid => {
                self.reset_route();
                self.outcome = self.outcome.invalidate();
            }

            Transition::Wait(outcome) | Transition::Clear(outcome) => {
                self.reset_route();
                self.outcome = outcome;
            }
            Transition::Replace(path, outcome) => {
                self.reset_route();
                self.path = Some(path);
                self.outcome = outcome;
            }
            _ => (),
        }
        plan.identity = Arc::clone(nav.identity());
        plan.filter_revision = Arc::clone(nav.filter_revision());
        plan.surface_revision = nav.surface_revision();
        plan.surface_publication = Arc::clone(nav.surface_publication());
        plan.policy = policy;
        self.plan = Some(PlanStamp::Tiled(plan));
    }

    pub(super) fn invalidate_tiled_route(&mut self) {
        self.reset_route();
        self.outcome = self.outcome.invalidate();
        if let Some(PlanStamp::Tiled(plan)) = &mut self.plan {
            plan.needs_search = self.auto_repath;
        }
    }
}

fn waypoint_reached(waypoint: DVec3, position: DVec3) -> bool {
    waypoint.distance_squared(position) <= WAYPOINT_TOLERANCE.powi(2)
}

#[cfg(test)]
mod tests;
