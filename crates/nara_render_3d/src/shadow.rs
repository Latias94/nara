//! Settings for directional cascades and the local shadow atlas.

pub use nara_render_data_3d::{NotShadowCaster, NotShadowReceiver, ShadowBias3d, ShadowConfig3d};

/// Directional shadow filtering for the stock PBR renderer. Insert as a world resource.
/// Local lights always use their existing PCF settings.
#[derive(Debug, Default, Clone, Copy, PartialEq, nara_ecs::Resource)]
pub enum ShadowFilterMode {
    #[default]
    Pcf,
    /// Angular radius in radians (roughly 0.00465 for sunlight) and a penumbra multiplier.
    /// Non-positive or non-finite values fall back to PCF.
    Pcss {
        light_angular_radius: f32,
        pcss_penumbra_scale: f32,
    },
}

impl ShadowFilterMode {
    pub(crate) fn parameters(self) -> [f32; 2] {
        match self {
            Self::Pcss {
                light_angular_radius: angle,
                pcss_penumbra_scale: scale,
            } if angle.is_finite() && angle > 0.0 && scale.is_finite() && scale > 0.0 => {
                [angle.min(1.0), scale.min(64.0)]
            }
            _ => [0.0; 2],
        }
    }
}
