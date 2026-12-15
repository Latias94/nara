use crate::viewport::WorldPoint;
use nara_core::Vec3;

const MIN_SCALE_FACTOR: f64 = 0.01;

/// A positive, finite grid spacing in world units.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GridSnap(f32);

impl GridSnap {
    #[must_use]
    pub fn new(step: f32) -> Option<Self> {
        (step.is_finite() && step > 0.0).then_some(Self(step))
    }

    #[must_use]
    pub const fn step(self) -> f32 {
        self.0
    }

    #[must_use]
    pub fn snap_point_2d(self, point: WorldPoint) -> Option<WorldPoint> {
        let value = point
            .0
            .as_dvec2()
            .map(|value| self.snap_distance(value))
            .as_vec2();
        value.is_finite().then_some(WorldPoint(value))
    }

    /// Snaps all three world coordinates, with halfway cases rounded away from zero.
    #[must_use]
    pub fn snap_point_3d(self, point: Vec3) -> Option<Vec3> {
        let point = point
            .as_dvec3()
            .map(|value| self.snap_distance(value))
            .as_vec3();
        point.is_finite().then_some(point)
    }

    pub(crate) fn snap_distance(self, distance: f64) -> f64 {
        snap_to_step(distance, f64::from(self.0))
    }
}

/// A positive, finite angular step stored in radians.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AngleSnap(f64);

impl AngleSnap {
    #[must_use]
    pub fn snap(self, radians: f64) -> f64 {
        snap_to_step(radians, self.step_radians())
    }

    #[must_use]
    pub fn from_radians(step: f32) -> Option<Self> {
        (step.is_finite() && step > 0.0).then_some(Self(f64::from(step)))
    }

    #[must_use]
    pub fn from_degrees(step: f32) -> Option<Self> {
        (step.is_finite() && step > 0.0).then_some(Self(f64::from(step).to_radians()))
    }

    #[must_use]
    pub const fn step_radians(self) -> f64 {
        self.0
    }
}

/// A positive, finite step between multiplicative scale factors. A step of 0.1 gives 10% steps.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScaleSnap(f32);

impl ScaleSnap {
    #[must_use]
    pub fn new(step: f32) -> Option<Self> {
        (step.is_finite() && step > 0.0).then_some(Self(step))
    }

    #[must_use]
    pub const fn step(self) -> f32 {
        self.0
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct GizmoSnap {
    pub grid: Option<GridSnap>,
    pub angle: Option<AngleSnap>,
    pub scale: Option<ScaleSnap>,
}

fn snap_to_step(value: f64, step: f64) -> f64 {
    (value / step).round() * step
}

pub(crate) fn scale_factor(ratio: f64, snap: Option<ScaleSnap>) -> Option<f32> {
    let ratio = snap.map_or(ratio, |snap| snap_to_step(ratio, f64::from(snap.step())));
    if !ratio.is_finite() {
        return None;
    }
    let factor = (1.0 + ratio).max(MIN_SCALE_FACTOR) as f32;
    factor.is_finite().then_some(factor)
}
