use std::mem::size_of;

use crate::gpu::{
    BindingCache, RenderPassContext, begin_color_pass, sampler_layout_entry, texture_layout_entry,
};

use super::Settings;

const SETTINGS_SIZE: Option<wgpu::BufferSize> = wgpu::BufferSize::new(size_of::<Settings>() as u64);

/// Builds a fragment-visible buffer bind group layout entry without dynamic offsets.
pub fn buffer_layout(
    binding: u32,
    ty: wgpu::BufferBindingType,
    min_binding_size: Option<wgpu::BufferSize>,
) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Buffer {
            ty,
            has_dynamic_offset: false,
            min_binding_size,
        },
        count: None,
    }
}

pub(in crate::gpu) use crate::gpu::{bind_group, binding};

pub(super) fn unfiltered_layout(device: &wgpu::Device) -> wgpu::BindGroupLayout {
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("nara_post_unfiltered_texture_layout"),
        entries: &[wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: false },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        }],
    })
}

pub(super) fn bind_unfiltered_texture(
    layout: &wgpu::BindGroupLayout,
    device: &wgpu::Device,
    view: &wgpu::TextureView,
) -> wgpu::BindGroup {
    crate::gpu::bind_group_with_kind(
        device,
        crate::gpu::BindGroupKind::PostProcess,
        "nara_post_unfiltered_texture",
        layout,
        &[binding(0, wgpu::BindingResource::TextureView(view))],
    )
}

pub(super) struct Layouts {
    textures: wgpu::BindGroupLayout,
    unfiltered_textures: wgpu::BindGroupLayout,
    uniforms: wgpu::BindGroupLayout,
    linear_sampler: wgpu::Sampler,
    pub(super) sample: wgpu::PipelineLayout,
    pub(super) with_settings: wgpu::PipelineLayout,
    pub(super) composite_bloom: wgpu::PipelineLayout,
    pub(super) composite_exposure: wgpu::PipelineLayout,
}

impl Layouts {
    fn new(device: &wgpu::Device) -> Self {
        let textures = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_post_texture_layout"),
            entries: &[texture_layout_entry(0), sampler_layout_entry(1)],
        });
        let unfiltered_textures = unfiltered_layout(device);
        let uniforms = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_post_settings_layout"),
            entries: &[buffer_layout(
                0,
                wgpu::BufferBindingType::Uniform,
                SETTINGS_SIZE,
            )],
        });
        let pipeline_layout = |label, bindings: &[Option<&wgpu::BindGroupLayout>]| {
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some(label),
                bind_group_layouts: bindings,
                immediate_size: 0,
            })
        };
        let sample = pipeline_layout("nara_post_sample", &[Some(&textures)]);
        let with_settings = pipeline_layout(
            "nara_post_with_settings",
            &[Some(&textures), Some(&uniforms)],
        );
        let composite_bloom = pipeline_layout(
            "nara_post_with_bloom",
            &[Some(&textures), Some(&uniforms), Some(&textures)],
        );
        let composite_exposure = pipeline_layout(
            "nara_post_with_exposure",
            &[
                Some(&textures),
                Some(&uniforms),
                Some(&textures),
                Some(&unfiltered_textures),
            ],
        );
        let linear_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("nara_bloom_linear_sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Self {
            textures,
            unfiltered_textures,
            uniforms,
            linear_sampler,
            sample,
            with_settings,
            composite_bloom,
            composite_exposure,
        }
    }

    fn bind_texture(&self, device: &wgpu::Device, view: &wgpu::TextureView) -> wgpu::BindGroup {
        crate::gpu::bind_group_with_kind(
            device,
            crate::gpu::BindGroupKind::PostProcess,
            "nara_post_texture",
            &self.textures,
            &[
                binding(0, wgpu::BindingResource::TextureView(view)),
                binding(1, wgpu::BindingResource::Sampler(&self.linear_sampler)),
            ],
        )
    }

    fn bind_uniform(&self, device: &wgpu::Device, buffer: &wgpu::Buffer) -> wgpu::BindGroup {
        let resource = wgpu::BindingResource::Buffer(wgpu::BufferBinding {
            buffer,
            offset: 0,
            size: SETTINGS_SIZE,
        });
        crate::gpu::bind_group_with_kind(
            device,
            crate::gpu::BindGroupKind::PostProcess,
            "nara_post_settings",
            &self.uniforms,
            &[binding(0, resource)],
        )
    }
}

/// Texture bindings stay reusable when the frame ring rotates to another uniform buffer.
pub(super) struct PostProcessBindings {
    pub(super) layouts: Layouts,
    textures: BindingCache<wgpu::TextureView, wgpu::BindGroup>,
    unfiltered_textures: BindingCache<wgpu::TextureView, wgpu::BindGroup>,
    uniforms: BindingCache<wgpu::Buffer, wgpu::BindGroup>,
    mips: BindingCache<wgpu::Texture, Vec<BoundMip>>,
    frame: u64,
}

impl PostProcessBindings {
    /// Compiles a fullscreen triangle pipeline reading both entry points from `shader`.
    pub fn new(device: &wgpu::Device) -> Self {
        Self {
            layouts: Layouts::new(device),
            textures: BindingCache::default(),
            unfiltered_textures: BindingCache::default(),
            uniforms: BindingCache::default(),
            mips: BindingCache::default(),
            frame: 0,
        }
    }

    pub(super) fn begin_frame(&mut self) {
        self.frame = self.frame.saturating_add(1);
        self.textures.prune(self.frame);
        self.unfiltered_textures.prune(self.frame);
        self.uniforms.prune(self.frame);
        self.mips.prune(self.frame);
    }

    pub(super) fn texture(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &wgpu::TextureView,
    ) -> wgpu::BindGroup {
        self.textures
            .get_or_create(view, self.frame, || {
                self.layouts.bind_texture(context.device, view)
            })
            .clone()
    }

    pub(super) fn unfiltered_texture(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &wgpu::TextureView,
    ) -> wgpu::BindGroup {
        self.unfiltered_textures
            .get_or_create(view, self.frame, || {
                bind_unfiltered_texture(&self.layouts.unfiltered_textures, context.device, view)
            })
            .clone()
    }

    pub(super) fn uniform(
        &mut self,
        context: &mut RenderPassContext<'_>,
        buffer: &wgpu::Buffer,
    ) -> wgpu::BindGroup {
        self.uniforms
            .get_or_create(buffer, self.frame, || {
                self.layouts.bind_uniform(context.device, buffer)
            })
            .clone()
    }

    pub(super) fn mips(
        &mut self,
        context: &mut RenderPassContext<'_>,
        texture: &wgpu::Texture,
    ) -> &[BoundMip] {
        self.mips.get_or_create(texture, self.frame, || {
            (0..texture.mip_level_count())
                .map(|base_mip_level| {
                    // Each pass samples and writes disjoint subresources of this texture.
                    let view = texture.create_view(&wgpu::TextureViewDescriptor {
                        base_mip_level,
                        mip_level_count: Some(1),
                        ..Default::default()
                    });
                    let group = self.layouts.bind_texture(context.device, &view);
                    BoundMip { view, group }
                })
                .collect()
        })
    }
}

pub(super) struct BoundMip {
    pub(super) view: wgpu::TextureView,
    pub(super) group: wgpu::BindGroup,
}

/// Fullscreen triangle render pipeline paired with its debug label.
pub struct FullscreenPipeline {
    label: &'static str,
    pipeline: wgpu::RenderPipeline,
}

/// Creates a fullscreen triangle render pipeline with explicit vertex and fragment stages.
pub fn create_fullscreen_pipeline(
    device: &wgpu::Device,
    label: &str,
    layout: Option<&wgpu::PipelineLayout>,
    (vertex, vertex_entry): (&wgpu::ShaderModule, &str),
    (fragment, fragment_entry): (&wgpu::ShaderModule, &str),
    target: wgpu::ColorTargetState,
    cache: Option<&wgpu::PipelineCache>,
) -> wgpu::RenderPipeline {
    crate::gpu::RasterPipeline {
        vertex: (vertex, vertex_entry),
        layout,
        cache,
        ..crate::gpu::RasterPipeline::fullscreen(label, fragment, fragment_entry, &[Some(target)])
    }
    .create(device)
}

impl FullscreenPipeline {
    /// Compiles a fullscreen triangle pipeline reading both entry points from `shader`.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        device: &wgpu::Device,
        shader: &wgpu::ShaderModule,
        layout: &wgpu::PipelineLayout,
        format: wgpu::TextureFormat,
        label: &'static str,
        [vertex, fragment]: [&'static str; 2],
        blend: Option<wgpu::BlendState>,
        cache: Option<&wgpu::PipelineCache>,
    ) -> Self {
        let target = wgpu::ColorTargetState {
            format,
            blend,
            write_mask: wgpu::ColorWrites::ALL,
        };
        let pipeline = create_fullscreen_pipeline(
            device,
            label,
            Some(layout),
            (shader, vertex),
            (shader, fragment),
            target,
            cache,
        );
        Self { label, pipeline }
    }

    /// Begins a single-attachment color pass targeting `target` with `load`.
    pub fn begin<'a>(
        &self,
        encoder: &'a mut (impl crate::gpu::PassEncoder + ?Sized),
        target: &'a wgpu::TextureView,
        load: wgpu::LoadOp<wgpu::Color>,
    ) -> wgpu::RenderPass<'a> {
        begin_color_pass(encoder, target, self.label, load)
    }

    /// Binds this pipeline and `groups`, then draws a single fullscreen triangle.
    pub fn draw(&self, pass: &mut wgpu::RenderPass<'_>, groups: &[&wgpu::BindGroup]) {
        pass.set_pipeline(&self.pipeline);
        for (index, group) in groups.iter().enumerate() {
            pass.set_bind_group(index as u32, *group, &[]);
        }
        pass.draw(0..3, 0..1);
    }

    /// Clears `target` to transparent black and draws a single fullscreen triangle.
    pub fn draw_to(
        &self,
        encoder: &mut (impl crate::gpu::PassEncoder + ?Sized),
        target: &wgpu::TextureView,
        groups: &[&wgpu::BindGroup],
    ) {
        let mut pass = self.begin(
            encoder,
            target,
            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
        );
        self.draw(&mut pass, groups);
    }
}
