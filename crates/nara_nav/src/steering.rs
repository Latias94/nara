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
    pub fn advance(&mut self, mut position: Vec3, mut distance: f32) -> Vec3 {
        if !position.is_finite() || !distance.is_finite() || distance < 0.0 {
            return position;
        }
        while let Some(&target) = self.remaining().first() {
            let offset = target - position;
            let remaining = offset.length();
            if distance < remaining {
                return position + offset * (distance / remaining);
            }
            position = target;
            self.next += 1;
            distance -= remaining;
        }
        position
    }
}
