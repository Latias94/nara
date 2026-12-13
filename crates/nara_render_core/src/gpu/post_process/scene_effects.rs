use nara_ecs::World;

use crate::{ExtractedView, ViewDimension};

use super::{
    BloomSettings, HdrSettings, ScreenFadeSettings, SharpenSettings, ToneMapping, VignetteSettings,
};

#[derive(Clone, Copy)]
pub(in crate::gpu) struct CameraPostProcess {
    pub tone_mapping: ToneMapping,
    pub bloom: Option<BloomSettings>,
    pub vignette: Option<VignetteSettings>,
    pub fade: Option<ScreenFadeSettings>,
    pub sharpen_strength: f32,
}

impl Default for CameraPostProcess {
    fn default() -> Self {
        Self {
            tone_mapping: ToneMapping::None,
            bloom: None,
            vignette: None,
            fade: None,
            sharpen_strength: 0.0,
        }
    }
}

impl CameraPostProcess {
    pub fn capture(world: &World, view: &ExtractedView) -> Self {
        let camera = view.camera_entity;
        let hdr = world
            .get::<HdrSettings>(camera)
            .copied()
            .unwrap_or_default();
        Self {
            tone_mapping: match hdr.tone_mapping {
                ToneMapping::Auto if view.dimension() == ViewDimension::ThreeD => ToneMapping::AgX,
                ToneMapping::Auto => ToneMapping::None,
                mapping => mapping,
            },
            bloom: world
                .get::<BloomSettings>(camera)
                .copied()
                .filter(|bloom| bloom.enabled && nonnegative(bloom.intensity) > 0.0),
            vignette: world
                .get::<VignetteSettings>(camera)
                .copied()
                .filter(|vignette| vignette.enabled && unit(vignette.intensity) > 0.0),
            fade: world
                .get::<ScreenFadeSettings>(camera)
                .copied()
                .filter(|fade| fade.enabled && opacity(*fade) > 0.0),
            sharpen_strength: world
                .get::<SharpenSettings>(camera)
                .filter(|settings| settings.enabled)
                .map_or(0.0, |settings| unit(settings.sharpen_strength)),
        }
    }

    pub fn is_active(self) -> bool {
        self.tone_mapping != ToneMapping::None
            || self.bloom.is_some()
            || self.vignette.is_some()
            || self.fade.is_some()
            || self.sharpen_strength > 0.0
    }
}

pub(super) fn opacity(fade: ScreenFadeSettings) -> f32 {
    unit(fade.alpha) * unit(fade.color.a)
}

pub(super) fn unit(value: f32) -> f32 {
    nonnegative(value).min(1.0)
}

pub(super) fn nonnegative(value: f32) -> f32 {
    finite_or(value, 0.0).max(0.0)
}

pub(super) fn finite_or(value: f32, fallback: f32) -> f32 {
    if value.is_finite() { value } else { fallback }
}
