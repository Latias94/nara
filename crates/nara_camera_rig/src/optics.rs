use nara_ecs::Component;
use nara_reflect::Schema;
/// Physical lens of a render camera or virtual shot. World units are meters.
#[derive(Debug, Clone, Copy, PartialEq, Component, Schema)]
#[schema(
    id = "nara.CameraLens",
    version = 1,
    group = "Camera",
    default,
    authoring_initial
)]
pub struct CameraLens {
    pub focal_length_mm: f32,
    pub sensor_height_mm: f32,
    pub f_stop: f32,
    pub focus_distance: f32,
}

impl Default for CameraLens {
    fn default() -> Self {
        Self {
            focal_length_mm: 35.0,
            sensor_height_mm: 24.0,
            f_stop: 4.0,
            focus_distance: 12.0,
        }
    }
}
#[cfg(feature = "runtime")]
mod lens;
#[cfg(feature = "runtime")]
pub use lens::{LensTrack, LensTracks, ResolvedCameraLenses, sync_lens_to_camera};
#[cfg(feature = "runtime")]
pub(crate) use lens::{sync_lens_dof, sync_lens_projection};
