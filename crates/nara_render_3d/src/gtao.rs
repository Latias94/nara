use nara_ecs::Component;

/// Enables ground-truth ambient occlusion for the 3D camera on the same entity.
/// Screen-space visibility attenuates indirect lighting from nearby surfaces.
#[derive(Component, Clone, Copy, Debug, PartialEq)]
pub struct GtaoSettings {
    /// Maximum occluder distance in world units. The search is also bounded in screen pixels.
    pub radius: f32,
    /// Strength of the occlusion. One uses the estimated visibility at full strength.
    pub intensity: f32,
}

impl Default for GtaoSettings {
    fn default() -> Self {
        Self {
            radius: 1.0,
            intensity: 1.0,
        }
    }
}

impl GtaoSettings {
    /// Returns whether both settings are finite and positive.
    #[must_use]
    pub const fn is_active(self) -> bool {
        self.radius.is_finite()
            && self.radius > 0.0
            && self.intensity.is_finite()
            && self.intensity > 0.0
    }
}
