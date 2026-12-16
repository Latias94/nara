use crate::{nonnegative, velocity_step};

use std::sync::Arc;

use glam::DVec3;
use nara_core::Vec3;

use crate::{
    NavMesh3dQuery, NavQueryFilter, TiledNavMesh3d,
    repath::{Invalidation, RepathPolicy, RepathRequest},
};

use crate::tiled::query::{CorridorCursor, SearchWatch};

use super::{NavAgent3d, PlanStamp, StandalonePlan, TiledPlan};

const WAYPOINT_TOLERANCE: f64 = 0.0001;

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
        if let Some(target) = self.destination() {
            if let Some(tiled) = tiled {
                self.update_tiled_plan(tiled, filter, position, target, budget);
            } else {
                self.update_plan(nav, filter, position, target, budget);
            }
        } else {
            let path = self.path.as_ref()?;
            let open = if let Some(tiled) = tiled {
                tiled.remaining_is_open(path, self.corridor, filter)
            } else {
                nav.route_is_open(path, self.next, position, filter)
            };
            if !open {
                self.invalidated = true;
                return None;
            }
            self.invalidated = false;
        }
        let position = self.precise_position(position);
        self.consume_waypoints(position);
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
            && distance > f64::from(self.max_snap_distance).max(WAYPOINT_TOLERANCE)
        {
            if self.target.is_some() {
                self.invalidate_tiled_route();
            } else {
                self.invalidated = true;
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

    fn link_entry(&self) -> Option<DVec3> {
        let index = self.next.checked_sub(1)?;
        let path = self.path.as_ref()?;
        path.links()
            .binary_search_by_key(&index, |link| link.start_index)
            .ok()?;
        path.waypoint(index)
    }

    pub(super) fn commit_travel(&mut self, to: DVec3, corridor: Option<CorridorCursor>) {
        if let Some(cursor) = corridor {
            self.corridor = cursor;
        }
        self.consume_waypoints(to);
    }

    fn consume_waypoints(&mut self, position: DVec3) {
        while self.next_waypoint().is_some_and(|point| {
            waypoint_reached(point, position)
                && (self.remaining().len() > 1
                    || self
                        .path
                        .as_ref()
                        .and_then(|path| path.tiled_corridor())
                        .is_none_or(|corridor| corridor.at_goal(self.corridor)))
        }) {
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
        goal: Vec3,
        budget: &mut RepathRequest<'_>,
    ) {
        let plan = match &self.plan {
            Some(PlanStamp::Standalone(plan)) => Some(plan),
            _ => None,
        };
        let revised = plan.is_none_or(|plan| !Arc::ptr_eq(&plan.revision, nav.revision()));
        let carve_changed =
            plan.is_none_or(|plan| !Arc::ptr_eq(&plan.surface_revision, nav.carve_revision()));
        let removed =
            plan.is_none_or(|p| !Arc::ptr_eq(&p.removal_revision, nav.removal_revision()));
        let policy = self.policy();
        let (previous, waiting) = self.previous_request();
        let changed =
            revised || carve_changed || previous.is_some_and(|p| p.area_mask != policy.area_mask);
        let invalid = self.path.as_ref().is_some_and(|path| {
            if changed {
                !nav.route_is_open(path, self.next, position, filter)
            } else {
                removed && !nav.remaining_links_open(path, self.next, filter)
            }
        });
        let replan = budget
            .reason(
                policy,
                Invalidation {
                    previous,
                    surface_changed: revised
                        || (carve_changed && (self.partial || self.path.is_none())),
                    invalid,
                    waiting,
                },
            )
            .is_some();
        if invalid {
            // A gap can be wider than the snap radius. Retreat to the entry, never project
            // forward across a missing link. Keep the anchor through budget deferrals.
            let entry = self.link_entry();
            self.reset_route();
            self.return_anchor = entry;
            self.invalidated = !replan;
        }
        let mut waiting_for_surface = false;
        if replan {
            // A valid crossing has no guaranteed start projection until landing.
            if self.link_entry().is_some() {
                return;
            }
            if !budget.take() {
                if self.path.is_none() {
                    self.plan = None;
                }
                return;
            }
            let start = self.return_anchor.map_or(position, DVec3::as_vec3);
            if let Some(result) =
                nav.find_path_with_options(start, goal, self.max_snap_distance, filter, true)
                && (!result.is_partial || self.partial || self.path.is_none())
            {
                self.reset_route();
                self.path = Some(result.path);
                self.partial = result.is_partial;
            } else if self.path.is_none() {
                self.invalidated = false;
                waiting_for_surface = !nav.can_project_start(start, self.max_snap_distance, filter);
            }
        }
        if replan || changed || removed {
            self.plan = Some(PlanStamp::Standalone(StandalonePlan {
                revision: Arc::clone(nav.revision()),
                removal_revision: Arc::clone(nav.removal_revision()),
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
        goal: Vec3,
        budget: &mut RepathRequest<'_>,
    ) {
        let policy = self.policy();
        let (previous, waiting) = self.previous_request();
        let switched = matches!(self.plan, Some(PlanStamp::Standalone(_)));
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
        let invalid = changed
            && self
                .path
                .as_ref()
                .is_some_and(|path| !nav.remaining_is_open(path, self.corridor, filter));
        if invalid {
            self.reset_route();
            self.invalidated = true;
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
            let path = nav.find_path_observed(
                position,
                goal,
                self.max_snap_distance,
                filter,
                Some(&mut plan.watch),
            );
            if path.is_some() || self.path.is_none() {
                self.reset_route();
                self.path = path;
                self.unreachable = self.path.is_none();
                plan.waiting_for_surface = self.unreachable
                    && !nav.can_project_start(position, self.max_snap_distance, filter);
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
        self.invalidated = true;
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
                goal,
                &mut budget.request(Entity::PLACEHOLDER),
            );
        };
        budget.begin_tick(1);
        plan(&mut agent, &nav, &mut budget);
        assert_eq!(agent.path_status(), NavPathStatus::WaitingForSurface);
        insert_flat_tile(&mut nav, NavTileCoord::new(0, 0));
        budget.begin_tick(2);
        while budget.request(Entity::PLACEHOLDER).take() {}
        plan(&mut agent, &nav, &mut budget);
        assert_eq!(agent.path_status(), NavPathStatus::Pending);
        budget.begin_tick(3);
        plan(&mut agent, &nav, &mut budget);
        assert_eq!(agent.path_status(), NavPathStatus::Following);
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
                        goal,
                        &mut budget.request(Entity::PLACEHOLDER),
                    );
                } else {
                    agent.update_plan(
                        &query,
                        &filter,
                        start,
                        goal,
                        &mut budget.request(Entity::PLACEHOLDER),
                    );
                }
            };
            agent.max_snap_distance = 0.0;
            budget.begin_tick(1);
            plan(&mut agent, &mut budget);
            assert!(agent.has_path());
            #[cfg(feature = "rollback")]
            let saved = agent.clone();

            agent.max_snap_distance = -0.0;
            budget.begin_tick(2);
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
        budget.begin_tick(1);
        let before = budget.attempts;
        agent.update_tiled_plan(
            &nav,
            &filter,
            start,
            goal,
            &mut budget.request(Entity::PLACEHOLDER),
        );
        assert!(agent.is_unreachable());
        assert_eq!(budget.attempts, before + 1);

        for tick in 2..=5 {
            budget.begin_tick(tick);
            insert_flat_tile(&mut nav, NavTileCoord::new(200, tick as i32));
            agent.update_tiled_plan(
                &nav,
                &filter,
                start,
                goal,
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
            goal,
            &mut budget.request(Entity::PLACEHOLDER),
        );
        assert!(agent.has_path());
        assert_eq!(budget.attempts, before + 1);
    }
}
