//! One contiguous run of pixel-local effects in actual invocation order.
#![forbid(unsafe_code)]

use super::RegionTexture;
use crate::{RenderTarget, RenderViewId, ViewLoadOp, graph::PassId};
use nara_asset::image::ImageAsset;
use nara_render_settings::{
    ColorGradingSettings, ScreenFadeSettings, ToneMapping, VignetteSettings,
};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CompositeOp {
    Tonemap,
    ColorGrading,
    Vignette,
    Fade,
    Dither,
    OutputTransfer,
}

/// Preserve both resolved images, including the secondary LUT at zero blend.
#[derive(Clone)]
pub struct GradingSnapshot {
    pub settings: ColorGradingSettings,
    pub images: [Option<ImageAsset>; 2],
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CompositeBloom {
    pub texture: RegionTexture,
    pub mode: nara_render_settings::BloomMode,
    intensity: f32,
}
impl CompositeBloom {
    pub fn capture(texture: RegionTexture, settings: nara_render_settings::BloomSettings) -> Self {
        Self {
            texture,
            mode: settings.mode,
            intensity: Self::sanitize(settings.intensity),
        }
    }
    pub fn intensity(self) -> f32 {
        self.intensity
    }
    pub(super) fn sanitize(value: f32) -> f32 {
        nara_render_settings::scene_effects::nonnegative(value).min(nara_core::MAX_HALF_FLOAT)
    }
    /// An AfterBloom consumer must see the merged HDR image. Do not add it again at tonemap.
    pub fn split_before_tonemap(stages: impl IntoIterator<Item = super::PostProcessStage>) -> bool {
        stages
            .into_iter()
            .any(|s| s == super::PostProcessStage::AfterBloom)
    }
}
#[derive(Clone)]
pub enum CompositeParameters {
    Tonemap {
        mapping: ToneMapping,
        exposure: Option<RegionTexture>,
        bloom: Option<CompositeBloom>,
    },
    ColorGrading(Arc<GradingSnapshot>),
    Vignette(VignetteSettings),
    Fade(ScreenFadeSettings),
    Dither {
        quantization_bits: u8,
    },
    OutputTransfer {
        format: wgpu::TextureFormat,
        encode_srgb: bool,
    },
}

#[derive(Clone)]
pub struct CompositeInvocation {
    pub pass: PassId,
    /// Registration and invocation indices distinguish repeated instances of an effect.
    pub effect_index: usize,
    pub invocation_index: usize,
    pub parameters: CompositeParameters,
}
impl CompositeInvocation {
    pub fn op(&self) -> CompositeOp {
        match self.parameters {
            CompositeParameters::Tonemap { .. } => CompositeOp::Tonemap,
            CompositeParameters::ColorGrading(_) => CompositeOp::ColorGrading,
            CompositeParameters::Vignette(_) => CompositeOp::Vignette,
            CompositeParameters::Fade(_) => CompositeOp::Fade,
            CompositeParameters::Dither { .. } => CompositeOp::Dither,
            CompositeParameters::OutputTransfer { .. } => CompositeOp::OutputTransfer,
        }
    }
}

/// Scope and load are constant across a run. Neighborhood reads, custom passes, UI,
/// SDK calls and changes of scope or load split the chain into separate plans.
#[derive(Clone)]
pub struct CompositeFusionPlan {
    pub target: RenderTarget,
    pub view: Option<RenderViewId>,
    pub load: ViewLoadOp,
    pub input: RegionTexture,
    pub output: RegionTexture,
    pub invocations: Arc<[CompositeInvocation]>,
}
