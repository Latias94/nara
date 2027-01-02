use std::{collections::HashMap, mem::size_of};

use nara_render_core::{
    Extent2d,
    gpu::{
        BindGroupKind, GpuAllocationId, GpuContext, GraphTexture, PipelineTarget,
        PooledTextureDescriptor, RenderPassContext, ResidencyBindGroupCache, WgpuRenderError,
        bind_group_with_kind, binding,
        post_process::{buffer_layout, create_fullscreen_pipeline},
    },
    shader::builtin,
};

const BLEND_LABEL: &str = "nara_custom_post_blend";
const BLEND_PARAMS_SIZE: Option<wgpu::BufferSize> =
    wgpu::BufferSize::new(size_of::<BlendParams>() as u64);

/// How a custom fullscreen post-process effect combines with the pre-effect scene color.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PostBlendMode {
    /// Linearly interpolates between the pre-effect scene color and the effect output by `opacity`.
    #[default]
    Replace,
    /// Premultiplied source-over alpha compositing scaled by `opacity`.
    Alpha,
    /// Additive RGB compositing scaled by `opacity`, with premultiplied alpha union.
    Add,
    /// HDR-safe Screen blend in straight color space, preserving destination alpha.
    Screen,
    /// Multiply blend in straight color space, preserving destination alpha.
    Multiply,
    /// Overlay blend in straight color space, preserving destination alpha.
    Overlay,
    /// W3C Compositing Soft Light blend in straight color space, preserving destination alpha.
    SoftLight,
}

impl PostBlendMode {
    pub(super) const fn as_u32(self) -> u32 {
        match self {
            Self::Replace => 0,
            Self::Alpha => 1,
            Self::Add => 2,
            Self::Screen => 3,
            Self::Multiply => 4,
            Self::Overlay => 5,
            Self::SoftLight => 6,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum BlendPlan {
    Skip,
    Direct,
    Blended { mode: PostBlendMode, opacity: f32 },
}

pub(super) fn classify_blend(mode: PostBlendMode, opacity: f32) -> BlendPlan {
    if !opacity.is_finite() || opacity <= 0.0 {
        BlendPlan::Skip
    } else if mode == PostBlendMode::Replace && opacity >= 1.0 {
        BlendPlan::Direct
    } else {
        BlendPlan::Blended {
            mode,
            opacity: opacity.clamp(0.0, 1.0),
        }
    }
}

pub(super) fn scratch_descriptors(
    output: PooledTextureDescriptor,
    blend: BlendPlan,
) -> Vec<PooledTextureDescriptor> {
    match blend {
        BlendPlan::Blended { .. } => {
            let extent = Extent2d {
                width: output.size.width,
                height: output.size.height,
            };
            vec![PooledTextureDescriptor::target(extent, output.format)]
        }
        BlendPlan::Direct | BlendPlan::Skip => Vec::new(),
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, bytemuck::Pod, bytemuck::Zeroable)]
struct BlendParams {
    mode: u32,
    opacity: f32,
    _pad0: u32,
    _pad1: u32,
}

const _: () = assert!(size_of::<BlendParams>() == 16);

pub(super) const BLEND_WGSL: &str = r"
@group(0) @binding(0) var source_tex: texture_2d<f32>;
@group(0) @binding(1) var effect_tex: texture_2d<f32>;

struct BlendParams {
    mode: u32,
    opacity: f32,
    _pad0: u32,
    _pad1: u32,
};

@group(0) @binding(2) var<uniform> params: BlendParams;

fn blend_overlay_channel(d: f32, s: f32) -> f32 {
    if (d <= 0.5) {
        return 2.0 * d * s;
    }
    return 1.0 - 2.0 * (1.0 - d) * (1.0 - s);
}

fn blend_overlay(d: vec3f, s: vec3f) -> vec3f {
    let dc = clamp(d, vec3f(0.0), vec3f(1.0));
    let sc = clamp(s, vec3f(0.0), vec3f(1.0));
    let hdr_excess = max(d - vec3f(1.0), vec3f(0.0));
    return vec3f(
        blend_overlay_channel(dc.r, sc.r),
        blend_overlay_channel(dc.g, sc.g),
        blend_overlay_channel(dc.b, sc.b),
    ) + hdr_excess;
}

fn blend_soft_light_channel(d: f32, s: f32) -> f32 {
    if (s <= 0.5) {
        return d - (1.0 - 2.0 * s) * d * (1.0 - d);
    }
    var g: f32;
    if (d <= 0.25) {
        g = ((16.0 * d - 12.0) * d + 4.0) * d;
    } else {
        g = sqrt(d);
    }
    return d + (2.0 * s - 1.0) * (g - d);
}

fn blend_soft_light(d: vec3f, s: vec3f) -> vec3f {
    let dc = clamp(d, vec3f(0.0), vec3f(1.0));
    let sc = clamp(s, vec3f(0.0), vec3f(1.0));
    let hdr_excess = max(d - vec3f(1.0), vec3f(0.0));
    return vec3f(
        blend_soft_light_channel(dc.r, sc.r),
        blend_soft_light_channel(dc.g, sc.g),
        blend_soft_light_channel(dc.b, sc.b),
    ) + hdr_excess;
}

@fragment
fn fs_blend(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let pixel = vec2i(position.xy);
    let dst = textureLoad(source_tex, pixel, 0);
    let src = textureLoad(effect_tex, pixel, 0);
    let t = clamp(params.opacity, 0.0, 1.0);

    switch params.mode {
        case 0u: {
            return mix(dst, src, t);
        }
        case 1u: {
            let s = src * t;
            return s + dst * (1.0 - clamp(s.a, 0.0, 1.0));
        }
        case 2u: {
            return vec4f(
                dst.rgb + src.rgb * t,
                clamp(dst.a + src.a * t * (1.0 - clamp(dst.a, 0.0, 1.0)), 0.0, 1.0),
            );
        }
        default: {
            if (dst.a <= 0.0) {
                return vec4f(0.0);
            }
            if (src.a <= 0.0) {
                return dst;
            }
            let d = dst.rgb / dst.a;
            let s = src.rgb / src.a;
            var blended: vec3f;
            switch params.mode {
                case 3u: {
                    blended = d + s * max(vec3f(1.0) - d, vec3f(0.0));
                }
                case 4u: {
                    blended = d * s;
                }
                case 5u: {
                    blended = blend_overlay(d, s);
                }
                default: {
                    blended = blend_soft_light(d, s);
                }
            }
            let w = t * clamp(src.a, 0.0, 1.0);
            let out_rgb = mix(d, blended, w);
            return vec4f(out_rgb * dst.a, dst.a);
        }
    }
}
";

fn layout_entries() -> [wgpu::BindGroupLayoutEntry; 3] {
    let unfiltered_texture = |binding| wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: false },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    };
    [
        unfiltered_texture(0),
        unfiltered_texture(1),
        buffer_layout(2, wgpu::BufferBindingType::Uniform, BLEND_PARAMS_SIZE),
    ]
}

#[derive(Default)]
pub(super) struct BlendPass {
    gpu: Option<BlendGpu>,
}

impl BlendPass {
    pub(super) fn admit(
        gpu: &GpuContext,
        format: wgpu::TextureFormat,
    ) -> Result<(), WgpuRenderError> {
        let entries = layout_entries();
        PipelineTarget::Raster {
            colors: &[format],
            depth: None,
            samples: 1,
            vertex_buffers: 0,
        }
        .admit(gpu, BLEND_LABEL, &[&entries])
    }

    pub(super) fn begin_frame(&mut self) {
        if let Some(gpu) = &mut self.gpu {
            gpu.bindings.begin_frame();
        }
    }

    pub(super) fn clear(&mut self) {
        self.gpu = None;
    }

    pub(super) fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        source: GraphTexture<'_>,
        effect: GraphTexture<'_>,
        mode: PostBlendMode,
        opacity: f32,
    ) -> Result<(), WgpuRenderError> {
        let source_id = source.allocation_id.ok_or(WgpuRenderError::InvalidTarget(
            "fullscreen blend source is not pooled",
        ))?;
        let effect_id = effect.allocation_id.ok_or(WgpuRenderError::InvalidTarget(
            "fullscreen blend effect scratch is not pooled",
        ))?;
        let params = BlendParams {
            mode: mode.as_u32(),
            opacity: opacity.clamp(0.0, 1.0),
            _pad0: 0,
            _pad1: 0,
        };
        let (uniform_buffer, uniform_id) = context.upload_buffer_with_allocation(
            BLEND_LABEL,
            wgpu::BufferUsages::UNIFORM,
            bytemuck::bytes_of(&params),
        )?;
        let device = context.device;
        if self.gpu.as_ref().is_some_and(|gpu| &gpu.device != device) {
            self.gpu = None;
        }
        let format = context.target.format;
        let pipeline_cache = context.pipeline_cache();
        let gpu = self.gpu.get_or_insert_with(|| BlendGpu::new(device));
        let pipeline = gpu.pipeline(format, pipeline_cache).clone();
        let key = [source_id, effect_id, uniform_id];
        let group = gpu.bindings.get(key, &key, || {
            let entries = [
                binding(0, wgpu::BindingResource::TextureView(source.target.view)),
                binding(1, wgpu::BindingResource::TextureView(effect.target.view)),
                binding(
                    2,
                    wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: &uniform_buffer,
                        offset: 0,
                        size: BLEND_PARAMS_SIZE,
                    }),
                ),
            ];
            bind_group_with_kind(
                device,
                BindGroupKind::PostProcess,
                BLEND_LABEL,
                &gpu.layout,
                &entries,
            )
        });
        let viewport = context.active_viewport();
        let mut render_pass = context.begin_color_pass(BLEND_LABEL, wgpu::LoadOp::Load);
        if let Some(viewport) = viewport {
            render_pass.set_scissor_rect(
                viewport.physical_x,
                viewport.physical_y,
                viewport.physical_width,
                viewport.physical_height,
            );
        }
        render_pass.set_pipeline(&pipeline);
        render_pass.set_bind_group(0, &group, &[]);
        render_pass.draw(0..3, 0..1);
        drop(render_pass);
        context.record_draw_calls(1);
        Ok(())
    }
}

struct BlendGpu {
    device: wgpu::Device,
    vertex: wgpu::ShaderModule,
    fragment: wgpu::ShaderModule,
    layout: wgpu::BindGroupLayout,
    pipeline_layout: wgpu::PipelineLayout,
    pipelines: HashMap<wgpu::TextureFormat, wgpu::RenderPipeline>,
    bindings: ResidencyBindGroupCache<[GpuAllocationId; 3]>,
}

impl BlendGpu {
    fn new(device: &wgpu::Device) -> Self {
        let entries = layout_entries();
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some(BLEND_LABEL),
            entries: &entries,
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some(BLEND_LABEL),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let vertex = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nara_post_fullscreen_vertex"),
            source: wgpu::ShaderSource::Wgsl(builtin::POST_PROCESS.into()),
        });
        let fragment = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some(BLEND_LABEL),
            source: wgpu::ShaderSource::Wgsl(BLEND_WGSL.into()),
        });
        Self {
            device: device.clone(),
            vertex,
            fragment,
            layout,
            pipeline_layout,
            pipelines: HashMap::new(),
            bindings: ResidencyBindGroupCache::default(),
        }
    }

    fn pipeline(
        &mut self,
        format: wgpu::TextureFormat,
        cache: Option<&wgpu::PipelineCache>,
    ) -> &wgpu::RenderPipeline {
        self.pipelines.entry(format).or_insert_with(|| {
            create_fullscreen_pipeline(
                &self.device,
                BLEND_LABEL,
                Some(&self.pipeline_layout),
                (&self.vertex, "vs_main"),
                (&self.fragment, "fs_blend"),
                format.into(),
                cache,
            )
        })
    }
}
