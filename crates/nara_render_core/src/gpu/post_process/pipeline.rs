use std::mem::size_of;

use crate::gpu::{
    BindingCache, RenderPassContext, begin_color_pass, sampler_layout_entry, texture_layout_entry,
};

use super::Settings;

#[cfg(all(test, not(target_family = "wasm")))]
mod gpu_native {
    use super::*;
    use crate::gpu::{FrameReadback, RasterPipeline};
    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn bloom_rejects_invalid_zero_motion_but_keeps_stationary_history() {
        let gpu = crate::prepare_tests::gpu::shared_gpu(None);
        let d = gpu.device();
        let shader = |src: &'static str| {
            d.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("bloom differential"),
                source: wgpu::ShaderSource::Wgsl(src.into()),
            })
        };
        let vertex = shader(crate::shader::builtin::POST_PROCESS);
        let layouts = Layouts::new(d);
        let fmt = wgpu::TextureFormat::Rgba16Float;
        let pipe = RasterPipeline {
            vertex: (&vertex, "vs_main"),
            layout: Some(&layouts.bloom_extract),
            ..RasterPipeline::fullscreen(
                "bloom validity",
                &vertex,
                "fs_extract_temporal",
                &[Some(fmt.into()), Some(fmt.into())],
            )
        }
        .create(d);
        let texture = |width, height, format, usage| {
            d.create_texture(&wgpu::TextureDescriptor {
                label: Some("bloom fixture"),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                sample_count: 1,
                mip_level_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage,
                view_formats: &[],
                texture_binding_view_dimension: None,
            })
        };
        let input = |pixels: &[u8; 32]| {
            let t = texture(
                4,
                2,
                wgpu::TextureFormat::Rgba8Unorm,
                wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
            );
            gpu.queue().write_texture(
                t.as_image_copy(),
                pixels,
                wgpu::TexelCopyBufferLayout {
                    bytes_per_row: Some(16),
                    ..Default::default()
                },
                t.size(),
            );
            t.create_view(&Default::default())
        };
        let src = input(&std::array::from_fn(
            |i| if i / 4 % 2 == 0 { 255 } else { 0 },
        ));
        let prior = input(&[255; 32]);
        // Identical 2x2 color quads. The right quad has valid stationary vectors.
        let motion = input(&std::array::from_fn(|i| {
            if i % 4 == 3 && i / 4 % 4 >= 2 { 255 } else { 0 }
        }));
        let extent = crate::Extent2d::new(4, 2).unwrap();
        let mut values = Settings::new(
            Default::default(),
            extent,
            [0., 0., 4., 2.],
            crate::ViewportRect::from_extent(extent).unwrap(),
            fmt,
            0,
        );
        values.bloom_history = 1;
        values.bloom_velocity = 1;
        values.motion_region = crate::ImageRegion::full(extent)
            .unwrap()
            .try_into()
            .unwrap();
        let uniform = d.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: size_of::<Settings>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        gpu.queue()
            .write_buffer(&uniform, 0, bytemuck::bytes_of(&values));
        let groups = [
            layouts.bind_texture(d, &src),
            layouts.bind_uniform(d, &uniform),
            layouts.bind_texture(d, &prior),
            bind_bloom_extract_aux(&layouts.bloom_extract_aux, d, &motion, &src),
        ];
        let views = [0, 1].map(|_| {
            texture(
                2,
                1,
                fmt,
                wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            )
            .create_view(&Default::default())
        });
        let mut encoder = d.create_command_encoder(&Default::default());
        {
            let attachments = views.each_ref().map(|view| {
                Some(wgpu::RenderPassColorAttachment {
                    view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })
            });
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                color_attachments: &attachments,
                ..Default::default()
            });
            pass.set_pipeline(&pipe);
            for (i, g) in groups.iter().enumerate() {
                pass.set_bind_group(i as u32, g, &[]);
            }
            pass.draw(0..3, 0..1);
        }
        gpu.submit([encoder.finish()], &[]).unwrap();
        for v in views {
            let pixels = FrameReadback::default()
                .read_texture(&gpu, v.texture(), std::time::Duration::from_secs(10))
                .unwrap();
            let red = |i: usize| u16::from_le_bytes([pixels[i], pixels[i + 1]]);
            assert!(red(0) > 0 && red(0) < red(8), "{pixels:?}");
        }
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn bloom_mask_scales_and_exempts_highlights_across_all_extract_modes() {
        let gpu = crate::prepare_tests::gpu::shared_gpu(None);
        let d = gpu.device();
        let shader = d.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("bloom mask test"),
            source: wgpu::ShaderSource::Wgsl(crate::shader::builtin::POST_PROCESS.into()),
        });
        let layouts = Layouts::new(d);
        let fmt = wgpu::TextureFormat::Rgba16Float;
        let texture = |width, height, format, usage| {
            d.create_texture(&wgpu::TextureDescriptor {
                label: Some("bloom mask fixture"),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                sample_count: 1,
                mip_level_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage,
                view_formats: &[],
                texture_binding_view_dimension: None,
            })
        };
        // 6x2 bright HDR source (three 2x2 quads: left=exempt 0.0, middle=half 0.5, right=full 1.0).
        let src_tex = texture(
            6,
            2,
            wgpu::TextureFormat::Rgba8Unorm,
            wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
        );
        gpu.queue().write_texture(
            src_tex.as_image_copy(),
            &[255u8; 6 * 2 * 4],
            wgpu::TexelCopyBufferLayout {
                bytes_per_row: Some(6 * 4),
                ..Default::default()
            },
            src_tex.size(),
        );
        let src = src_tex.create_view(&Default::default());
        let mask_tex = texture(
            6,
            2,
            wgpu::TextureFormat::R8Unorm,
            wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
        );
        let mask_bytes: [u8; 12] = [0, 0, 128, 128, 255, 255, 0, 0, 128, 128, 255, 255];
        gpu.queue().write_texture(
            mask_tex.as_image_copy(),
            &mask_bytes,
            wgpu::TexelCopyBufferLayout {
                bytes_per_row: Some(6),
                ..Default::default()
            },
            mask_tex.size(),
        );
        let mask = mask_tex.create_view(&Default::default());
        let extent = crate::Extent2d::new(6, 2).unwrap();
        let mut values = Settings::new(
            Default::default(),
            extent,
            [0., 0., 6., 2.],
            crate::ViewportRect::from_extent(extent).unwrap(),
            fmt,
            0,
        );
        values.bloom_threshold = 0.25;
        values.has_bloom_mask = 1;
        values.motion_region = crate::ImageRegion::full(extent)
            .unwrap()
            .try_into()
            .unwrap();
        let uniform = d.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: size_of::<Settings>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        gpu.queue()
            .write_buffer(&uniform, 0, bytemuck::bytes_of(&values));
        let groups = [
            layouts.bind_texture(d, &src),
            layouts.bind_uniform(d, &uniform),
            layouts.bind_texture(d, &src),
            bind_bloom_extract_aux(&layouts.bloom_extract_aux, d, &src, &mask),
        ];
        for (entry, targets) in [
            ("fs_extract_masked", 1usize),
            ("fs_extract_karis_masked", 1),
            ("fs_extract_temporal", 2),
        ] {
            let color_targets = [Some(fmt.into()), Some(fmt.into())];
            let pipe = RasterPipeline {
                vertex: (&shader, "vs_main"),
                layout: Some(&layouts.bloom_extract),
                ..RasterPipeline::fullscreen(entry, &shader, entry, &color_targets[..targets])
            }
            .create(d);
            let views: Vec<_> = (0..targets)
                .map(|_| {
                    texture(
                        3,
                        1,
                        fmt,
                        wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                    )
                    .create_view(&Default::default())
                })
                .collect();
            let mut encoder = d.create_command_encoder(&Default::default());
            {
                let attachments: Vec<_> = views
                    .iter()
                    .map(|view| {
                        Some(wgpu::RenderPassColorAttachment {
                            view,
                            depth_slice: None,
                            resolve_target: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                                store: wgpu::StoreOp::Store,
                            },
                        })
                    })
                    .collect();
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    color_attachments: &attachments,
                    ..Default::default()
                });
                pass.set_pipeline(&pipe);
                for (i, g) in groups.iter().enumerate() {
                    pass.set_bind_group(i as u32, g, &[]);
                }
                pass.draw(0..3, 0..1);
            }
            gpu.submit([encoder.finish()], &[]).unwrap();
            let pixels = FrameReadback::default()
                .read_texture(&gpu, views[0].texture(), std::time::Duration::from_secs(10))
                .unwrap();
            let red = |x: usize| {
                let offset = x * 8;
                u16::from_le_bytes([pixels[offset], pixels[offset + 1]])
            };
            assert_eq!(red(0), 0, "{entry}: exempt quad must produce 0 bloom");
            assert!(
                red(1) > 0 && red(1) < red(2),
                "{entry}: half weight ({}) must be strictly between 0 and full ({})",
                red(1),
                red(2)
            );
        }

        // Unmasked non-temporal extract entrypoints keep the 2-group fast path (`with_settings`).
        for entry in ["fs_extract", "fs_extract_karis"] {
            let pipe = RasterPipeline {
                vertex: (&shader, "vs_main"),
                layout: Some(&layouts.with_settings),
                ..RasterPipeline::fullscreen(entry, &shader, entry, &[Some(fmt.into())])
            }
            .create(d);
            let out = texture(
                3,
                1,
                fmt,
                wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            )
            .create_view(&Default::default());
            let mut encoder = d.create_command_encoder(&Default::default());
            {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &out,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    ..Default::default()
                });
                pass.set_pipeline(&pipe);
                pass.set_bind_group(0, &groups[0], &[]);
                pass.set_bind_group(1, &groups[1], &[]);
                pass.draw(0..3, 0..1);
            }
            gpu.submit([encoder.finish()], &[]).unwrap();
            let pixels = FrameReadback::default()
                .read_texture(&gpu, out.texture(), std::time::Duration::from_secs(10))
                .unwrap();
            let red = |x: usize| {
                let offset = x * 8;
                u16::from_le_bytes([pixels[offset], pixels[offset + 1]])
            };
            assert!(red(0) > 0, "{entry}: unmasked quad must produce bloom");
            assert_eq!(red(0), red(1), "{entry}: unmasked path ignores bloom mask");
            assert_eq!(red(1), red(2), "{entry}: unmasked path ignores bloom mask");
        }
    }
}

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

pub(super) fn bloom_extract_aux_layout(device: &wgpu::Device) -> wgpu::BindGroupLayout {
    let unfiltered = |binding| wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: false },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    };
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("nara_post_bloom_extract_aux_layout"),
        entries: &[unfiltered(0), unfiltered(1)],
    })
}

pub(super) fn bind_bloom_extract_aux(
    layout: &wgpu::BindGroupLayout,
    device: &wgpu::Device,
    velocity: &wgpu::TextureView,
    bloom_mask: &wgpu::TextureView,
) -> wgpu::BindGroup {
    crate::gpu::bind_group_with_kind(
        device,
        crate::gpu::BindGroupKind::PostProcess,
        "nara_post_bloom_extract_aux",
        layout,
        &[
            binding(0, wgpu::BindingResource::TextureView(velocity)),
            binding(1, wgpu::BindingResource::TextureView(bloom_mask)),
        ],
    )
}

pub(super) struct Layouts {
    pub(super) textures: wgpu::BindGroupLayout,
    pub(super) unfiltered_textures: wgpu::BindGroupLayout,
    pub(super) bloom_extract_aux: wgpu::BindGroupLayout,
    uniforms: wgpu::BindGroupLayout,
    pub(super) linear_sampler: wgpu::Sampler,
    pub(super) sample: wgpu::PipelineLayout,
    pub(super) with_settings: wgpu::PipelineLayout,
    pub(super) composite_bloom: wgpu::PipelineLayout,
    pub(super) composite_exposure: wgpu::PipelineLayout,
    pub(super) bloom_extract: wgpu::PipelineLayout,
}

impl Layouts {
    fn new(device: &wgpu::Device) -> Self {
        let textures = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_post_texture_layout"),
            entries: &[texture_layout_entry(0), sampler_layout_entry(1)],
        });
        let unfiltered_textures = unfiltered_layout(device);
        let bloom_extract_aux = bloom_extract_aux_layout(device);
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
        let bloom_extract = pipeline_layout(
            "nara_post_bloom_extract",
            &[
                Some(&textures),
                Some(&uniforms),
                Some(&textures),
                Some(&bloom_extract_aux),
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
            bloom_extract_aux,
            uniforms,
            linear_sampler,
            sample,
            with_settings,
            composite_bloom,
            composite_exposure,
            bloom_extract,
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
    bloom_aux: BindingCache<(wgpu::TextureView, wgpu::TextureView), wgpu::BindGroup>,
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
            bloom_aux: BindingCache::default(),
            uniforms: BindingCache::default(),
            mips: BindingCache::default(),
            frame: 0,
        }
    }

    pub(super) fn begin_frame(&mut self) {
        self.frame = self.frame.saturating_add(1);
        self.textures.prune(self.frame);
        self.unfiltered_textures.prune(self.frame);
        self.bloom_aux.prune(self.frame);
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

    pub(super) fn bloom_aux(
        &mut self,
        context: &mut RenderPassContext<'_>,
        velocity: &wgpu::TextureView,
        bloom_mask: &wgpu::TextureView,
    ) -> wgpu::BindGroup {
        let key = (velocity.clone(), bloom_mask.clone());
        self.bloom_aux
            .get_or_create(&key, self.frame, || {
                bind_bloom_extract_aux(
                    &self.layouts.bloom_extract_aux,
                    context.device,
                    velocity,
                    bloom_mask,
                )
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
