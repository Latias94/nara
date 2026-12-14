use crate::nonnegative;

use std::sync::Arc;

use glam::DVec3;
use nara_core::Vec3;

use crate::{NavMesh3dQuery, NavQueryFilter, RepathBudget, TiledNavMesh3d};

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
        budget: &mut RepathBudget,
    ) -> Option<Steering> {
        if let Some((expected, cursor)) = self.external_step.take()
            && waypoint_reached(expected, position.as_dvec3())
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
                return None;
            }
        }
        let position = self.precise_position(position);
        self.consume_waypoints(position);
        let target = self.remaining().first()?.as_dvec3();
        let speed = nonnegative(self.speed);
        if speed == 0.0 {
            return None;
        }

        let travel = if self.next == 0 {
            Travel::Approach
        } else if self.path.as_ref().is_some_and(|path| {
            path.links()
                .binary_search_by_key(&(self.next - 1), |link| link.start_index)
                .is_ok()
        }) {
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
        let change = acceleration * dt;
        let preferred = (current + (requested - current).clamp(-change, change))
            .min(speed)
            .min(distance / dt);
        Some(Steering {
            target,
            preferred: heading * preferred,
            desired: heading * requested,
            travel,
        })
    }

    pub(super) fn commit_travel(
        &mut self,
        travel: Travel,
        from: DVec3,
        to: DVec3,
        corridor: Option<CorridorCursor>,
    ) {
        if let Some(cursor) = corridor {
            self.corridor = cursor;
        }
        self.traversing_link = travel == Travel::Link && (self.traversing_link || from != to);
        self.consume_waypoints(to);
    }

    fn consume_waypoints(&mut self, position: DVec3) {
        while self.remaining().first().is_some_and(|point| {
            waypoint_reached(*point, position)
                && (self.remaining().len() > 1
                    || self
                        .path
                        .as_ref()
                        .and_then(|path| path.tiled_corridor())
                        .is_none_or(|corridor| corridor.at_goal(self.corridor)))
        }) {
            self.next += 1;
            self.traversing_link = false;
        }
    }

    fn update_plan(
        &mut self,
        nav: &NavMesh3dQuery,
        filter: &NavQueryFilter,
        position: Vec3,
        goal: Vec3,
        budget: &mut RepathBudget,
    ) {
        if self.traversing_link
            && self
                .path
                .as_ref()
                .is_some_and(|path| nav.path_uses_current_surface(path))
        {
            return;
        }
        let plan = match &self.plan {
            Some(PlanStamp::Standalone(plan)) => Some(plan),
            _ => None,
        };
        let revised = plan.is_none_or(|plan| !Arc::ptr_eq(&plan.revision, nav.revision()));
        let carve_changed =
            plan.is_none_or(|plan| !Arc::ptr_eq(&plan.surface_revision, nav.carve_revision()));
        let changed = revised || carve_changed;
        let invalid = changed
            && self
                .path
                .as_ref()
                .is_some_and(|path| !nav.route_is_open(path, self.next, position, filter));
        let has_mesh = nav.mesh().is_some();
        let replan = plan.is_none_or(|plan| {
            plan.waiting_for_surface
                || plan.area_mask != self.area_mask
                || canonical_f32_bits(plan.max_snap_distance)
                    != canonical_f32_bits(self.max_snap_distance)
                || (self.auto_repath
                    && (!plan.auto_repath
                        || revised
                        || invalid
                        || (carve_changed && (self.partial || self.path.is_none()))))
                || (!plan.has_mesh && has_mesh)
        });
        let mut waiting_for_surface = false;
        if replan {
            self.reset_route();
            if has_mesh {
                waiting_for_surface =
                    !nav.can_project_start(position, self.max_snap_distance, filter);
                if !waiting_for_surface {
                    if !budget.take() {
                        self.plan = None;
                        return;
                    }
                    if let Some(result) = nav.find_path_with_options(
                        position,
                        goal,
                        self.max_snap_distance,
                        filter,
                        true,
                    ) {
                        self.path = Some(result.path);
                        self.partial = result.is_partial;
                    }
                }
            }
        } else if invalid {
            self.reset_route();
        }
        if replan || changed {
            self.plan = Some(PlanStamp::Standalone(StandalonePlan {
                revision: Arc::clone(nav.revision()),
                surface_revision: Arc::clone(nav.carve_revision()),
                has_mesh,
                area_mask: self.area_mask,
                max_snap_distance: self.max_snap_distance,
                auto_repath: self.auto_repath,
                waiting_for_surface,
            }));
        } else if let Some(PlanStamp::Standalone(stamp)) = self.plan.as_mut() {
            stamp.auto_repath = self.auto_repath;
        }
    }

    fn update_tiled_plan(
        &mut self,
        nav: &TiledNavMesh3d,
        filter: &NavQueryFilter,
        position: Vec3,
        goal: Vec3,
        budget: &mut RepathBudget,
    ) {
        let mut plan = if let Some(PlanStamp::Tiled(plan)) = self.plan.take() {
            plan
        } else {
            self.reset_route();
            TiledPlan {
                identity: Arc::clone(nav.identity()),
                filter_revision: Arc::clone(nav.filter_revision()),
                surface_revision: nav.surface_revision(),
                surface_publication: Arc::clone(nav.surface_publication()),
                area_mask: self.area_mask,
                max_snap_distance: self.max_snap_distance,
                auto_repath: self.auto_repath,
                watch: SearchWatch::default(),
                needs_search: true,
                waiting_for_surface: false,
            }
        };
        let scene_changed = !Arc::ptr_eq(&plan.identity, nav.identity());
        let filter_changed = !Arc::ptr_eq(&plan.filter_revision, nav.filter_revision())
            || plan.area_mask != self.area_mask;
        let snap_changed = canonical_f32_bits(plan.max_snap_distance)
            != canonical_f32_bits(self.max_snap_distance);
        let revision_changed = plan.surface_revision != nav.surface_revision();
        let publication_changed =
            !Arc::ptr_eq(&plan.surface_publication, nav.surface_publication());
        let changed = scene_changed || filter_changed || revision_changed || publication_changed;
        let invalid = changed
            && self
                .path
                .as_ref()
                .is_some_and(|path| !nav.remaining_is_open(path, self.corridor, filter));
        if invalid || scene_changed {
            self.reset_route();
        }
        if self.auto_repath {
            plan.needs_search |= invalid
                || scene_changed
                || filter_changed
                || snap_changed
                || (!plan.auto_repath && self.path.is_none())
                || (self.path.is_none()
                    && (publication_changed && !revision_changed
                        || nav.changed_since(plan.surface_revision, |coord| {
                            plan.watch.observes(coord)
                        })));
        }
        if plan.needs_search || plan.waiting_for_surface {
            plan.waiting_for_surface =
                !nav.can_project_start(position, self.max_snap_distance, filter);
            plan.needs_search = !plan.waiting_for_surface;
            if plan.waiting_for_surface {
                self.reset_route();
                self.unreachable = true;
            } else if budget.take() {
                self.reset_route();
                plan.watch = SearchWatch::default();
                self.path = nav.find_path_observed(
                    position,
                    goal,
                    self.max_snap_distance,
                    filter,
                    Some(&mut plan.watch),
                );
                self.unreachable = self.path.is_none();
                plan.needs_search = false;
            }
        }
        plan.identity = Arc::clone(nav.identity());
        plan.filter_revision = Arc::clone(nav.filter_revision());
        plan.surface_revision = nav.surface_revision();
        plan.surface_publication = Arc::clone(nav.surface_publication());
        plan.area_mask = self.area_mask;
        plan.max_snap_distance = self.max_snap_distance;
        plan.auto_repath = self.auto_repath;
        self.plan = Some(PlanStamp::Tiled(plan));
    }

    pub(super) fn invalidate_tiled_route(&mut self) {
        self.reset_route();
        if let Some(PlanStamp::Tiled(plan)) = &mut self.plan {
            plan.needs_search = self.auto_repath;
        }
    }
}

fn canonical_f32_bits(value: f32) -> u32 {
    if value == 0.0 { 0 } else { value.to_bits() }
}

fn waypoint_reached(waypoint: Vec3, position: DVec3) -> bool {
    waypoint.as_dvec3().distance_squared(position) <= WAYPOINT_TOLERANCE.powi(2)
}

#[cfg(test)]
mod tests {
    use nara_core::Vec2;

    use super::*;
    use crate::{NavMesh3dAsset, NavMeshTile3d, NavTileCoord};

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
                    agent.update_tiled_plan(grid, &filter, start, goal, budget);
                } else {
                    agent.update_plan(&query, &filter, start, goal, budget);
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
            let capacity = budget.remaining;
            plan(&mut agent, &mut budget);
            assert_eq!(budget.remaining, capacity);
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
        let capacity = budget.remaining;
        agent.update_tiled_plan(&nav, &filter, start, goal, &mut budget);
        assert!(agent.is_unreachable());
        assert_eq!(budget.remaining, capacity - 1);

        for tick in 2..=5 {
            budget.begin_tick(tick);
            insert_flat_tile(&mut nav, NavTileCoord::new(200, tick as i32));
            agent.update_tiled_plan(&nav, &filter, start, goal, &mut budget);
            assert!(agent.is_unreachable());
            assert_eq!(budget.remaining, capacity);
        }
        insert_flat_tile(&mut nav, NavTileCoord::new(1, 0));
        agent.update_tiled_plan(&nav, &filter, start, goal, &mut budget);
        assert!(agent.has_path());
        assert_eq!(budget.remaining, capacity - 1);
    }
}
