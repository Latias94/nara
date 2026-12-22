use nara_core::Color;
use nara_reflect::SchemaValue;
fn color(c: Color) -> bool {
    [c.r, c.g, c.b, c.a]
        .into_iter()
        .all(|v| v.is_finite() && v >= 0.)
}
#[derive(SchemaValue, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(default)
)]
pub struct FogVolumeSettings {
    pub density: f32,
    pub color: Color,
    pub base_height: f32,
    pub height_falloff: f32,
    pub sun_scattering: Color,
}
impl Default for FogVolumeSettings {
    fn default() -> Self {
        Self {
            density: 0.02,
            color: Color::rgb(0.5, 0.6, 0.7),
            base_height: 0.,
            height_falloff: 0.,
            sun_scattering: Color::BLACK,
        }
    }
}
impl FogVolumeSettings {
    pub fn is_valid(self) -> bool {
        self.density.is_finite()
            && self.density >= 0.
            && color(self.color)
            && self.base_height.is_finite()
            && self.height_falloff.is_finite()
            && self.height_falloff >= 0.
            && color(self.sun_scattering)
    }
}
#[derive(SchemaValue, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(default)
)]
pub struct GodrayVolumeSettings {
    pub intensity: f32,
    pub density: f32,
    pub anisotropy: f32,
    pub tint: Color,
}
impl Default for GodrayVolumeSettings {
    fn default() -> Self {
        Self {
            intensity: 0.42,
            density: 0.022,
            anisotropy: 0.78,
            tint: Color::WHITE,
        }
    }
}
impl GodrayVolumeSettings {
    pub fn is_valid(self) -> bool {
        (0.0..=64.).contains(&self.intensity)
            && (0.0..=2.).contains(&self.density)
            && (-0.95..=0.95).contains(&self.anisotropy)
            && color(self.tint)
    }
}
#[derive(SchemaValue, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(default)
)]
pub struct DofVolumeSettings {
    pub focus_distance: f32,
    pub aperture_f_stop: f32,
    pub focal_length_mm: f32,
    pub max_blur_px: f32,
}
impl Default for DofVolumeSettings {
    fn default() -> Self {
        Self {
            focus_distance: 5.,
            aperture_f_stop: 2.8,
            focal_length_mm: 50.,
            max_blur_px: 16.,
        }
    }
}
impl DofVolumeSettings {
    pub fn is_valid(self) -> bool {
        (1.0..=1000.).contains(&self.focal_length_mm)
            && (self.focal_length_mm / 1000. + 0.001..=1e8).contains(&self.focus_distance)
            && (0.5..=128.).contains(&self.aperture_f_stop)
            && (0.0..=48.).contains(&self.max_blur_px)
    }
}
#[derive(SchemaValue, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(default)
)]
pub struct TiltShiftHook {
    pub center_y: f32,
    pub half_width: f32,
    pub feather: f32,
}
impl Default for TiltShiftHook {
    fn default() -> Self {
        Self {
            center_y: 0.5,
            half_width: 0.15,
            feather: 0.1,
        }
    }
}
impl TiltShiftHook {
    pub fn is_valid(self) -> bool {
        [self.center_y, self.half_width, self.feather]
            .into_iter()
            .all(|v| (0.0..=1.).contains(&v))
    }
}
