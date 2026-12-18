use std::ops::RangeInclusive;

use glam::{Mat3, Quat, Vec3};
use nara_ecs::Component;

use super::Spline3d;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SplineAdvanceResult {
    pub distance: f32,
    pub arrived: bool,
    pub wrapped: bool,
}

/// Arc-length cursor with signed speed in world units per second.
#[derive(Clone, Copy, Debug, PartialEq, Component)]
#[cfg_attr(feature = "schema", derive(nara_reflect::SchemaValue))]
pub struct SplineFollower3d {
    pub distance: f32,
    pub speed: f32,
    pub looping: bool,
    pub paused: bool,
    pub forward_axis: Vec3,
}

impl SplineFollower3d {
    #[must_use]
    pub fn new(speed: f32) -> Self {
        Self {
            distance: 0.0,
            speed,
            looping: false,
            paused: false,
            forward_axis: Vec3::X,
        }
    }

    #[must_use]
    pub fn with_distance(mut self, distance: f32) -> Self {
        self.distance = distance;
        self
    }

    #[must_use]
    pub fn with_looping(mut self, looping: bool) -> Self {
        self.looping = looping;
        self
    }

    #[must_use]
    pub fn paused(mut self) -> Self {
        self.paused = true;
        self
    }

    pub fn advance(&mut self, spline: &Spline3d, delta_seconds: f32) -> SplineAdvanceResult {
        self.advance_with_clearance(spline, delta_seconds, true, 0.0..=0.0)
    }

    /// Without clearance, stop at the first edge encountered, including across a loop
    /// seam. A cursor already inside holds its position. Manual pause is independent.
    pub fn advance_with_clearance(
        &mut self,
        spline: &Spline3d,
        delta_seconds: f32,
        clearance: bool,
        stop_range: RangeInclusive<f32>,
    ) -> SplineAdvanceResult {
        let length = f64::from(spline.total_length());
        let start = self.normalized(f64::from(self.distance), length);
        let mut next = start;
        if !self.paused && self.speed.is_finite() && delta_seconds.is_finite() {
            next += f64::from(self.speed) * f64::from(delta_seconds.max(0.0));
        }
        if !clearance && !stop_range.is_empty() {
            let low = f64::from(*stop_range.start()).max(0.0);
            let high = f64::from(*stop_range.end()).min(length);
            if low <= high {
                if (low..=high).contains(&start) {
                    next = start;
                } else if next > start {
                    if start < low {
                        next = next.min(low);
                    } else if self.looping {
                        next = next.min(length + low);
                    }
                } else if start > high {
                    next = next.max(high);
                } else if self.looping {
                    next = next.max(high - length);
                }
            }
        }
        self.distance = self.normalized(next, length) as f32;
        let end = if self.speed < 0.0 { 0.0 } else { length as f32 };
        SplineAdvanceResult {
            distance: self.distance,
            arrived: !self.looping && self.distance == end,
            wrapped: self.looping && !(0.0..length).contains(&next),
        }
    }

    fn normalized(&self, distance: f64, length: f64) -> f64 {
        if !distance.is_finite() || length <= 0.0 {
            0.0
        } else if self.looping {
            distance.rem_euclid(length)
        } else {
            distance.clamp(0.0, length)
        }
    }

    /// Aligns the local forward axis to the positive spline tangent. The transported
    /// frame supplies a stable normal where the up hint has no usable projection.
    #[must_use]
    pub fn sample_pose(&self, spline: &Spline3d, up: Vec3) -> (Vec3, Quat) {
        let distance = self.normalized(self.distance.into(), spline.total_length().into());
        let frame = spline.sample_frame(spline.distance_to_t(distance as f32));
        let tangent = frame.tangent;
        let rotation = match tangent.cross(up).try_normalize() {
            Some(side) => {
                let normal = side.cross(tangent);
                Quat::from_mat3(&Mat3::from_cols(tangent, normal, side)).normalize()
            }
            None => frame.rotation,
        };
        let forward = self.forward_axis.try_normalize().unwrap_or(Vec3::X);
        (
            frame.position,
            rotation * Quat::from_rotation_arc(forward, Vec3::X),
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CorridorGrant {
    LaneA,
    LaneB,
    Transitioning,
}

/// Exclusive clearances at opposite ends of a normalized actuator's travel.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CorridorInterlock {
    lane_a_max: f32,
    lane_b_min: f32,
    grant: CorridorGrant,
}

impl CorridorInterlock {
    #[must_use]
    pub fn new(lane_a_max: f32, lane_b_min: f32) -> Option<Self> {
        (0.0 <= lane_a_max && lane_a_max < lane_b_min && lane_b_min <= 1.0).then_some(Self {
            lane_a_max,
            lane_b_min,
            grant: CorridorGrant::Transitioning,
        })
    }

    /// An invalid reading or a position in the safety margin blocks both lanes.
    pub fn update(&mut self, progress: f32) -> CorridorGrant {
        self.grant = if (0.0..=self.lane_a_max).contains(&progress) {
            CorridorGrant::LaneA
        } else if (self.lane_b_min..=1.0).contains(&progress) {
            CorridorGrant::LaneB
        } else {
            CorridorGrant::Transitioning
        };
        self.grant
    }

    #[must_use]
    pub fn grant(&self) -> CorridorGrant {
        self.grant
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spline::CatmullRomKind;

    #[test]
    fn pause_clamp_reverse_and_loop() {
        let spline = Spline3d::default();
        let mut follower = SplineFollower3d::new(1.0).with_distance(0.5).paused();
        assert_eq!(follower.advance(&spline, 1.0).distance, 0.5);
        follower.paused = false;
        assert!(follower.advance(&spline, 2.0).arrived);
        assert_eq!(follower.distance, 1.0);
        follower.speed = -1.0;
        assert!(follower.advance(&spline, 2.0).arrived);
        follower.looping = true;
        assert!(follower.advance(&spline, 2.25).wrapped);
        assert_eq!(follower.distance, 0.75);
        let ring = Spline3d::try_catmull_rom(
            [Vec3::ZERO, Vec3::X, Vec3::Z],
            CatmullRomKind::Chordal,
            true,
        )
        .unwrap();
        let mut cursor = SplineFollower3d::new(ring.total_length()).with_looping(true);
        assert!(cursor.advance(&ring, 1.0).wrapped);
        assert_eq!(cursor.distance, 0.0);
    }

    #[test]
    fn coincident_points_are_rejected_and_short_vertical_poses_are_finite() {
        let vertical = |height| {
            Spline3d::try_catmull_rom(
                [Vec3::ZERO, Vec3::Y * height],
                CatmullRomKind::Chordal,
                false,
            )
        };
        assert!(vertical(0.0).is_err());
        let spline = vertical(0.0001).unwrap();
        let mut cursor = SplineFollower3d::new(2.0);
        assert!(cursor.advance(&spline, 1.0).arrived);
        cursor.forward_axis = Vec3::NEG_Z;
        for up in [Vec3::Y, Vec3::ZERO, Vec3::NAN, Vec3::Z] {
            let (position, rotation) = cursor.sample_pose(&spline, up);
            assert!(position.is_finite() && rotation.is_normalized());
            assert!((rotation * Vec3::NEG_Z).abs_diff_eq(Vec3::Y, 1e-5));
        }
    }

    #[test]
    fn clearance_stops_large_steps_and_resumes_without_resetting_pause() {
        let spline = Spline3d::default();
        let mut follower = SplineFollower3d::new(1.0).with_looping(true);
        let zone = 0.25..=0.75;
        for _ in 0..2 {
            let step = follower.advance_with_clearance(&spline, 4.0, false, zone.clone());
            assert_eq!(step.distance, 0.25);
            assert!(!step.wrapped && !step.arrived);
        }
        follower.advance_with_clearance(&spline, 0.625, true, zone.clone());
        assert_eq!(follower.distance, 0.875);
        let step = follower.advance_with_clearance(&spline, 3.0, false, zone.clone());
        assert!(step.wrapped);
        assert_eq!(step.distance, 0.25);
        follower.distance = 0.125;
        follower.speed = -1.0;
        follower.advance_with_clearance(&spline, 2.0, false, zone);
        assert_eq!(follower.distance, 0.75);
    }

    #[test]
    fn corridor_fails_closed_between_lanes_and_on_invalid_input() {
        use CorridorGrant::{LaneA, LaneB, Transitioning};
        assert!(CorridorInterlock::new(0.5, 0.5).is_none());
        let mut corridor = CorridorInterlock::new(0.1, 0.9).unwrap();
        assert_eq!(corridor.grant(), Transitioning);
        assert_eq!(corridor.update(0.1), LaneA);
        assert_eq!(corridor.update(0.5), Transitioning);
        assert_eq!(corridor.update(0.9), LaneB);
        assert_eq!(corridor.update(f32::NAN), Transitioning);
        assert_eq!(corridor.update(-1.0), Transitioning);
    }
}
