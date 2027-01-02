use crate::{
    ImageRegion,
    gpu::{
        ColorGradingSettings, CompositeInvocation, CompositeParameters as Op, GradingSnapshot,
        LutDomain, RegionUniform,
    },
};
use nara_render_settings::{
    BloomMode, ToneMapping,
    scene_effects::{finite_or, opacity, unit},
};
use std::sync::Arc;
pub fn grading_parameters(
    settings: &ColorGradingSettings,
    primary_domain: f32,
    secondary_domain: f32,
) -> [f32; 8] {
    [
        finite_or(settings.exposure, 0.0).clamp(-16.0, 16.0).exp2(),
        finite_or(settings.contrast, 1.0).clamp(0.0, 4.0),
        finite_or(settings.saturation, 1.0).clamp(0.0, 4.0),
        settings.lut_blend_weight(),
        finite_or(settings.temperature, 0.0).clamp(-1.0, 1.0),
        finite_or(settings.tint, 0.0).clamp(-1.0, 1.0),
        primary_domain,
        // -1 explicitly selects identity mixing. Zero still means unavailable.
        if settings.lut_identity_mix && settings.secondary_lut.is_none() {
            -1.0
        } else {
            secondary_domain
        },
    ]
}

#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
#[repr(C)]
pub struct CompositeUniform {
    pub view: [u32; 4],
    pub glow: RegionUniform,
    pub stages: [u32; 4],
    pub light: [f32; 4],
    pub primary: [f32; 4],
    pub secondary: [f32; 4],
    pub vignette: [f32; 4],
    pub fade: [f32; 4],
}
impl CompositeUniform {
    pub fn set_grading(&mut self, settings: &ColorGradingSettings, primary: f32, secondary: f32) {
        let params = grading_parameters(settings, primary, secondary);
        self.primary.copy_from_slice(&params[..4]);
        self.secondary.copy_from_slice(&params[4..]);
    }
}
/// Retain resolved images through encoding, including a secondary LUT at zero blend.
pub struct FusedRun {
    pub uniform: CompositeUniform,
    pub grading: Option<Arc<GradingSnapshot>>,
}
impl FusedRun {
    /// Validate the frozen graph boundary. This shader consumes the same display pixels
    /// it writes, so resampling, format conversion before UI and seeding stay separate.
    pub fn from_plan(plan: &crate::gpu::CompositeFusionPlan) -> Option<Self> {
        if plan.input.region != plan.output.region {
            return None;
        }
        Self::compile(plan.output.region, &plan.invocations)
    }
    /// Lower canonical subsequences only. Split before repeated or out-of-order operations.
    /// The owner must split on scope/load changes and materialize bloom before AfterBloom.
    pub fn compile(view: ImageRegion, operations: &[CompositeInvocation]) -> Option<Self> {
        use bytemuck::Zeroable;
        let mut u = CompositeUniform {
            view: RegionUniform::try_from(view).ok()?.active_rect,
            ..CompositeUniform::zeroed()
        };
        let mut grading = None;
        let mut last = 0;
        for op in operations {
            let stage = match &op.parameters {
                Op::Tonemap {
                    mapping,
                    bloom,
                    exposure,
                } => {
                    if *mapping == ToneMapping::Auto {
                        return None;
                    }
                    u.stages[1] = *mapping as u32;
                    if let Some(b) = bloom {
                        u.stages[2] = match b.mode {
                            BloomMode::Classic => 1,
                            BloomMode::MipChain => 2,
                        };
                        u.light[0] = b.intensity();
                        u.glow = RegionUniform::try_from(b.texture.region).ok()?;
                    }
                    if exposure.is_some() {
                        u.stages[0] |= 2;
                    }
                    1
                }
                Op::ColorGrading(snapshot) => {
                    let s = &snapshot.settings;
                    let [a, b] = std::array::from_fn(|i| {
                        let lut = [s.lut.as_ref(), s.secondary_lut.as_ref()][i];
                        lut.filter(|_| snapshot.images[i].is_some())
                            .map_or(0., |lut| 1. + f32::from(lut.domain == LutDomain::Srgb))
                    });
                    u.set_grading(s, a, b);
                    grading = Some(snapshot.clone());
                    4
                }
                Op::Vignette(v) => {
                    if v.enabled {
                        u.vignette = [unit(v.intensity), unit(v.smoothness), unit(v.roundness), 0.];
                    }
                    8
                }
                Op::Fade(f) => {
                    let a = if f.enabled { opacity(*f) } else { 0. };
                    u.fade = [
                        unit(f.color.r) * a,
                        unit(f.color.g) * a,
                        unit(f.color.b) * a,
                        a,
                    ];
                    16
                }
                Op::Dither { quantization_bits } => {
                    if !(1..=16).contains(quantization_bits) {
                        return None;
                    }
                    u.stages[3] = u32::from(*quantization_bits);
                    24
                }
                Op::OutputTransfer {
                    format,
                    encode_srgb,
                } => {
                    use wgpu::TextureFormat as F;
                    let bits = match format.remove_srgb_suffix() {
                        F::Rgba8Unorm | F::Bgra8Unorm => 8,
                        F::Rgb10a2Unorm => 10,
                        F::Rgba16Unorm => 16,
                        _ => 0,
                    };
                    if u.stages[3] != 0 && u.stages[3] != bits {
                        return None;
                    }
                    u.light[1] = if bits > 0 {
                        1.
                    } else {
                        nara_core::MAX_HALF_FLOAT
                    };
                    if *encode_srgb && !format.is_srgb() {
                        u.stages[0] |= 64;
                    }
                    32
                }
            };
            if stage <= last {
                return None;
            }
            if stage != 24 {
                u.stages[0] |= stage;
            }
            last = stage;
        }
        (last != 0 && last != 24).then_some(Self {
            uniform: u,
            grading,
        })
    }
}

/// Explicit layout for the graph recorder. Adaptation may be Rgba32Float on Core.
pub fn layout_entries() -> [wgpu::BindGroupLayoutEntry; 7] {
    use crate::gpu::{sampler_layout_entry, texture_layout_entry};
    use wgpu::{BindingType, TextureSampleType, TextureViewDimension};
    let texture = |index, view_dimension, filterable| wgpu::BindGroupLayoutEntry {
        ty: BindingType::Texture {
            view_dimension,
            sample_type: TextureSampleType::Float { filterable },
            multisampled: false,
        },
        ..texture_layout_entry(index)
    };
    [
        texture_layout_entry(0),
        sampler_layout_entry(1),
        wgpu::BindGroupLayoutEntry {
            ty: BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: wgpu::BufferSize::new(size_of::<CompositeUniform>() as u64),
            },
            ..texture_layout_entry(2)
        },
        texture(3, TextureViewDimension::D3, true),
        texture(4, TextureViewDimension::D3, true),
        texture_layout_entry(5),
        texture(6, TextureViewDimension::D2, false),
    ]
}
