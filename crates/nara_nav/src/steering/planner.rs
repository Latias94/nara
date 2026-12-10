use std::sync::Arc;

use glam::{DVec3, Vec3Swizzles};
use nara_core::Vec3;

use crate::{NavMeshQuery, NavQueryFilter, TiledNavMesh3d};

use super::{NavAgent3d, PlanStamp};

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
        nav: &NavMeshQuery,
        tiled: Option<&TiledNavMesh3d>,
        filter: &NavQueryFilter,
        position: Vec3,
        dt: f64,
    ) -> Option<Steering> {
        let target = self.target?;
        if let Some(tiled) = tiled {
            self.update_tiled_plan(tiled, filter, position, target);
        } else {
            self.update_plan(nav, filter, position, target);
        }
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
        let offset = if tiled.is_some() && travel == Travel::Surface {
            DVec3::new(
                target.x - f64::from(position.x),
                0.0,
                target.z - f64::from(position.z),
            )
        } else {
            target - position.as_dvec3()
        };
        let distance = offset.length();
        let heading = offset / distance;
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

    pub(super) fn commit_travel(&mut self, travel: Travel, from: Vec3, to: Vec3) {
        self.traversing_link = travel == Travel::Link && (self.traversing_link || from != to);
        self.consume_waypoints(to);
    }

    fn consume_waypoints(&mut self, position: Vec3) {
        while self.remaining().first().is_some_and(|point| {
            let distance = if self
                .path
                .as_ref()
                .is_some_and(|path| !path.tile_corridor().is_empty())
            {
                f64::from(point.xz().distance_squared(position.xz()))
            } else {
                point.as_dvec3().distance_squared(position.as_dvec3())
            };
            distance <= WAYPOINT_TOLERANCE.powi(2)
        }) {
            self.next += 1;
            self.traversing_link = false;
        }
    }

    fn update_plan(
        &mut self,
        nav: &NavMeshQuery,
        filter: &NavQueryFilter,
        position: Vec3,
        goal: Vec3,
    ) {
        if self.traversing_link
            && self
                .path
                .as_ref()
                .is_some_and(|path| nav.path_uses_current_surface(path))
        {
            return;
        }
        let revised = self
            .plan
            .as_ref()
            .is_none_or(|plan| !Arc::ptr_eq(&plan.revision, nav.revision()));
        let carve_changed = self
            .plan
            .as_ref()
            .is_none_or(|plan| !Arc::ptr_eq(&plan.surface_revision, nav.carve_revision()));
        let changed = revised || carve_changed;
        let invalid = changed
            && self
                .path
                .as_ref()
                .is_some_and(|path| !nav.route_is_open(path, self.next, position, filter));
        let has_mesh = nav.mesh().is_some();
        let replan = self.plan.as_ref().is_none_or(|plan| {
            plan.tiled
                || plan.area_mask != self.area_mask
                || plan.max_snap_distance.to_bits() != self.max_snap_distance.to_bits()
                || (self.auto_repath
                    && (!plan.auto_repath
                        || revised
                        || invalid
                        || (carve_changed && (self.partial || self.path.is_none()))))
                || (!plan.has_mesh && has_mesh)
        });
        if replan {
            self.reset_route();
            if let Some(result) =
                nav.find_path_with_options(position, goal, self.max_snap_distance, filter, true)
            {
                self.path = Some(result.path);
                self.partial = result.is_partial;
            }
        } else if invalid {
            self.reset_route();
        }
        if replan || changed {
            self.plan = Some(PlanStamp {
                revision: Arc::clone(nav.revision()),
                surface_revision: Arc::clone(nav.carve_revision()),
                tiled: false,
                has_mesh,
                area_mask: self.area_mask,
                max_snap_distance: self.max_snap_distance,
                auto_repath: self.auto_repath,
            });
        } else if let Some(stamp) = self.plan.as_mut() {
            stamp.auto_repath = self.auto_repath;
        }
    }

    fn update_tiled_plan(
        &mut self,
        nav: &TiledNavMesh3d,
        filter: &NavQueryFilter,
        position: Vec3,
        goal: Vec3,
    ) {
        let has_mesh = nav.tile_count() != 0;
        let invalid = self
            .path
            .as_ref()
            .is_some_and(|path| !nav.is_path_current(path));
        let replan = self.plan.as_ref().is_none_or(|plan| {
            !plan.tiled
                || plan.area_mask != self.area_mask
                || plan.max_snap_distance.to_bits() != self.max_snap_distance.to_bits()
                || (!plan.has_mesh && has_mesh)
                || (self.auto_repath
                    && (!plan.auto_repath
                        || invalid
                        || !Arc::ptr_eq(&plan.revision, nav.filter_revision())
                        || (self.path.is_none()
                            && !Arc::ptr_eq(&plan.surface_revision, nav.surface_revision()))))
        });
        if replan {
            self.reset_route();
            self.path = nav.find_path_with_filter(position, goal, self.max_snap_distance, filter);
            self.unreachable = has_mesh && self.path.is_none();
        } else if invalid {
            self.reset_route();
            self.unreachable = has_mesh;
        }
        if replan || invalid {
            self.plan = Some(PlanStamp {
                revision: Arc::clone(nav.filter_revision()),
                surface_revision: Arc::clone(nav.surface_revision()),
                tiled: true,
                has_mesh,
                area_mask: self.area_mask,
                max_snap_distance: self.max_snap_distance,
                auto_repath: self.auto_repath,
            });
        } else if let Some(stamp) = self.plan.as_mut() {
            stamp.auto_repath = self.auto_repath;
        }
    }
}

pub(crate) fn nonnegative(value: f32) -> f64 {
    if value.is_finite() && value > 0.0 {
        f64::from(value)
    } else {
        0.0
    }
}
