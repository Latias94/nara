use super::*;

pub(super) fn viewport_bounds(viewport: ViewportRect, extent: Extent2d) -> [u32; 4] {
    let x = viewport.physical_x;
    let y = viewport.physical_y;
    [
        x,
        y,
        x.saturating_add(viewport.physical_width).min(extent.width),
        y.saturating_add(viewport.physical_height)
            .min(extent.height),
    ]
}

#[derive(Clone, Eq, Hash, PartialEq)]
pub(super) struct OutlineViewports {
    buffer: wgpu::Buffer,
    size: wgpu::BufferSize,
}

impl OutlineViewports {
    pub(super) fn upload(
        context: &mut RenderPassContext<'_>,
        viewports: &[[u32; 4]],
    ) -> Result<Self, WgpuRenderError> {
        let bytes = bytemuck::cast_slice(viewports);
        let size = wgpu::BufferSize::new(bytes.len() as u64)
            .filter(|size| size.get() <= context.device.limits().max_storage_buffer_binding_size)
            .ok_or(WgpuRenderError::Capacity("selection outline viewports"))?;
        let buffer = context.upload_buffer(
            "nara_selection_outline_viewports",
            wgpu::BufferUsages::STORAGE,
            bytes,
        )?;
        Ok(Self { buffer, size })
    }
}

const EFFECT_UNIFORM_BYTES: u64 = 80;

pub(super) enum Effect<'a> {
    Fxaa([f32; 8]),
    ColorGrading {
        luts: [&'a wgpu::TextureView; 2],
        source_id: Option<GpuAllocationId>,
        parameters: [f32; 20],
    },
    SelectionOutline {
        mask: &'a wgpu::TextureView,
        parameters: [f32; 8],
        viewports: Option<&'a OutlineViewports>,
    },
}

impl Effect<'_> {
    fn entry(&self) -> (&'static str, &'static str) {
        match self {
            Self::Fxaa(_) => ("nara_fxaa", "fs_fxaa"),
            Self::ColorGrading { .. } => ("nara_color_grading", "fs_color_grading"),
            Self::SelectionOutline {
                viewports: Some(_), ..
            } => ("nara_selection_outline_views", "fs_selection_outline_views"),
            Self::SelectionOutline { .. } => ("nara_selection_outline", "fs_selection_outline"),
        }
    }

    fn uses_sampler(&self) -> bool {
        matches!(self, Self::ColorGrading { .. })
    }

    fn uses_viewport(&self) -> bool {
        !matches!(self, Self::ColorGrading { .. })
    }

    fn uniform_parameters(&self) -> [f32; 20] {
        match self {
            Self::ColorGrading { parameters, .. } => *parameters,
            Self::Fxaa(parameters) | Self::SelectionOutline { parameters, .. } => {
                let mut padded = [0.0; 20];
                padded[..8].copy_from_slice(parameters);
                padded
            }
        }
    }

    fn extra(&self) -> impl Iterator<Item = (wgpu::BindGroupLayoutEntry, &wgpu::TextureView)> {
        use wgpu::{BindingType, ShaderStages, TextureSampleType, TextureViewDimension as Dim};
        let extras = match self {
            Self::ColorGrading { luts, .. } => [
                Some((3, Dim::D3, true, luts[0])),
                Some((4, Dim::D3, true, luts[1])),
            ],
            Self::SelectionOutline { mask, .. } => [Some((7, Dim::D2, false, *mask)), None],
            _ => [None, None],
        };
        extras
            .into_iter()
            .flatten()
            .map(|(binding, dimension, filterable, view)| {
                (
                    wgpu::BindGroupLayoutEntry {
                        binding,
                        visibility: ShaderStages::FRAGMENT,
                        ty: BindingType::Texture {
                            sample_type: TextureSampleType::Float { filterable },
                            view_dimension: dimension,
                            multisampled: false,
                        },
                        count: None,
                    },
                    view,
                )
            })
    }

    fn viewports(&self) -> Option<&OutlineViewports> {
        match self {
            Self::SelectionOutline { viewports, .. } => *viewports,
            _ => None,
        }
    }
}

#[derive(Default)]
pub(super) struct EffectState {
    native: Option<EffectGpu>,
    pub(super) frame: u64,
}

impl EffectState {
    pub(super) fn invalidate_texture(&mut self, view: &wgpu::TextureView) {
        if let Some(native) = &mut self.native {
            native.bindings.retain(|key| !key.extra.contains(view));
        }
    }

    pub(super) fn retain_live_bindings(&mut self) {
        if let Some(native) = &mut self.native {
            native
                .bindings
                .retain(|key| key.allocations.iter().flatten().all(|id| id.is_live()));
        }
    }

    pub(super) fn begin_frame(&mut self) {
        self.frame = self.frame.saturating_add(1);
        if let Some(native) = &mut self.native {
            native.bindings.prune(self.frame);
            native.viewport_uniforms.prune(self.frame);
        }
    }

    pub(super) fn uses_another_device(&self, device: &wgpu::Device) -> bool {
        self.native
            .as_ref()
            .is_some_and(|native| &native.device != device)
    }

    pub(super) fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        source: &wgpu::TextureView,
        effect: Effect<'_>,
    ) -> Result<(), WgpuRenderError> {
        let device = context.device;
        if self.uses_another_device(device) {
            self.native = None;
        }
        let native = self
            .native
            .get_or_insert_with(|| EffectGpu::new(device, context.pipeline_cache(), &effect));
        let uniform_data = effect.uniform_parameters();
        let (uniform, uniform_id) = context.upload_buffer_with_allocation(
            "nara_post_effect_parameters",
            wgpu::BufferUsages::UNIFORM,
            bytemuck::bytes_of(&uniform_data),
        )?;
        let viewport_uniform = if effect.uses_viewport() {
            let extent = context.target.extent;
            let bounds = context
                .active_viewport()
                .map_or([0, 0, extent.width, extent.height], |viewport| {
                    viewport_bounds(viewport, extent)
                });
            Some(
                native
                    .viewport_uniforms
                    .get_or_create(&bounds, self.frame, || {
                        // Different viewports in one submission need their own immutable bounds.
                        let buffer = context.create_buffer(&wgpu::BufferDescriptor {
                            label: Some("nara_post_effect_viewport"),
                            size: 16,
                            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                            mapped_at_creation: false,
                        });
                        context.write_buffer(&buffer, 0, bytemuck::bytes_of(&bounds));
                        buffer
                    }),
            )
        } else {
            None
        };
        let key = EffectBinding {
            source: source.clone(),
            uniform: uniform.clone(),
            extra: effect.extra().map(|(_, view)| view.clone()).collect(),
            allocations: match effect {
                Effect::ColorGrading { source_id, .. } => [source_id, Some(uniform_id)],
                _ => [None; 2],
            },
            viewports: effect.viewports().cloned(),
            viewport_uniform: viewport_uniform.cloned(),
        };
        let group = native.bindings.get_or_create(&key, self.frame, || {
            use wgpu::BindingResource::{Buffer, Sampler, TextureView};

            let mut entries = Vec::with_capacity(6);
            entries.push(binding(0, TextureView(source)));
            if let Some(sampler) = &native.sampler {
                entries.push(binding(1, Sampler(sampler)));
            }
            entries.push(binding(
                2,
                Buffer(wgpu::BufferBinding {
                    buffer: &uniform,
                    offset: 0,
                    size: std::num::NonZeroU64::new(EFFECT_UNIFORM_BYTES),
                }),
            ));
            for (layout, texture) in effect.extra() {
                entries.push(binding(layout.binding, TextureView(texture)));
            }
            if let Some(viewports) = effect.viewports() {
                let resource = Buffer(wgpu::BufferBinding {
                    buffer: &viewports.buffer,
                    offset: 0,
                    size: Some(viewports.size),
                });
                entries.push(binding(5, resource));
            }
            if let Some(viewport) = viewport_uniform {
                entries.push(binding(6, viewport.as_entire_binding()));
            }
            bind_group_with_kind(
                device,
                BindGroupKind::PostProcess,
                effect.entry().0,
                &native.layout,
                &entries,
            )
        });
        context.insert_debug_marker(match effect {
            Effect::Fxaa(_) => "post.fxaa",
            Effect::ColorGrading { .. } => "post.color_grading",
            Effect::SelectionOutline { .. } => "post.selection_outline",
        });
        let mut pass = context.begin_color_pass(
            effect.entry().0,
            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
        );
        native.pipeline.draw(&mut pass, &[group]);
        drop(pass);
        context.record_draw_calls(1);
        Ok(())
    }
}

#[derive(Clone, Eq, Hash, PartialEq)]
struct EffectBinding {
    source: wgpu::TextureView,
    uniform: wgpu::Buffer,
    extra: Vec<wgpu::TextureView>,
    allocations: [Option<GpuAllocationId>; 2],
    viewports: Option<OutlineViewports>,
    viewport_uniform: Option<wgpu::Buffer>,
}

struct EffectGpu {
    device: wgpu::Device,
    layout: wgpu::BindGroupLayout,
    sampler: Option<wgpu::Sampler>,
    viewport_uniforms: BindingCache<[u32; 4], wgpu::Buffer>,
    pipeline: FullscreenPipeline,
    bindings: BindingCache<EffectBinding, wgpu::BindGroup>,
}

impl EffectGpu {
    fn new(
        device: &wgpu::Device,
        cache: Option<&wgpu::PipelineCache>,
        effect: &Effect<'_>,
    ) -> Self {
        let (label, fragment) = effect.entry();
        let mut entries = vec![texture_layout_entry(0)];
        let sampler = effect.uses_sampler().then(|| {
            entries.push(sampler_layout_entry(1));
            device.create_sampler(&wgpu::SamplerDescriptor {
                label: Some(label),
                mag_filter: wgpu::FilterMode::Linear,
                min_filter: wgpu::FilterMode::Linear,
                ..Default::default()
            })
        });
        use wgpu::BufferBindingType::{Storage, Uniform};
        let size = wgpu::BufferSize::new(16);
        entries.push(buffer_layout(
            2,
            Uniform,
            wgpu::BufferSize::new(EFFECT_UNIFORM_BYTES),
        ));
        entries.extend(effect.extra().map(|(entry, _)| entry));
        if effect.viewports().is_some() {
            entries.push(buffer_layout(5, Storage { read_only: true }, size));
        }
        if effect.uses_viewport() {
            entries.push(buffer_layout(6, Uniform, size));
        }
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some(label),
            entries: &entries,
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some(label),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nara_post_effects"),
            source: wgpu::ShaderSource::Wgsl(crate::shader::builtin::POST_EFFECTS.into()),
        });
        Self {
            device: device.clone(),
            layout,
            sampler,
            viewport_uniforms: BindingCache::default(),
            pipeline: FullscreenPipeline::new(
                device,
                &shader,
                &pipeline_layout,
                HDR_SCENE_FORMAT,
                label,
                ["vs_main", fragment],
                None,
                cache,
            ),
            bindings: BindingCache::default(),
        }
    }
}
