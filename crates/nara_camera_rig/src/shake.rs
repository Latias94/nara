use nara_core::Vec3;
use nara_ecs::Component;
use nara_reflect::Schema;
/// Authored settings for a seeded camera-local presentation offset.
#[derive(Debug, Clone, Copy, PartialEq, Component, Schema)]
#[schema(
    id = "nara.CameraShake",
    version = 1,
    group = "Camera",
    default,
    authoring_initial
)]
pub struct CameraShake {
    #[schema(range = 0.0..=1.0)]
    pub initial_trauma: f32,
    /// Trauma removed per virtual second.
    #[schema(range(min_inclusive = 0.0))]
    pub decay: f32,
    pub max_translation: Vec3,
    /// Maximum pitch, yaw, and roll in radians.
    pub max_rotation: Vec3,
    /// Noise rate in lattice cells per virtual second.
    #[schema(range(min_inclusive = 0.0))]
    pub frequency: f32,
    pub seed: u32,
}

impl Default for CameraShake {
    fn default() -> Self {
        Self::flat_2d()
    }
}
impl CameraShake {
    pub fn flat_2d() -> Self {
        Self {
            max_translation: Vec3::new(6., 6., 0.),
            max_rotation: Vec3::new(0., 0., 0.03),
            frequency: 1.,
            ..Self::pbr_3d()
        }
    }
    pub fn pbr_3d() -> Self {
        Self {
            initial_trauma: 0.0,
            decay: 1.5,
            max_translation: Vec3::splat(0.1),
            max_rotation: Vec3::splat(0.03),
            frequency: 10.0,
            seed: 0,
        }
    }
}

#[cfg(feature = "runtime")]
mod state;
#[cfg(feature = "runtime")]
pub use state::CameraShakeState;
#[cfg(feature = "runtime")]
pub(crate) use state::{install, maintain_shake_state};
