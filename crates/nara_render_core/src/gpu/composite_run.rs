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
) -> [f32; 20] {
    let clamp3 = |[x, y, z]: [f32; 3], neutral: f32, min: f32, max: f32| {
        [
            finite_or(x, neutral).clamp(min, max),
            finite_or(y, neutral).clamp(min, max),
            finite_or(z, neutral).clamp(min, max),
        ]
    };
    let lift = clamp3(settings.lift.to_array(), 0.0, -1.0, 1.0);
    let gamma = clamp3(settings.gamma.to_array(), 1.0, 0.05, 4.0);
    let gain = clamp3(settings.gain.to_array(), 1.0, 0.0, 4.0);
    let hue_radians = finite_or(settings.hue_shift, 0.0)
        .clamp(-180.0, 180.0)
        .to_radians();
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
        lift[0],
        lift[1],
        lift[2],
        hue_radians,
        gamma[0],
        gamma[1],
        gamma[2],
        0.0,
        gain[0],
        gain[1],
        gain[2],
        0.0,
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
    pub lift_hue: [f32; 4],
    pub gamma: [f32; 4],
    pub gain: [f32; 4],
    pub lens: [f32; 4],
    pub ca_grain: [f32; 4],
    pub vignette: [f32; 4],
    pub fade: [f32; 4],
    pub grain_meta: [u32; 4],
}
impl CompositeUniform {
    pub fn set_grading(&mut self, settings: &ColorGradingSettings, primary: f32, secondary: f32) {
        let params = grading_parameters(settings, primary, secondary);
        self.primary.copy_from_slice(&params[0..4]);
        self.secondary.copy_from_slice(&params[4..8]);
        self.lift_hue.copy_from_slice(&params[8..12]);
        self.gamma.copy_from_slice(&params[12..16]);
        self.gain.copy_from_slice(&params[16..20]);
    }
}
/// Retain resolved images through encoding, including a secondary LUT at zero blend.
pub struct FusedRun {
    pub uniform: CompositeUniform,
    pub grading: Option<Arc<GradingSnapshot>>,
    pub grain_animated: bool,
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
            light: [0.0, 0.0, 1.0, 0.0],
            lens: [0.0, 0.5, 0.5, 1.0],
            ca_grain: [0.0, 0.0, 0.0, 0.8],
            ..CompositeUniform::zeroed()
        };
        let mut grading = None;
        let mut grain_animated = false;
        let mut last = 0u32;
        for op in operations {
            let (order, flag) = match &op.parameters {
                Op::LensDistortion(lens) => {
                    if lens.enabled {
                        u.lens = [
                            finite_or(lens.intensity, 0.0).clamp(-1.0, 1.0),
                            finite_or(lens.center.x, 0.5).clamp(0.0, 1.0),
                            finite_or(lens.center.y, 0.5).clamp(0.0, 1.0),
                            finite_or(lens.scale, 1.0).clamp(0.25, 4.0),
                        ];
                    }
                    (1, if lens.is_active() { 128 } else { 0 })
                }
                Op::ChromaticAberration(ca) => {
                    if ca.enabled {
                        u.ca_grain[0] = unit(ca.intensity);
                        u.ca_grain[1] = unit(ca.start_offset);
                    }
                    (2, if ca.is_active() { 256 } else { 0 })
                }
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
                    (3, 1)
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
                    (4, 4)
                }
                Op::Vignette(v) => {
                    if v.enabled {
                        u.vignette = [unit(v.intensity), unit(v.smoothness), unit(v.roundness), 0.];
                    }
                    (5, 8)
                }
                Op::FilmGrain(g) => {
                    if g.enabled {
                        u.ca_grain[2] = unit(g.intensity);
                        u.ca_grain[3] = unit(g.response);
                        u.light[2] = finite_or(g.grain_size, 1.0).clamp(0.5, 4.0);
                        grain_animated = g.animated;
                    }
                    (6, if g.is_active() { 512 } else { 0 })
                }
                Op::Fade(f) => {
                    let a = if f.enabled { opacity(*f) } else { 0. };
                    u.fade = [
                        unit(f.color.r) * a,
                        unit(f.color.g) * a,
                        unit(f.color.b) * a,
                        a,
                    ];
                    (7, 16)
                }
                Op::Dither { quantization_bits } => {
                    if !(1..=16).contains(quantization_bits) {
                        return None;
                    }
                    u.stages[3] = u32::from(*quantization_bits);
                    (8, 0)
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
                    if *encode_srgb && !format.has_srgb_suffix() {
                        u.stages[0] |= 64;
                    }
                    (9, 32)
                }
            };
            if order <= last {
                return None;
            }
            u.stages[0] |= flag;
            last = order;
        }
        (last != 0 && last != 8).then_some(Self {
            uniform: u,
            grading,
            grain_animated,
        })
    }
}

/// Checks whether the active device limits can bind the single-group fused composite layout.
pub fn supports_fused_composite(limits: &wgpu::Limits) -> bool {
    limits.max_bind_groups >= 1
        && limits.max_bindings_per_bind_group >= 7
        && limits.max_sampled_textures_per_shader_stage >= 5
        && limits.max_samplers_per_shader_stage >= 1
        && limits.max_uniform_buffers_per_shader_stage >= 1
        && limits.max_uniform_buffer_binding_size >= size_of::<CompositeUniform>() as u64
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
