use std::{collections::HashMap, hash::Hash, mem::size_of};

use crate::gpu::{TextureCache, begin_color_pass, sampler_layout_entry, texture_layout_entry};

use super::Settings;

const SETTINGS_SIZE: Option<wgpu::BufferSize> = wgpu::BufferSize::new(size_of::<Settings>() as u64);

pub(super) fn buffer_layout(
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

pub(in crate::gpu) fn binding(
    binding: u32,
    resource: wgpu::BindingResource<'_>,
) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry { binding, resource }
}

pub(in crate::gpu) fn bind_group(
    device: &wgpu::Device,
    label: &str,
    layout: &wgpu::BindGroupLayout,
    entries: &[wgpu::BindGroupEntry<'_>],
) -> wgpu::BindGroup {
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some(label),
        layout,
        entries,
    })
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
        let unfiltered_textures =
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
            });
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

    fn bind_unfiltered_texture(
        &self,
        device: &wgpu::Device,
        view: &wgpu::TextureView,
    ) -> wgpu::BindGroup {
        bind_group(
            device,
            "nara_post_unfiltered_texture",
            &self.unfiltered_textures,
            &[binding(0, wgpu::BindingResource::TextureView(view))],
        )
    }

    fn bind_texture(&self, device: &wgpu::Device, view: &wgpu::TextureView) -> wgpu::BindGroup {
        bind_group(
            device,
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
        bind_group(
            device,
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
    pub(super) fn new(device: &wgpu::Device) -> Self {
        Self {
            layouts: Layouts::new(device),
            textures: BindingCache(HashMap::new()),
            unfiltered_textures: BindingCache(HashMap::new()),
            uniforms: BindingCache(HashMap::new()),
            mips: BindingCache(HashMap::new()),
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
        device: &wgpu::Device,
        view: &wgpu::TextureView,
    ) -> wgpu::BindGroup {
        self.textures
            .get_or_create(view, self.frame, || self.layouts.bind_texture(device, view))
            .clone()
    }

    pub(super) fn unfiltered_texture(
        &mut self,
        device: &wgpu::Device,
        view: &wgpu::TextureView,
    ) -> wgpu::BindGroup {
        self.unfiltered_textures
            .get_or_create(view, self.frame, || {
                self.layouts.bind_unfiltered_texture(device, view)
            })
            .clone()
    }

    pub(super) fn uniform(
        &mut self,
        device: &wgpu::Device,
        buffer: &wgpu::Buffer,
    ) -> wgpu::BindGroup {
        self.uniforms
            .get_or_create(buffer, self.frame, || {
                self.layouts.bind_uniform(device, buffer)
            })
            .clone()
    }

    pub(super) fn mips(&mut self, device: &wgpu::Device, texture: &wgpu::Texture) -> &[BoundMip] {
        self.mips.get_or_create(texture, self.frame, || {
            (0..texture.mip_level_count())
                .map(|base_mip_level| {
                    // Each pass samples and writes disjoint subresources of this texture.
                    let view = texture.create_view(&wgpu::TextureViewDescriptor {
                        base_mip_level,
                        mip_level_count: Some(1),
                        ..Default::default()
                    });
                    let group = self.layouts.bind_texture(device, &view);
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

pub(super) struct BindingCache<K, V>(pub(super) HashMap<K, (V, u64)>);

impl<K: Clone + Eq + Hash, V> BindingCache<K, V> {
    pub(super) fn prune(&mut self, frame: u64) {
        // Bind groups keep resources alive. Release working sets that the pool may have evicted.
        self.0
            .retain(|_, (_, used)| frame.saturating_sub(*used) <= 2);
    }

    pub(super) fn get_or_create(&mut self, key: &K, frame: u64, create: impl FnOnce() -> V) -> &V {
        if self.0.len() == TextureCache::MAX_ACTIVE
            && !self.0.contains_key(key)
            && let Some(oldest) = self
                .0
                .iter()
                .min_by_key(|(_, (_, used))| *used)
                .map(|(key, _)| key.clone())
        {
            self.0.remove(&oldest);
        }
        let (value, used) = self
            .0
            .entry(key.clone())
            .or_insert_with(|| (create(), frame));
        *used = frame;
        value
    }
}

pub(super) struct FullscreenPipeline {
    label: &'static str,
    pipeline: wgpu::RenderPipeline,
}

pub(in crate::gpu) fn create_fullscreen_pipeline(
    device: &wgpu::Device,
    label: &str,
    layout: Option<&wgpu::PipelineLayout>,
    (vertex, vertex_entry): (&wgpu::ShaderModule, &str),
    (fragment, fragment_entry): (&wgpu::ShaderModule, &str),
    target: wgpu::ColorTargetState,
) -> wgpu::RenderPipeline {
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(label),
        layout,
        vertex: wgpu::VertexState {
            module: vertex,
            entry_point: Some(vertex_entry),
            compilation_options: Default::default(),
            buffers: &[],
        },
        primitive: Default::default(),
        depth_stencil: None,
        multisample: Default::default(),
        fragment: Some(wgpu::FragmentState {
            module: fragment,
            entry_point: Some(fragment_entry),
            compilation_options: Default::default(),
            targets: &[Some(target)],
        }),
        multiview_mask: None,
        cache: None,
    })
}

impl FullscreenPipeline {
    pub(super) fn new(
        device: &wgpu::Device,
        shader: &wgpu::ShaderModule,
        layout: &wgpu::PipelineLayout,
        format: wgpu::TextureFormat,
        label: &'static str,
        [vertex, fragment]: [&'static str; 2],
        blend: Option<wgpu::BlendState>,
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
        );
        Self { label, pipeline }
    }

    pub(super) fn begin<'a>(
        &self,
        encoder: &'a mut wgpu::CommandEncoder,
        target: &'a wgpu::TextureView,
        load: wgpu::LoadOp<wgpu::Color>,
    ) -> wgpu::RenderPass<'a> {
        begin_color_pass(encoder, target, self.label, load)
    }

    pub(super) fn draw(&self, pass: &mut wgpu::RenderPass<'_>, groups: &[&wgpu::BindGroup]) {
        pass.set_pipeline(&self.pipeline);
        for (index, group) in groups.iter().enumerate() {
            pass.set_bind_group(index as u32, *group, &[]);
        }
        pass.draw(0..3, 0..1);
    }

    pub(super) fn draw_to(
        &self,
        encoder: &mut wgpu::CommandEncoder,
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
