use std::sync::Arc;

use glam::DVec3;
use nara_core::Vec3;

use crate::{NavMeshQuery, NavQueryFilter};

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
        filter: &NavQueryFilter,
        position: Vec3,
        dt: f64,
    ) -> Option<Steering> {
        let target = self.target?;
        self.update_plan(nav, filter, position, target);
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
        let offset = target - position.as_dvec3();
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
            point.as_dvec3().distance_squared(position.as_dvec3()) <= WAYPOINT_TOLERANCE.powi(2)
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
        // Complete a committed off-mesh segment before consulting the new topology.
        if self.traversing_link {
            return;
        }
        let revised = self
            .plan
            .as_ref()
            .is_none_or(|plan| !Arc::ptr_eq(&plan.revision, nav.revision()));
        let carve_changed = self
            .plan
            .as_ref()
            .is_none_or(|plan| !Arc::ptr_eq(&plan.carve_revision, nav.carve_revision()));
        let changed = revised || carve_changed;
        let invalid = changed
            && self.path.as_ref().is_some_and(|path| {
                let same_asset = self
                    .plan
                    .as_ref()
                    .and_then(|plan| plan.asset.as_ref())
                    .zip(nav.asset())
                    .is_some_and(|(old, current)| Arc::ptr_eq(old, current));
                !same_asset || !nav.route_is_open(path, self.next, position, filter)
            });
        let replan = self.plan.as_ref().is_none_or(|plan| {
            plan.area_mask != self.area_mask
                || plan.max_snap_distance.to_bits() != self.max_snap_distance.to_bits()
                || (self.auto_repath
                    && (!plan.auto_repath
                        || revised
                        || invalid
                        || (carve_changed && (self.partial || self.path.is_none()))))
                || (plan.asset.is_none() && nav.asset().is_some())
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
                carve_revision: Arc::clone(nav.carve_revision()),
                asset: nav.asset().cloned(),
                area_mask: self.area_mask,
                max_snap_distance: self.max_snap_distance,
                auto_repath: self.auto_repath,
            });
        } else if let Some(stamp) = self.plan.as_mut() {
            stamp.auto_repath = self.auto_repath;
        }
    }
}

pub(super) fn nonnegative(value: f32) -> f64 {
    if value.is_finite() && value > 0.0 {
        f64::from(value)
    } else {
        0.0
    }
}
