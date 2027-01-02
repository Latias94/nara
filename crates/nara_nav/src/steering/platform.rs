//! Passenger state is relative to the deck. The crowd sees world velocities.
use super::NavAgent3d;
use crate::{
    NavMesh3dQuery,
    query::{from_h, to_h},
};
use glam::DVec3;
use hodox::{IslandPose3d, identity::SurfaceKey};
use hodox_avoid::{platform_local_velocity, platform_world_velocity, verim::Vec3};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Passenger {
    pub key: SurfaceKey,
    pub pose: IslandPose3d,
    pub local_velocity: Vec3,
}
#[derive(Clone, Copy, Debug)]
pub(super) struct Platform {
    linear: Vec3,
    angular: f32,
    arm: Vec3,
    yaw: f32,
}
fn narrow(p: DVec3) -> Vec3 {
    Vec3::new(p.x as f32, p.y as f32, p.z as f32)
}
impl Platform {
    pub fn world(self, relative: Vec3) -> DVec3 {
        let velocity =
            platform_world_velocity(self.linear, self.angular, self.arm, self.yaw, relative);
        glam::Vec3::new(velocity.x, velocity.y, velocity.z).as_dvec3()
    }
    pub fn local(self, world: DVec3) -> Vec3 {
        platform_local_velocity(self.linear, self.angular, self.arm, self.yaw, narrow(world))
    }
}
#[derive(Clone, Copy, Debug)]
pub(super) struct CarryOutcome {
    pub position: glam::Vec3,
    pub platform: Option<Platform>,
    delta: Option<(IslandPose3d, IslandPose3d, DVec3)>,
}

impl CarryOutcome {
    pub(super) fn unchanged(position: glam::Vec3) -> Self {
        Self {
            position,
            platform: None,
            delta: None,
        }
    }

    pub(super) fn carry_point(self, world: DVec3) -> DVec3 {
        let Some((old, pose, source_to_local)) = self.delta else {
            return world;
        };
        from_h(pose.local_to_world(old.world_to_local(to_h(world - source_to_local))))
            + source_to_local
    }
}

impl NavAgent3d {
    pub(super) fn carry(
        &mut self,
        nav: &NavMesh3dQuery,
        position: glam::Vec3,
        dt: f64,
        external_edit: bool,
    ) -> CarryOutcome {
        let Some(key) = self
            .current_face
            .filter(|k| k.island.0 != 0 && self.resumed.is_none())
        else {
            self.passenger = None;
            return CarryOutcome::unchanged(position);
        };
        let view = nav.view();
        let Some(record) = view
            .island(key.island)
            .filter(|r| r.incarnation == key.incarnation)
        else {
            self.passenger = None;
            return CarryOutcome::unchanged(position);
        };
        let pose = record.pose;
        let previous = self
            .passenger
            .filter(|s| s.key.island == key.island && s.key.incarnation == key.incarnation);
        let old = previous.map_or(pose, |s| s.pose);
        let point = to_h(self.precise_position(position) - nav.source_to_local());
        if external_edit {
            // Transform mode receives impulses in the prior deck frame before carry();
            // Velocity mode owns the world pose in the live deck frame.
            let frame = if self.motion_mode == crate::MotionMode::Transform {
                old
            } else {
                pose
            };
            let local = frame.world_to_local(point);
            let tol = 0.001_f64
                .max(f64::from(position.abs().max_element()) * (2.0 * f64::from(f32::EPSILON)));
            let extents = hodox::verim::DVec3::splat(tol);
            let all = nav.runtime.filter(&crate::NavQueryFilter::default());
            let on_deck = view
                .query()
                .nearest_surface_on_island(key.island, local, extents, all)
                .is_some_and(|hit| hit.distance_squared <= tol * tol);
            if !on_deck {
                self.passenger = None;
                self.current_face = None;
                self.motion_remainder = None;
                if self.has_path() {
                    self.failed_step();
                }
                return CarryOutcome::unchanged(position);
            }
        }
        let carried = if pose == old {
            point
        } else {
            pose.local_to_world(old.world_to_local(point))
        };
        let yaw = pose.yaw_rad - old.yaw_rad;
        let platform = Platform {
            linear: narrow(from_h(pose.translation - old.translation) / dt),
            angular: (((yaw + std::f64::consts::PI).rem_euclid(std::f64::consts::TAU)
                - std::f64::consts::PI)
                / dt) as f32,
            arm: narrow(from_h(carried - pose.translation)),
            yaw: pose.yaw_rad as f32,
        };
        self.passenger = Some(Passenger {
            key,
            pose,
            local_velocity: previous.map_or(Vec3::ZERO, |s| s.local_velocity),
        });
        let delta = (pose != old).then_some((old, pose, nav.source_to_local()));
        if pose == old || self.motion_mode != crate::MotionMode::Transform {
            return CarryOutcome {
                position,
                platform: Some(platform),
                delta,
            };
        }
        if self.has_path()
            && let Some(path) = self.path.as_ref()
            && let Some(refreshed) = nav.pull_funnel(path)
        {
            self.next = usize::from(refreshed.points().len() > 1);
            self.path = Some(refreshed);
        }
        let exact = from_h(carried) + nav.source_to_local();
        let published = exact.as_vec3();
        self.motion_remainder = Some((published, exact - published.as_dvec3()));
        CarryOutcome {
            position: published,
            platform: Some(platform),
            delta,
        }
    }
}
