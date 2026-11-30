use nara_core::Color;
use nara_ecs::Component;
use nara_scene::components::Fog3dSource;

/// Distance response of a camera's fog in linear radiance.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum FogMode3d {
    /// Interpolates from zero to full fog between two distances.
    Linear { start: f32, end: f32 },
    /// Uses `1 - exp(-density * distance)`.
    Exponential { density: f32 },
    /// Uses `1 - exp(-(density * distance)^2)`.
    ExponentialSquared { density: f32 },
}

/// Adds distance and height fog to the 3D camera on the same entity.
/// Distances start at the eye in perspective and at the near plane in orthographic views.
#[derive(Component, Clone, Copy, Debug, PartialEq)]
pub struct Fog3d {
    pub mode: FogMode3d,
    /// Linear fog radiance.
    pub color: Color,
    /// World height from which the density starts to decay toward `+Y`.
    pub base_height: f32,
    /// Exponential decay per world unit above the base. Zero keeps the density constant.
    pub height_falloff: f32,
    /// Additional linear radiance when looking toward the first visible directional light.
    pub sun_scattering: Color,
}

impl Default for Fog3d {
    fn default() -> Self {
        Self {
            mode: FogMode3d::Exponential { density: 0.02 },
            color: Color::rgb(0.5, 0.6, 0.7),
            base_height: 0.0,
            height_falloff: 0.0,
            sun_scattering: Color::BLACK,
        }
    }
}

impl Fog3d {
    pub(crate) fn from_source(source: &Fog3dSource) -> Option<Self> {
        let mode = match source.mode.as_str() {
            "linear" => FogMode3d::Linear {
                start: source.start,
                end: source.end,
            },
            "exponential" => FogMode3d::Exponential {
                density: source.density,
            },
            "exponential_squared" => FogMode3d::ExponentialSquared {
                density: source.density,
            },
            _ => return None,
        };
        Some(Self {
            mode,
            color: source.color,
            base_height: source.base_height,
            height_falloff: source.height_falloff,
            sun_scattering: source.sun_scattering,
        })
    }
}
