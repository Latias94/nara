use crate::{nonnegative, velocity_step};

use std::sync::Arc;

use glam::DVec3;
use nara_core::Vec3;

use crate::{
    MotionMode, NavMesh3dQuery, NavQueryFilter, TiledNavMesh3d,
    repath::{Invalidation, PathOutcome, RepathPolicy, RepathRequest, Retreat},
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
                .is_some_and(|path| !nav.is_path_current(path))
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
            waypoint_reached(point, position)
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
        if invalid {
            // A gap can be wider than the snap radius. Retreat to the entry, never project
            // forward across a missing link. Keep the anchor through budget deferrals.
            if let Some(anchor) = crossing {
                self.retreat = Some(Retreat {
                    anchor,
                    last_position: position,
                });
            }
            self.reset_route();
            if !replan {
                self.outcome = self.outcome.invalidate();
            }
        }
        let mut waiting_for_surface = false;
        if replan {
            // A valid crossing has no guaranteed start projection until landing.
            if !invalid && crossing.is_some() {
                return;
            }
            if !budget.take() {
                if self.path.is_none() {
                    self.plan = None;
                }
                return;
            }
            let start = Retreat::search_start(&mut self.retreat, position, |point| {
                nav.can_project_start(point, policy.max_snap_distance, filter)
            });
            let can_keep = self.has_path() && !check_snap;
            if let Some(result) =
                nav.find_path_precise(start, goal, self.max_snap_distance, filter, true)
            {
                if !result.is_partial || self.outcome.is_partial() || !can_keep {
                    self.reset_route();
                    self.current_face = result.path.first_face();
                    self.path = Some(result.path);
                    if result.is_partial {
                        self.outcome = PathOutcome::Partial;
                    }
                }
            } else {
                waiting_for_surface = !nav.can_project_start(start, self.max_snap_distance, filter);
                if waiting_for_surface || !can_keep {
                    self.reset_route();
                }
            }
        }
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
        if invalid {
            if let Some(anchor) = self.committed_progress.and_then(|_| self.link_entry()) {
                self.retreat = Some(Retreat {
                    anchor,
                    last_position: position,
                });
            }
            self.reset_route();
            self.outcome = self.outcome.invalidate();
        }
        let watched_change = self.auto_repath
            && self.path.is_none()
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
        if plan.needs_search {
            plan.waiting_for_surface = false;
        }
        if plan.needs_search && budget.take() {
            plan.needs_search = false;
            plan.watch = SearchWatch::default();
            let start = Retreat::search_start(&mut self.retreat, position, |point| {
                nav.can_project_start(point, policy.max_snap_distance, filter)
            });
            let path = nav.find_path_observed(
                start,
                goal,
                self.max_snap_distance,
                filter,
                Some(&mut plan.watch),
            );
            plan.waiting_for_surface =
                path.is_none() && !nav.can_project_start(start, self.max_snap_distance, filter);
            if path.is_some() || !self.has_path() || plan.waiting_for_surface || check_snap {
                self.reset_route();
                self.path = path;
                if self.path.is_none() {
                    self.outcome = PathOutcome::Unreachable;
                }
            }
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
mod tests {
    use nara_core::Vec2;

    use super::*;
    use crate::RepathBudget;
    use crate::{NavMesh3dAsset, NavMeshTile3d, NavTileCoord};
    use nara_ecs::Entity;

    fn insert_flat_tile(nav: &mut TiledNavMesh3d, coord: NavTileCoord) {
        let bounds = nav.config().tile_bounds(coord).unwrap();
        let mesh = NavMesh3dAsset::new(
            [
                bounds.min,
                Vec2::new(bounds.max.x, bounds.min.y),
                bounds.max,
                Vec2::new(bounds.min.x, bounds.max.y),
            ]
            .map(|point| Vec3::new(point.x, 0.0, point.y))
            .to_vec(),
            vec![[0, 1, 2], [0, 2, 3]],
        )
        .unwrap();
        nav.insert_tile(coord, NavMeshTile3d::new(mesh)).unwrap();
    }

    #[test]
    fn deferred_tiled_search_replaces_waiting_for_surface() {
        use crate::NavPathStatus;
        let mut nav = TiledNavMesh3d::default();
        let start = Vec3::new(1.0, 0.0, 2.0);
        let goal = Vec3::new(5.0, 0.0, 3.0);
        let mut agent = NavAgent3d::autonomous(goal);
        let mut budget = RepathBudget::default();
        let plan = |agent: &mut NavAgent3d, nav: &TiledNavMesh3d, budget: &mut RepathBudget| {
            agent.update_tiled_plan(
                nav,
                &NavQueryFilter::default(),
                start,
                goal.as_dvec3(),
                &mut budget.request(Entity::PLACEHOLDER),
            );
        };
        budget.begin_tick(1, Default::default());
        plan(&mut agent, &nav, &mut budget);
        assert_eq!(agent.path_status(), NavPathStatus::WaitingForSurface);
        insert_flat_tile(&mut nav, NavTileCoord::new(0, 0));
        budget.begin_tick(2, Default::default());
        while budget.request(Entity::PLACEHOLDER).take() {}
        plan(&mut agent, &nav, &mut budget);
        assert_eq!(agent.path_status(), NavPathStatus::Pending);
        budget.begin_tick(3, Default::default());
        plan(&mut agent, &nav, &mut budget);
        assert_eq!(agent.path_status(), NavPathStatus::Following);
    }

    #[test]
    fn retreat_after_large_rebase_projects_the_precise_thin_platform_anchor() {
        use crate::{NavAreaId, NavPathStatus, OffMeshLink3d};
        let mut vertices = Vec::new();
        for x in [1.25, 17.25] {
            vertices.extend([
                Vec3::new(x, 0., 0.),
                Vec3::new(x + 0.25, 0., 0.),
                Vec3::new(x + 0.25, 0., 4.),
                Vec3::new(x, 0., 4.),
            ]);
        }
        let asset = NavMesh3dAsset::new(vertices, vec![[0, 1, 2], [0, 2, 3], [4, 5, 6], [4, 6, 7]])
            .unwrap();
        let mut nav = NavMesh3dQuery::new(Arc::new(asset)).unwrap();
        let bridge = |z| OffMeshLink3d {
            start: Vec3::new(1.375, 0., z),
            end: Vec3::new(17.375, 0., z),
            area: NavAreaId(0),
            cost_multiplier: 1.,
            bidirectional: false,
            tag: 0,
        };
        let direct = nav.add_off_mesh_link(bridge(1.), 0.).unwrap();
        nav.add_off_mesh_link(bridge(3.), 0.).unwrap();
        let mut agent = NavAgent3d::autonomous(bridge(1.).end).with_max_snap_distance(0.01);
        let mut budget = RepathBudget::default();
        let prepare =
            |agent: &mut NavAgent3d, nav: &NavMesh3dQuery, position, budget: &mut RepathBudget| {
                agent.prepare(
                    nav,
                    None,
                    nav.filter(),
                    position,
                    0.05,
                    &mut budget.request(Entity::PLACEHOLDER),
                )
            };
        budget.begin_tick(1, Default::default());
        let start = bridge(1.).start;
        assert_eq!(
            prepare(&mut agent, &nav, start, &mut budget)
                .unwrap()
                .travel,
            Travel::Link
        );
        let mid = agent.advance(start, 8.);
        let mut saved = NavAgent3d::autonomous(bridge(1.).end).with_max_snap_distance(0.01);
        saved
            .resume_off_mesh_link_snapshot_on_query(&nav, agent.off_mesh_link_snapshot().unwrap())
            .unwrap();
        let delta = Vec3::X * 100_000_000.;
        agent.translate_origin(delta);
        saved.translate_origin(delta);
        nav.set_source_to_local(delta.as_dvec3());
        let exit = bridge(1.).end.as_dvec3() + delta.as_dvec3();
        let snapshot = saved.off_mesh_link_snapshot().unwrap();
        let mut landing = NavAgent3d::default();
        let pose = landing
            .resume_off_mesh_link_on_query(&nav, snapshot.link)
            .unwrap();
        assert_eq!(landing.precise_position(pose), snapshot.position);
        landing
            .resume_off_mesh_link_snapshot_on_query(&nav, snapshot)
            .unwrap();
        assert_eq!(landing.off_mesh_link_snapshot(), Some(snapshot));
        let next = landing.advance_with_query(&nav, mid + delta, 4.);
        assert_eq!(landing.active_off_mesh_link().unwrap().progress, 0.75);
        assert_eq!(landing.next_waypoint(), Some(exit));
        let end = landing.advance_with_query(&nav, next, 4.);
        assert_eq!(landing.precise_position(end), exit);
        assert!(landing.active_off_mesh_link().is_none());
        assert!(nav.remove_off_mesh_link(direct));
        let anchor = start.as_dvec3() + delta.as_dvec3();
        assert!(!nav.can_project_start(anchor.as_vec3().as_dvec3(), 0.01, nav.filter()));
        budget.begin_tick(2, Default::default());
        let restored_retreat = prepare(&mut saved, &nav, mid + delta, &mut budget).unwrap();
        assert_eq!(restored_retreat.target, anchor);
        assert_eq!(saved.retreat.unwrap().anchor, anchor);
        let retreat = prepare(&mut agent, &nav, mid + delta, &mut budget).unwrap();
        assert_eq!(agent.path_status(), NavPathStatus::Following);
        assert_eq!(retreat.target, anchor);
        assert!(retreat.preferred.x < 0.);
        assert_eq!(agent.retreat.unwrap().anchor, anchor);
        agent.commit_travel(anchor, None);
        assert!(agent.retreat.is_none());
    }

    #[test]
    fn rebased_waypoints_retain_sub_vec3_progress() {
        let mesh =
            NavMesh3dAsset::new(vec![Vec3::ZERO, Vec3::X, Vec3::Z], vec![[0, 1, 2]]).unwrap();
        let nav = NavMesh3dQuery::new(Arc::new(mesh)).unwrap();
        let mut agent = NavAgent3d::default();
        agent.follow_path(nav.find_path(Vec3::ZERO, Vec3::X, 0.0).unwrap());
        let delta = Vec3::splat(100_000_000.0);
        agent.translate_origin(delta);
        agent.consume_waypoints(delta.as_dvec3());
        assert_eq!(agent.remaining(), &[delta]);
        assert_eq!(agent.advance(delta, 0.25), delta);
        assert_eq!(agent.remaining_distance(delta), 0.75);
        assert_eq!(agent.advance_xz(delta, 0.25, 0.0), delta);
        assert_eq!(agent.remaining_distance(delta), 0.5);
        assert_eq!(agent.advance(delta, 0.5), delta);
        assert!(agent.is_finished());
    }

    #[test]
    fn signed_zero_snap_distance_preserves_existing_plans_and_search_budget() {
        let mut tiled = TiledNavMesh3d::default();
        let coord = NavTileCoord::new(0, 0);
        insert_flat_tile(&mut tiled, coord);
        let query =
            NavMesh3dQuery::new(Arc::new(tiled.tile(coord).unwrap().mesh().clone())).unwrap();
        let start = Vec3::new(1.0, 0.0, 2.0);
        let goal = Vec3::new(5.0, 0.0, 3.0);
        let filter = NavQueryFilter::default();

        for grid in [None, Some(&tiled)] {
            let mut agent = NavAgent3d::autonomous(goal);
            let mut budget = RepathBudget::default();
            let plan = |agent: &mut NavAgent3d, budget: &mut RepathBudget| {
                if let Some(grid) = grid {
                    agent.update_tiled_plan(
                        grid,
                        &filter,
                        start,
                        goal.as_dvec3(),
                        &mut budget.request(Entity::PLACEHOLDER),
                    );
                } else {
                    agent.update_plan(
                        &query,
                        &filter,
                        start,
                        goal.as_dvec3(),
                        &mut budget.request(Entity::PLACEHOLDER),
                    );
                }
            };
            agent.max_snap_distance = 0.0;
            budget.begin_tick(1, Default::default());
            plan(&mut agent, &mut budget);
            assert!(agent.has_path());
            #[cfg(feature = "rollback")]
            let saved = agent.clone();

            agent.max_snap_distance = -0.0;
            budget.begin_tick(2, Default::default());
            let before = budget.attempts;
            plan(&mut agent, &mut budget);
            assert_eq!(budget.attempts, before);
            #[cfg(feature = "rollback")]
            {
                let digest = |agent: &NavAgent3d| {
                    let mut digest = nara_input::replay::CanonicalDigest::new("signed-zero-snap");
                    agent
                        .write_checkpoint_digest(Some(&query), grid, &mut digest)
                        .unwrap();
                    digest.finish()
                };
                assert!(agent.checkpoint_eq(&saved));
                assert_eq!(digest(&agent), digest(&saved));
            }
        }
    }

    #[test]
    fn unreachable_agents_spend_search_budget_only_when_relevant_tiles_change() {
        let mut nav = TiledNavMesh3d::default();
        insert_flat_tile(&mut nav, NavTileCoord::new(0, 0));
        insert_flat_tile(&mut nav, NavTileCoord::new(2, 0));
        let start = Vec3::new(5.0, 0.0, 8.0);
        let goal = Vec3::new(35.0, 0.0, 8.0);
        let mut agent = NavAgent3d::autonomous(goal);
        let filter = NavQueryFilter::default();
        let mut budget = RepathBudget::default();
        budget.begin_tick(1, Default::default());
        let before = budget.attempts;
        agent.update_tiled_plan(
            &nav,
            &filter,
            start,
            goal.as_dvec3(),
            &mut budget.request(Entity::PLACEHOLDER),
        );
        assert!(agent.is_unreachable());
        assert_eq!(budget.attempts, before + 1);

        for tick in 2..=5 {
            budget.begin_tick(tick, Default::default());
            insert_flat_tile(&mut nav, NavTileCoord::new(200, tick as i32));
            agent.update_tiled_plan(
                &nav,
                &filter,
                start,
                goal.as_dvec3(),
                &mut budget.request(Entity::PLACEHOLDER),
            );
            assert!(agent.is_unreachable());
            assert_eq!(budget.attempts, before);
        }
        insert_flat_tile(&mut nav, NavTileCoord::new(1, 0));
        agent.update_tiled_plan(
            &nav,
            &filter,
            start,
            goal.as_dvec3(),
            &mut budget.request(Entity::PLACEHOLDER),
        );
        assert!(agent.has_path());
        assert_eq!(budget.attempts, before + 1);
    }

    fn bridge(z: f32) -> crate::OffMeshLink3d {
        crate::OffMeshLink3d {
            start: Vec3::new(24., 0., z),
            end: Vec3::new(52., 0., z),
            bidirectional: false,
            cost_multiplier: 1.,
            tag: 7,
            area: crate::NavAreaId(1),
        }
    }

    fn islands() -> TiledNavMesh3d {
        let mut grid = TiledNavMesh3d::default();
        for x in [0, 1, 3, 5] {
            insert_flat_tile(&mut grid, NavTileCoord::new(x, 0));
        }
        grid
    }

    #[test]
    fn portal_and_directed_jump_share_a_corridor_and_respect_filters() {
        let mut grid = islands();
        let jump = bridge(4.);
        let id = grid.add_off_mesh_link(jump, 0.).unwrap();
        assert_eq!(
            grid.add_off_mesh_link(jump, 0.),
            Err(crate::NavQueryError::DuplicateLink)
        );
        let start = Vec3::new(2., 0., 4.);
        let path = grid.find_path(start, jump.end, 0.).unwrap();
        assert_eq!(
            path.tile_corridor()
                .iter()
                .map(|t| t.coord.x)
                .collect::<Vec<_>>(),
            [0, 1, 3]
        );
        let marker = path.links()[0];
        assert_eq!((marker.id, marker.tag), (id, 7));
        assert_eq!(
            path.points()[marker.start_index..=marker.start_index + 1],
            [jump.start, jump.end]
        );
        assert!(grid.find_path(jump.end, start, 0.).is_none());
        let mut filter = NavQueryFilter::default();
        filter.area_mask.0 &= crate::NavAreaMask::from_area(crate::NavAreaId(0)).0;
        assert!(
            grid.find_path_with_filter(start, jump.end, 0., &filter)
                .is_none()
        );
        let mut agent = NavAgent3d::default();
        agent.follow_path(path);
        assert_eq!(agent.advance_with_tiled(&grid, start, 100.), jump.end);
        assert!(agent.is_finished());
    }

    #[test]
    fn unrelated_edits_do_not_spend_repath_budget_and_unload_retires_only_incident_links() {
        use crate::OffMeshLinkPolicy::Closed;
        let mut grid = islands();
        let jump = bridge(4.);
        let id = grid.add_off_mesh_link(jump, 0.).unwrap();
        let other = crate::OffMeshLink3d {
            start: Vec3::new(2., 0., 4.),
            end: Vec3::new(85., 0., 4.),
            ..jump
        };
        let unused = grid.add_off_mesh_link(other, 0.).unwrap();
        let mut agent = NavAgent3d::autonomous(jump.end);
        let mut budget = RepathBudget::default();
        let query = NavMesh3dQuery::default();
        for tick in 1..=3 {
            if tick == 2 {
                assert!(grid.set_off_mesh_link_policy(unused, Closed));
            }
            if tick == 3 {
                assert!(grid.remove_off_mesh_link(unused));
            }
            budget.begin_tick(tick, Default::default());
            let step = agent
                .prepare(
                    &query,
                    Some(&grid),
                    grid.filter(),
                    jump.start,
                    0.05,
                    &mut budget.request(Entity::PLACEHOLDER),
                )
                .unwrap();
            assert_eq!(step.travel, Travel::Link);
            assert_eq!(budget.attempts, usize::from(tick == 1));
        }
        let unaffected = grid.add_off_mesh_link(other, 0.).unwrap();
        let route = grid.find_path(other.start, other.end, 0.).unwrap();
        grid.remove_tile(NavTileCoord::new(3, 0)).unwrap();
        assert_eq!(grid.off_mesh_link_policy(id), None);
        assert_eq!(grid.off_mesh_link_ids(), [unaffected]);
        assert!(grid.is_path_current(&route));
        assert!(!grid.is_path_current(agent.path.as_ref().unwrap()));
    }

    #[test]
    fn draining_steering_lands_while_new_queries_use_a_detour() {
        use crate::OffMeshLinkPolicy::DrainOnly;
        let mut grid = islands();
        let jump = bridge(4.);
        let id = grid.add_off_mesh_link(jump, 0.).unwrap();
        let detour = grid.add_off_mesh_link(bridge(10.), 0.).unwrap();
        let mut agent = NavAgent3d::autonomous(jump.end);
        let mut budget = RepathBudget::default();
        let query = NavMesh3dQuery::default();
        budget.begin_tick(1, Default::default());
        agent
            .prepare(
                &query,
                Some(&grid),
                grid.filter(),
                jump.start,
                0.05,
                &mut budget.request(Entity::PLACEHOLDER),
            )
            .unwrap();
        let mid = jump.start.lerp(jump.end, 0.5);
        agent.commit_travel(mid.as_dvec3(), None);
        let snapshot = agent.off_mesh_link_snapshot().unwrap();
        assert!(grid.set_off_mesh_link_policy(id, DrainOnly));
        assert_eq!(
            grid.find_path(jump.start, jump.end, 0.).unwrap().links()[0].id,
            detour
        );
        let mut resumed = NavAgent3d::autonomous(jump.end);
        assert_eq!(
            resumed
                .resume_off_mesh_link_snapshot_on_tiled(&grid, snapshot)
                .unwrap(),
            mid
        );
        assert_eq!(resumed.advance_with_tiled(&grid, mid, 20.), jump.end);
        budget.begin_tick(2, Default::default());
        let step = agent
            .prepare(
                &query,
                Some(&grid),
                grid.filter(),
                mid,
                0.05,
                &mut budget.request(Entity::PLACEHOLDER),
            )
            .unwrap();
        assert_eq!(step.travel, Travel::Link);
        assert_eq!(budget.attempts, 0);
        agent.commit_travel(jump.end.as_dvec3(), None);
        assert!(agent.active_off_mesh_link().is_none());
        assert!(agent.is_finished());
    }

    #[cfg(feature = "rollback")]
    #[test]
    fn tiled_checkpoint_restores_draining_agent_and_canonical_digest() {
        use crate::{OffMeshLinkPolicy::DrainOnly, rollback::NavCheckpoint3d};
        use nara_ecs::World;
        use nara_input::replay::CanonicalDigest;
        let mut grid = islands();
        let jump = bridge(4.);
        let id = grid.add_off_mesh_link(jump, 0.).unwrap();
        let mut agent = NavAgent3d::default();
        agent.follow_path(grid.find_path(jump.start, jump.end, 0.).unwrap());
        let mid = agent.advance_with_tiled(&grid, jump.start, 14.);
        assert!(grid.set_off_mesh_link_policy(id, DrainOnly));
        let mut world = World::new();
        world.insert_resource(grid);
        let digest = |world: &World, agent: &NavAgent3d| {
            let mut d = CanonicalDigest::new("tiled-crossing");
            NavCheckpoint3d::write_digest(world, |_| None, &mut d).unwrap();
            agent
                .write_checkpoint_digest(None, world.get_resource(), &mut d)
                .unwrap();
            d.finish()
        };
        let before = digest(&world, &agent);
        let checkpoint = NavCheckpoint3d::capture(&world, |_| true);
        let mut restored = agent.clone();
        let expected = agent.advance_with_tiled(world.resource(), mid, 5.);
        assert!(
            world
                .resource_mut::<TiledNavMesh3d>()
                .remove_off_mesh_link(id)
        );
        assert_ne!(before, digest(&world, &restored));
        checkpoint.restore(&mut world);
        assert_eq!(before, digest(&world, &restored));
        assert_eq!(
            world.resource::<TiledNavMesh3d>().off_mesh_link_policy(id),
            Some(DrainOnly)
        );
        assert_eq!(
            restored.advance_with_tiled(world.resource(), mid, 5.),
            expected
        );
        assert_eq!(
            agent.off_mesh_link_snapshot(),
            restored.off_mesh_link_snapshot()
        );
        assert!(agent.checkpoint_eq(&restored));
    }

    #[cfg(feature = "rollback")]
    #[test]
    fn fixed_step_rewind_reproduces_portal_jump_and_landing() {
        use crate::{OffMeshLinkPolicy, TiledNavMesh3dPlugin, rollback::NavCheckpoint3d};
        use nara_app::App;
        use nara_scene::spatial::Transform;
        use std::time::Duration;

        let mut grid = islands();
        let jump = bridge(4.);
        let id = grid.add_off_mesh_link(jump, 0.).unwrap();
        let mut app = App::new();
        app.insert_resource(grid).unwrap();
        app.add_plugin(TiledNavMesh3dPlugin::default().with_deterministic_bakes(true))
            .unwrap();
        let goal = Vec3::new(60., 0., 4.);
        let entity = app
            .world_mut()
            .unwrap()
            .spawn((
                Transform::from_translation(Vec3::new(8., 0., 4.)),
                NavAgent3d::autonomous(goal)
                    .with_radius(0.)
                    .with_speed(20.)
                    .with_acceleration(0.),
            ))
            .id();
        let step = Duration::from_millis(50);
        let agent = |app: &App| app.world().get::<NavAgent3d>(entity).unwrap().clone();
        let pose = |app: &App| *app.world().get::<Transform>(entity).unwrap();
        for _ in 0..60 {
            app.step_fixed(step).unwrap();
            if agent(&app).active_off_mesh_link().is_some() {
                break;
            }
        }
        let saved = agent(&app);
        assert_eq!(saved.active_off_mesh_link().unwrap().id, id);
        let transform = pose(&app);
        assert!(
            app.world_mut()
                .unwrap()
                .resource_mut::<TiledNavMesh3d>()
                .set_off_mesh_link_policy(id, OffMeshLinkPolicy::DrainOnly)
        );
        let clock = app.capture_fixed_timeline().unwrap();
        let checkpoint = NavCheckpoint3d::capture(app.world(), |_| true);
        app.step_fixed(step).unwrap();
        let expected = agent(&app);
        assert!(
            app.world_mut()
                .unwrap()
                .resource_mut::<TiledNavMesh3d>()
                .remove_off_mesh_link(id)
        );
        app.restore_fixed_timeline(&clock).unwrap();
        let world = app.world_mut().unwrap();
        checkpoint.restore(world);
        *world.get_mut::<NavAgent3d>(entity).unwrap() = saved;
        *world.get_mut::<Transform>(entity).unwrap() = transform;
        app.step_fixed(step).unwrap();
        assert!(expected.checkpoint_eq(&agent(&app)));
        for _ in 0..60 {
            if agent(&app).active_off_mesh_link().is_none() {
                break;
            }
            app.step_fixed(step).unwrap();
        }
        assert!(agent(&app).active_off_mesh_link().is_none());
        assert!(
            app.world_mut()
                .unwrap()
                .resource_mut::<TiledNavMesh3d>()
                .remove_off_mesh_link(id)
        );
        app.step_fixed(step).unwrap();
        assert_eq!(
            app.world()
                .resource::<crate::NavStepMetrics3d>()
                .searches_performed,
            0
        );
        assert!(pose(&app).translation.x > jump.end.x);
    }

    #[cfg(feature = "rollback")]
    #[test]
    fn tiled_external_reverse_crossing_replays_the_same_landing() {
        use crate::{
            NavLinkAnchor, NavTraversalKind, OffMeshLinkPolicy, rollback::NavCheckpoint3d,
        };
        use nara_ecs::World;
        let mut world = World::new();
        let mut grid = islands();
        let spec = crate::OffMeshLink3d {
            bidirectional: true,
            ..bridge(4.)
        };
        let id = grid.add_off_mesh_link(spec, 0.).unwrap();
        grid.set_off_mesh_link_kind(id, NavTraversalKind::External);
        grid.set_off_mesh_link_anchors(
            id,
            NavLinkAnchor::EntityLocal {
                entity: Entity::PLACEHOLDER,
                offset: Vec3::ZERO,
            },
            NavLinkAnchor::World(spec.end),
        );
        grid.update_link_anchors(|_, _| Some(spec.start));
        let route = grid.find_path(spec.end, spec.start, 0.).unwrap();
        let mut agent = NavAgent3d::default();
        agent.follow_path(route.clone());
        assert_eq!(agent.advance_with_tiled(&grid, spec.end, 100.), spec.end);
        let mid = spec.start.lerp(spec.end, 0.5) + Vec3::Y * 3.;
        assert_eq!(
            agent.submit_traversal_progress_on_tiled(&grid, id, 0.3, mid),
            Ok(mid)
        );
        grid.set_off_mesh_link_policy(id, OffMeshLinkPolicy::DrainOnly);
        world.insert_resource(grid);
        let saved = NavCheckpoint3d::capture(&world, |_| true);
        let run = |world: &mut World| {
            let mut grid = world.resource_mut::<TiledNavMesh3d>();
            let mut rider = agent.clone();
            let exit = spec.start + Vec3::Z;
            assert!(grid.update_link_anchors(|_, _| Some(exit)));
            assert!(!grid.is_path_current(&route));
            assert_eq!(rider.advance_with_tiled(&grid, mid, 5.), mid);
            let request = rider.traversal_request().unwrap();
            assert_eq!(
                (request.start, request.end, request.progress),
                (spec.end, exit, 0.3)
            );
            assert_eq!(
                rider.submit_traversal_progress_on_tiled(&grid, id, 1., mid),
                Ok(exit)
            );
            assert!(rider.is_finished());
            (request, grid.off_mesh_link_revision(id))
        };
        let expected = run(&mut world);
        assert!(
            world
                .resource_mut::<TiledNavMesh3d>()
                .remove_off_mesh_link(id)
        );
        saved.restore(&mut world);
        assert_eq!(run(&mut world), expected);
    }

    #[test]
    fn equal_cost_bidirectional_links_use_registration_order_and_gate_policy() {
        use crate::{NavQueryError, OffMeshLink3d, OffMeshLinkController3d, OffMeshLinkPolicy};
        let mut grid = islands();
        let jump = OffMeshLink3d {
            bidirectional: true,
            ..bridge(4.)
        };
        let first = grid.add_off_mesh_link(jump, 0.).unwrap();
        let second = grid
            .add_off_mesh_link(OffMeshLink3d { tag: 8, ..jump }, 0.)
            .unwrap();
        let reverse = grid.find_path(jump.end, jump.start, 0.).unwrap();
        assert_eq!(reverse.links()[0].id, first);
        let mut agent = NavAgent3d::default();
        agent.follow_path(reverse);
        let mid = agent.advance_with_tiled(&grid, jump.end, 14.);
        let saved = agent.off_mesh_link_snapshot().unwrap();
        let mut gate = OffMeshLinkController3d::new(first);
        gate.set_progress(1.);
        assert!(gate.sync_tiled(&mut grid));
        assert!(!gate.sync_tiled(&mut grid));
        assert_eq!(
            grid.off_mesh_link_policy(first),
            Some(OffMeshLinkPolicy::Closed)
        );
        assert_eq!(
            grid.find_path(jump.end, jump.start, 0.).unwrap().links()[0].id,
            second
        );
        assert_eq!(agent.advance_with_tiled(&grid, mid, 4.), mid);
        assert_eq!(
            agent.resume_off_mesh_link_snapshot_on_tiled(&grid, saved),
            Err(NavQueryError::LinkUnavailable)
        );
        assert_eq!(agent.off_mesh_link_snapshot(), Some(saved));
        gate.set_progress(0.);
        assert!(gate.sync_tiled(&mut grid));
        assert_eq!(agent.advance_with_tiled(&grid, mid, 20.), jump.start);
    }

    #[test]
    fn tiled_link_swaps_are_atomic_and_source_anchors_survive_rebase() {
        use crate::NavLinkAnchor::World;
        let mut grid = islands();
        let first = bridge(4.002);
        let second = bridge(10.002);
        let a = grid.add_off_mesh_link(first, 0.).unwrap();
        let b = grid.add_off_mesh_link(second, 0.).unwrap();
        for (id, spec) in [(a, second), (b, first)] {
            grid.set_off_mesh_link_anchors(id, World(spec.start), World(spec.end));
        }
        assert!(grid.update_link_anchors(|_, _| None));
        for delta in [DVec3::Z * 16_777_216., DVec3::ZERO] {
            grid.set_source_to_local(delta);
            assert!(!grid.update_link_anchors(|_, _| None));
        }
        for (id, spec) in [(a, second), (b, first)] {
            assert_eq!(
                grid.find_path(spec.start, spec.end, 0.).unwrap().links()[0].id,
                id
            );
        }
    }

    #[test]
    fn tiled_linear_uses_live_landing_and_preserves_explicit_corridor() {
        use crate::NavLinkAnchor::World;
        let mut grid = islands();
        let jump = bridge(4.);
        let id = grid.add_off_mesh_link(jump, 0.).unwrap();
        grid.set_off_mesh_link_anchors(id, World(jump.start), World(jump.end));
        grid.update_link_anchors(|_, _| None);
        let goal = jump.end + Vec3::X * 5.;
        let path = grid.find_path(jump.start, goal, 0.).unwrap();
        let mut manual = NavAgent3d::default();
        manual.follow_path(path.clone());
        let mid = manual.advance_with_tiled(&grid, jump.start, 10.);
        let mut fixed = manual.clone();
        let cursor = fixed.landing_cursor().unwrap();
        fixed.commit_travel(jump.end.as_dvec3(), None);
        assert_eq!(fixed.corridor, cursor);
        assert_eq!(fixed.remaining(), [goal]);
        assert_eq!(manual.advance_with_tiled(&grid, mid, 30.), goal);
        assert_eq!(manual.corridor, cursor);
        let mut shifted = NavAgent3d::default();
        shifted.follow_path(path);
        assert_eq!(shifted.advance_with_tiled(&grid, jump.start, 10.), mid);
        let live = jump.end + Vec3::Z;
        grid.set_off_mesh_link_anchors(id, World(jump.start), World(live));
        grid.update_link_anchors(|_, _| None);
        assert_eq!(shifted.advance_with_tiled(&grid, mid, 30.), live);
        assert_eq!(shifted.path_status(), crate::NavPathStatus::Invalidated);
    }

    #[test]
    fn closed_external_tiled_crossing_can_cancel_at_grounded_launch() {
        let mut grid = islands();
        let jump = bridge(4.);
        let id = grid.add_off_mesh_link(jump, 0.).unwrap();
        grid.set_off_mesh_link_kind(id, crate::NavTraversalKind::Jump);
        let mut agent = NavAgent3d::default();
        agent.follow_path(grid.find_path(jump.start, jump.end, 0.).unwrap());
        assert_eq!(agent.advance_with_tiled(&grid, jump.start, 1.), jump.start);
        let apex = jump.start.midpoint(jump.end) + Vec3::Y * 5.;
        agent
            .submit_traversal_progress_on_tiled(&grid, id, 0.5, apex)
            .unwrap();
        grid.set_off_mesh_link_policy(id, crate::OffMeshLinkPolicy::Closed);
        let mut budget = RepathBudget::default();
        assert!(
            agent
                .prepare(
                    &NavMesh3dQuery::default(),
                    Some(&grid),
                    grid.filter(),
                    apex,
                    0.05,
                    &mut budget.request(Entity::PLACEHOLDER)
                )
                .is_none()
        );
        assert_eq!(agent.cancel_traversal(), Some(jump.start));
    }
}
