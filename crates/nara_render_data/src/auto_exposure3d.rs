use nara_ecs::Component;
use nara_reflect::Schema;

/// GPU histogram metering and eye adaptation for a 3D camera.
/// Attach this component to a camera to enable automatic exposure.
#[derive(Clone, Copy, Debug, PartialEq, Component, Schema)]
#[schema(
    id = "nara.AutoExposure3d",
    version = 1,
    group = "Camera",
    default,
    authoring_initial
)]
pub struct AutoExposure3d {
    pub enabled: bool,
    pub min_ev: f32,
    pub max_ev: f32,
    /// Brightening of the scene, in EV per virtual second.
    pub adaptation_speed_up: f32,
    /// Darkening of the scene, in EV per virtual second.
    pub adaptation_speed_down: f32,
    pub exposure_compensation_ev: f32,
    pub low_percentile: f32,
    pub high_percentile: f32,
}

impl Default for AutoExposure3d {
    fn default() -> Self {
        Self {
            enabled: true,
            min_ev: -6.0,
            max_ev: 14.0,
            adaptation_speed_up: 3.0,
            adaptation_speed_down: 1.2,
            exposure_compensation_ev: 0.0,
            low_percentile: 0.15,
            high_percentile: 0.90,
        }
    }
}
