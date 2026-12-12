use std::sync::Arc;

use glam::DVec2;
use nara_core::Vec2;
use nara_ecs::{Component, SystemSet};
use nara_scene::spatial::Transform2d;

use crate::{NavAreaMask, NavMesh2dQuery, NavPath2d, NavQueryFilter, steering::nonnegative};

mod simulation;
pub(crate) use simulation::update;

/// Runs planning and motion in `FixedUpdateSet::Simulate`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, SystemSet)]
pub struct Nav2dUpdateSet;

/// An avoidance disc centered on the entity's world-space XY position.
#[derive(Clone, Copy, Debug, PartialEq, Component)]
#[require(Transform2d)]
pub struct NavObstacle2d {
    pub radius: f32,
    pub enabled: bool,
}

impl Default for NavObstacle2d {
    fn default() -> Self {
        Self {
            radius: 12.0,
            enabled: true,
        }
    }
}

impl NavObstacle2d {
    #[must_use]
    pub const fn with_radius(mut self, radius: f32) -> Self {
        self.radius = radius;
        self
    }

    #[must_use]
    pub const fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }
}

/// A manual waypoint cursor or an autonomous world-space XY agent.
/// Length defaults are sized for games using one scene unit per pixel.
#[derive(Debug, Component)]
#[require(Transform2d)]
pub struct NavAgent2d {
    pub speed: f32,
    pub acceleration: f32,
    /// Distance to the final waypoint at which the agent reports arrival.
    pub arrival_distance: f32,
    pub radius: f32,
    pub area_mask: NavAreaMask,
    pub max_snap_distance: f32,
    pub auto_repath: bool,
    pub auto_move_transform: bool,
    pub enabled: bool,
    pub neighbor_distance: f32,
    pub time_horizon: f32,
    pub avoidance_priority: u8,
    path: Option<NavPath2d>,
    next: usize,
    target: Option<Vec2>,
    plan: Option<Plan>,
    partial: bool,
    velocity: Vec2,
    desired_velocity: Vec2,
    motion_remainder: Option<(Vec2, DVec2)>,
}

#[derive(Debug)]
struct Plan {
    generation: Arc<()>,
    area_mask: NavAreaMask,
    snap: f32,
    auto_repath: bool,
}

#[derive(Clone, Copy)]
struct Travel {
    preferred: DVec2,
    desired: DVec2,
    distance: f64,
    approach: bool,
    crossing: bool,
}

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
            auto_move_transform: false,
            enabled: true,
            neighbor_distance: 96.0,
            time_horizon: 2.0,
            avoidance_priority: 50,
            path: None,
            next: 0,
            target: None,
            plan: None,
            partial: false,
            velocity: Vec2::ZERO,
            desired_velocity: Vec2::ZERO,
            motion_remainder: None,
        }
    }
}

impl NavAgent2d {
    #[must_use]
    pub fn autonomous(target: Vec2) -> Self {
        let mut agent = Self::default().with_auto_move(true);
        agent.set_target(target);
        agent
    }

    /// Sets the route goal without changing who applies the solved movement.
    pub fn set_target(&mut self, target: Vec2) {
        if !target.is_finite() {
            self.clear_target();
            return;
        }
        if self.target != Some(target) {
            self.clear();
            self.target = Some(target);
        }
    }

    pub fn clear_target(&mut self) {
        if self.target.is_some() {
            self.clear();
        }
    }

    pub fn clear(&mut self) {
        self.target = None;
        self.plan = None;
        self.reset_route();
        self.velocity = Vec2::ZERO;
        self.desired_velocity = Vec2::ZERO;
    }

    /// Installs a route for manual advancement or fixed-step steering with auto move enabled.
    /// Use a path from the active [`NavMesh2dQuery`] so movement stays on its walkable surface.
    pub fn set_path(&mut self, path: NavPath2d) {
        self.clear();
        self.path = Some(path);
    }

    #[must_use]
    pub fn target(&self) -> Option<Vec2> {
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
        self.partial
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
        self.path
            .as_ref()
            .map_or(&[], |path| &path.points()[self.next..])
    }

    #[must_use]
    pub fn remaining_distance(&self, position: Vec2) -> f32 {
        self.remaining()
            .iter()
            .fold((0.0, position.as_dvec2()), |(distance, from), &point| {
                let point = point.as_dvec2();
                (distance + from.distance(point), point)
            })
            .0 as f32
    }

    /// Advances the cursor by up to `distance` units. The caller applies the returned position.
    #[must_use]
    pub fn advance(&mut self, mut position: Vec2, distance: f32) -> Vec2 {
        if !position.is_finite() || !distance.is_finite() || distance <= 0.0 {
            return position;
        }
        let mut budget = f64::from(distance);
        while let Some(&waypoint) = self.remaining().first() {
            let offset = waypoint.as_dvec2() - position.as_dvec2();
            let distance = offset.length();
            if distance > budget {
                return (position.as_dvec2() + offset * (budget / distance)).as_vec2();
            }
            budget -= distance;
            self.next += 1;
            position = waypoint;
        }
        position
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
    pub fn with_auto_move(mut self, enabled: bool) -> Self {
        self.auto_move_transform = enabled;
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
        self.path = None;
        self.next = 0;
        self.partial = false;
        self.motion_remainder = None;
    }

    fn is_crossing(&self) -> bool {
        self.next.checked_sub(1).is_some_and(|index| {
            self.path.as_ref().is_some_and(|path| {
                path.links()
                    .binary_search_by_key(&index, |link| link.start_index)
                    .is_ok()
            })
        })
    }

    fn consume_waypoints(&mut self, position: DVec2) {
        while let Some(&target) = self.remaining().first() {
            let tolerance = if self.remaining().len() == 1 && self.next != 0 && !self.is_crossing()
            {
                nonnegative(self.arrival_distance)
            } else {
                // Interior corners and link takeoffs stay on the route even with a wide
                // arrival threshold. Only admit the rounding of world-space poses here.
                f64::from(target.abs().max_element()) * f64::from(f32::EPSILON) * 2.0
            };
            if target.as_dvec2().distance(position) > tolerance {
                break;
            }
            self.next += 1;
        }
    }

    fn refresh_plan(
        &mut self,
        nav: &NavMesh2dQuery,
        filter: &NavQueryFilter,
        position: Vec2,
        target: Vec2,
    ) {
        let snap = nonnegative(self.max_snap_distance) as f32;
        let changed = self.plan.as_ref().is_none_or(|plan| {
            !Arc::ptr_eq(&plan.generation, nav.generation())
                || plan.area_mask != self.area_mask
                || plan.snap != snap
                || (!plan.auto_repath && self.auto_repath)
        });
        if changed {
            let replan = self.plan.is_none() || self.auto_repath;
            self.reset_route();
            if replan
                && let Some(result) =
                    nav.find_path_with_options(position, target, snap, filter, true)
            {
                self.path = Some(result.path);
                self.partial = result.is_partial;
            }
            // Stay unstamped until the first mesh arrives, even when auto_repath is disabled.
            self.plan = nav.mesh().map(|_| Plan {
                generation: Arc::clone(nav.generation()),
                area_mask: self.area_mask,
                snap,
                auto_repath: self.auto_repath,
            });
        }
        if let Some(plan) = self.plan.as_mut() {
            plan.auto_repath = self.auto_repath;
        }
    }

    fn prepare(
        &mut self,
        nav: &NavMesh2dQuery,
        filter: &NavQueryFilter,
        position: Vec2,
        dt: f64,
    ) -> Option<Travel> {
        if let Some(target) = self.target {
            self.refresh_plan(nav, filter, position, target);
        }
        let position = self.precise_position(position);
        if self.target.is_none() {
            let path = self.path.as_ref()?;
            if !nav.is_path_current(path)
                || self.next == 0
                    && path.points()[0].as_dvec2().distance(position)
                        > nonnegative(self.max_snap_distance)
            {
                return None;
            }
        }
        self.consume_waypoints(position);
        let waypoint = self.remaining().first()?.as_dvec2();
        let offset = waypoint - position;
        let distance = offset.length();
        let direction = offset / distance;
        let speed = nonnegative(self.speed);
        if speed == 0.0 {
            return None;
        }
        let desired = speed.min(distance / dt);
        let acceleration = nonnegative(self.acceleration);
        let current = self.velocity.as_dvec2().dot(direction).max(0.0);
        let preferred = if acceleration > 0.0 {
            let change = acceleration * dt;
            (current + (desired - current).clamp(-change, change))
                .min(speed)
                .min(distance / dt)
        } else {
            desired
        };
        Some(Travel {
            preferred: direction * preferred,
            desired: direction * desired,
            distance,
            approach: self.next == 0,
            crossing: self.is_crossing(),
        })
    }

    fn precise_position(&self, position: Vec2) -> DVec2 {
        position.as_dvec2()
            + self
                .motion_remainder
                .map_or(DVec2::ZERO, |(_, remainder)| remainder)
    }
}
