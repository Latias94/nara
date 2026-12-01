use nara_core::Vec3;
use nara_ecs::Component;

use crate::NavPath3d;

/// A reusable waypoint cursor for a fixed-step character, vehicle, or drone controller.
#[derive(Debug, Default, Component)]
pub struct NavAgent3d {
    path: Option<NavPath3d>,
    next: usize,
}

impl NavAgent3d {
    pub fn set_path(&mut self, path: NavPath3d) {
        self.path = Some(path);
        self.next = 0;
    }

    pub fn clear(&mut self) {
        self.path = None;
        self.next = 0;
    }

    /// Waypoints still to be reached, including the current target waypoint.
    #[must_use]
    pub fn remaining(&self) -> &[Vec3] {
        self.path
            .as_ref()
            .map_or(&[], |path| &path.points()[self.next..])
    }

    /// Advances by at most `distance` scene units, following turns even when a step spans
    /// several waypoints. The caller applies the result to its transform or motion controller.
    #[must_use]
    pub fn advance(&mut self, position: Vec3, distance: f32) -> Vec3 {
        self.follow(position, distance, None)
    }

    /// Advances in XZ, leaving the caller's ground height to its physics controller. At a
    /// waypoint, waits for the ground to come within `vertical_tolerance` before moving on.
    #[must_use]
    pub fn advance_xz(&mut self, position: Vec3, distance: f32, vertical_tolerance: f32) -> Vec3 {
        if !vertical_tolerance.is_finite() || vertical_tolerance < 0.0 {
            return position;
        }
        self.follow(position, distance, Some(vertical_tolerance))
    }

    fn follow(
        &mut self,
        mut position: Vec3,
        distance: f32,
        vertical_tolerance: Option<f32>,
    ) -> Vec3 {
        if !position.is_finite() || !distance.is_finite() || distance <= 0.0 {
            return position;
        }
        let mut distance = f64::from(distance);
        while let Some(&target) = self.remaining().first() {
            let waypoint = if vertical_tolerance.is_some() {
                target.with_y(position.y)
            } else {
                target
            };
            let offset = waypoint.as_dvec3() - position.as_dvec3();
            let remaining = offset.length();
            if distance < remaining {
                return (position.as_dvec3() + offset * (distance / remaining)).as_vec3();
            }
            position = waypoint;
            if vertical_tolerance.is_some_and(|tolerance| (target.y - position.y).abs() > tolerance)
            {
                break;
            }
            self.next += 1;
            distance -= remaining;
        }
        position
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::{NavMeshAsset, NavMeshQuery};

    #[test]
    fn extreme_finite_positions_advance_without_overflow_or_skipping_waypoints() {
        let mesh = NavMeshAsset::new(vec![Vec3::ZERO, Vec3::X, Vec3::Z], vec![[0, 1, 2]]).unwrap();
        let route = NavMeshQuery::new(Arc::new(mesh))
            .unwrap()
            .find_path(Vec3::ZERO, Vec3::X, 0.0)
            .unwrap();
        let start = Vec3::X * f32::MAX;
        let step = f32::MAX * 0.5;
        let mut agent = NavAgent3d::default();
        agent.set_path(route.clone());
        assert_eq!(agent.advance(start, step), Vec3::X * step);
        assert_eq!(agent.advance_xz(start, step, 0.1), Vec3::X * step);
        assert_eq!(agent.remaining(), route.points());
    }
}
