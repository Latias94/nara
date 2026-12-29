use crate::shader::builtin::{
    LIGHTING_2D, LIGHTING_2D_RASTER, SHADOW_FIELD_2D, SHADOW_FIELD_2D_EVALUATE_WORKGROUP_SIZE,
    SHADOW_FIELD_2D_FLOOD_WORKGROUP_SIZE, SHADOW_FIELD_2D_SEED_WORKGROUP_SIZE, TILED_LIGHTS_2D,
    TILED_LIGHTS_2D_BIN_LIGHTS_WORKGROUP_SIZE,
    dispatch::{dispatch_workgroups_2d, dispatch_workgroups_3d},
};
use crate::sprite_render::surface::LightingDraw2d;
use nara_render_core::{
    ViewportRect,
    gpu::{
        BindGroupKey, BindGroupResource, LayoutEntries, PhysicalImageRevision, RenderPipelineCache,
        ResidencyBindGroupCache, texture_layout_entry,
    },
};

use super::resources::{DISTANCE_FORMAT, GpuView, JUMP_COUNT, SEED_FORMAT, TILE_WORDS, tile_grid};
use super::{
    LABEL, LightingLayers, LightingTier, RenderPassContext, ShadowGrid, ShadowViews, SurfaceMap,
    WgpuRenderError,
};

const _: () = {
    // Binning writes one invocation per tile word without padding the domain.
    let [x, y, z] = TILED_LIGHTS_2D_BIN_LIGHTS_WORKGROUP_SIZE;
    assert!(x == 1 && y == 1 && TILE_WORDS.is_multiple_of(z));
    assert!(SHADOW_FIELD_2D_SEED_WORKGROUP_SIZE[2] == 1);
    assert!(SHADOW_FIELD_2D_FLOOD_WORKGROUP_SIZE[2] == 1);
    assert!(SHADOW_FIELD_2D_EVALUATE_WORKGROUP_SIZE[2] == 1);
};

#[path = "gi.rs"]
pub(super) mod gi;
const GI: u32 = 10;
const GI_ARRAY: wgpu::BindingType = LayoutEntries::sampled(
    wgpu::TextureSampleType::Float { filterable: false },
    wgpu::TextureViewDimension::D2Array,
    false,
);

const COPY: &str = "nara.2d.lighting.unlit";

pub(super) struct UnlitComposite {
    shader: wgpu::ShaderModule,
    layout: wgpu::BindGroupLayout,
    pipeline_layout: wgpu::PipelineLayout,
    cache: RenderPipelineCache<wgpu::TextureFormat>,
    groups: BindGroups,
}

impl UnlitComposite {
    pub(super) fn new(device: &wgpu::Device) -> Self {
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some(COPY),
            entries: &unlit_entries(),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some(COPY),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        Self {
            shader: shader(
                device,
                COPY,
                nara_render_core::shader::builtin::POST_PROCESS,
            ),
            layout,
            pipeline_layout,
            cache: RenderPipelineCache::new(device, 8),
            groups: BindGroups::default(),
        }
    }

    pub(super) fn begin_frame(&mut self) {
        self.groups.begin_frame();
    }

    pub(super) fn draw(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        view: &nara_render_core::ExtractedView,
        layers: &LightingLayers<'_>,
        frame: u64,
    ) -> Result<(), WgpuRenderError> {
        use nara_render_core::{
            ViewLoadOp,
            gpu::{RasterPipeline, premultiplied_clear_color},
        };
        let pipeline_cache = ctx.pipeline_cache();
        let (pipeline, ()) = self
            .cache
            .get_or_try_create(ctx.target.format, frame, |device| {
                let colors = [Some(wgpu::ColorTargetState {
                    format: ctx.target.format,
                    blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })];
                let mut raster =
                    RasterPipeline::fullscreen(COPY, &self.shader, "fs_passthrough", &colors);
                raster.vertex = (&self.shader, "vs_main");
                raster.layout = Some(&self.pipeline_layout);
                raster.cache = pipeline_cache;
                Ok((raster.create(device), ()))
            })?;
        let group = self.groups.get(
            ctx.device,
            &self.layout,
            [layers.residency[0], None],
            &[texture(0, layers.lit.view)],
        );
        let load = match view.load {
            ViewLoadOp::Clear(color) => wgpu::LoadOp::Clear(premultiplied_clear_color(color)),
            _ => wgpu::LoadOp::Load,
        };
        composite_pass(ctx, view.viewport, load, (pipeline, group), None);
        Ok(())
    }
}

pub(super) struct Pipelines {
    gi: Option<gi::Kernels>,
    gi_fallback: Option<wgpu::TextureView>,
    binning: Option<ComputeKernel>,
    shadows: Option<ShadowKernels>,
    composite: CompositePipelines,
    normal_groups: BindGroups,
    pub(super) tier: LightingTier,
}

impl Pipelines {
    pub(super) fn new(
        device: &wgpu::Device,
        cache: Option<&wgpu::PipelineCache>,
        tier: LightingTier,
    ) -> Self {
        Self {
            gi: None,
            gi_fallback: None,
            binning: None,
            shadows: None,
            composite: CompositePipelines::new(device, cache, tier),
            normal_groups: BindGroups::default(),
            tier,
        }
    }

    pub(super) fn begin_frame(&mut self) {
        if let Some(gi) = &mut self.gi {
            gi.begin_frame();
        }
        if let Some(kernel) = &mut self.binning {
            kernel.groups.begin_frame();
        }
        if let Some(kernels) = &mut self.shadows {
            for kernel in [&mut kernels.seed, &mut kernels.flood, &mut kernels.evaluate] {
                kernel.groups.begin_frame();
            }
        }
        self.composite.rgb_groups.begin_frame();
        self.composite.alpha_groups.begin_frame();
        self.normal_groups.begin_frame();
    }

    pub(super) fn bin(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        view: &GpuView,
        viewport: ViewportRect,
    ) -> Result<(), WgpuRenderError> {
        if view.light_count() == 0 {
            return Ok(());
        }
        let kernel = self.binning.get_or_insert_with(|| {
            let shader = shader(ctx.device, "nara_2d_tile_lights", TILED_LIGHTS_2D());
            ComputeKernel::new(
                ctx.device,
                ctx.pipeline_cache(),
                &shader,
                "bin_lights",
                &bin_entries(),
            )
        });
        let entries = [
            view.uniform.binding(1)?,
            view.lights.binding(3)?,
            view.tiles.binding(4)?,
        ];
        let [cols, rows] = tile_grid(viewport);
        let groups = dispatch_workgroups_3d(
            [cols, rows, TILE_WORDS],
            TILED_LIGHTS_2D_BIN_LIGHTS_WORKGROUP_SIZE,
        );
        kernel.dispatch(ctx, [None; 2], groups, &entries);
        Ok(())
    }

    pub(super) fn shadow(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        view: &GpuView,
        grid: ShadowGrid,
        field: &ShadowViews,
    ) -> Result<(), WgpuRenderError> {
        let kernels = self.shadows.get_or_insert_with(|| ShadowKernels::new(ctx));
        let pixels = [grid.extent.width, grid.extent.height];
        let [a, b] = &field.seeds;
        kernels.seed.dispatch(
            ctx,
            field.residency,
            dispatch_workgroups_2d(pixels, SHADOW_FIELD_2D_SEED_WORKGROUP_SIZE),
            &[
                view.seeds.binding(0)?,
                view.uniform.binding(1)?,
                texture(3, a),
            ],
        );
        let mut seeds = [a, b];
        let flood_groups = dispatch_workgroups_2d(pixels, SHADOW_FIELD_2D_FLOOD_WORKGROUP_SIZE);
        for step in grid.jumps() {
            kernels.flood.dispatch(
                ctx,
                field.residency,
                flood_groups,
                &[
                    view.uniform.binding(1)?,
                    texture(3, seeds[1]),
                    texture(4, seeds[0]),
                    wgpu::BindGroupEntry {
                        binding: 5,
                        resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                            buffer: &kernels.jumps,
                            offset: u64::from(step.ilog2()) * kernels.jump_stride,
                            size: wgpu::BufferSize::new(4),
                        }),
                    },
                ],
            );
            seeds.swap(0, 1);
        }
        kernels.evaluate.dispatch(
            ctx,
            [field.residency[0], field.residency[1], view.distance_id()],
            dispatch_workgroups_2d(pixels, SHADOW_FIELD_2D_EVALUATE_WORKGROUP_SIZE),
            &[
                view.uniform.binding(1)?,
                texture(4, seeds[0]),
                texture(6, &field.distance),
            ],
        );
        Ok(())
    }

    pub(super) fn composite(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        view: &GpuView,
        viewport: ViewportRect,
        load: wgpu::LoadOp<wgpu::Color>,
        layers: &LightingLayers<'_>,
        distance: Option<&wgpu::TextureView>,
    ) -> Result<(), WgpuRenderError> {
        let mode = if layers.separate_alpha {
            CompositeMode::MixedRgb
        } else if layers.unlit.is_some() {
            CompositeMode::Mixed
        } else {
            CompositeMode::Lit
        };
        let pipeline = self.composite.get(ctx.target.format, mode)?;
        let fallback = layers.lit.view;
        let lit = texture(0, layers.lit.view);
        let unlit = texture(2, layers.unlit.unwrap_or(layers.lit).view);
        let [params, lights, geometry, cookies] = self.light_entries(view, fallback)?;
        let [distance_id, light_records, geometry_records, atlas] = view.texture_residency();
        let [lit_id, unlit_id] = layers.residency;
        let groups = &mut self.composite.rgb_groups;
        let layout = &self.composite.rgb_layout;
        let group = if self.tier == LightingTier::Raster {
            groups.get(
                ctx.device,
                layout,
                [lit_id, unlit_id, light_records, geometry_records, atlas],
                &[lit, unlit, params, lights, geometry, cookies],
            )
        } else {
            let tiles = view.tiles.binding(4)?;
            let field = texture(5, distance.unwrap_or(fallback));
            groups.get(
                ctx.device,
                layout,
                [lit_id, unlit_id, distance_id, atlas],
                &[lit, unlit, params, lights, tiles, field, geometry, cookies],
            )
        };
        let alpha = if layers.separate_alpha {
            let alpha = layers
                .unlit
                .ok_or(WgpuRenderError::InvalidTarget("missing 2D alpha layer"))?;
            let pipeline = self
                .composite
                .get(ctx.target.format, CompositeMode::Alpha)?;
            let group = self.composite.alpha_groups.get(
                ctx.device,
                &self.composite.alpha_layout,
                [layers.residency[1], None],
                &[texture(6, alpha.view)],
            );
            Some((pipeline, group))
        } else {
            None
        };
        composite_pass(ctx, viewport, load, (pipeline, group), alpha);
        Ok(())
    }

    pub(super) fn bind_surface(
        &mut self,
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        view: &GpuView,
        distance: Option<&wgpu::TextureView>,
        draw: wgpu::BufferBinding<'_>,
        maps: [&SurfaceMap; 3],
    ) -> Result<wgpu::BindGroup, WgpuRenderError> {
        let draw = wgpu::BindGroupEntry {
            binding: 0,
            resource: wgpu::BindingResource::Buffer(draw),
        };
        let [normal, specular, mask] = maps;
        let [params, lights, geometry, cookies] = self.light_entries(view, &mask.view)?;
        let [normal_id, specular_id, mask_id] = maps.map(|map| map.allocation);
        let [distance_id, light_records, geometry_records, atlas] = view.texture_residency();
        let revisions = maps.map(|map| map.revision);
        let revision = |binding| surface_revision(binding, revisions);
        let field = texture(5, distance.unwrap_or(&normal.view));
        let normal = texture(NORMAL, &normal.view);
        let specular = texture(SPECULAR, &specular.view);
        let mask = texture(MASK, &mask.view);
        let groups = &mut self.normal_groups;
        Ok(if self.tier == LightingTier::Raster {
            groups.get_with_revisions(
                device,
                layout,
                [
                    normal_id,
                    specular_id,
                    mask_id,
                    light_records,
                    geometry_records,
                    atlas,
                ],
                &[
                    draw, normal, specular, mask, params, lights, geometry, cookies,
                ],
                revision,
            )
        } else {
            let tiles = view.tiles.binding(4)?;
            let (gi, gi_id) = if let Some(cache) = &view.gi {
                (&cache.output, Some(cache.allocation.id()))
            } else {
                let fallback = self
                    .gi_fallback
                    .as_ref()
                    .ok_or(WgpuRenderError::InvalidTarget("missing GI fallback view"))?;
                (fallback, None)
            };
            groups.get_with_revisions(
                device,
                layout,
                [normal_id, specular_id, mask_id, distance_id, atlas, gi_id],
                &[
                    draw,
                    normal,
                    specular,
                    mask,
                    params,
                    lights,
                    tiles,
                    field,
                    geometry,
                    cookies,
                    texture(GI, gi),
                ],
                revision,
            )
        })
    }

    fn light_entries<'a>(
        &self,
        view: &'a GpuView,
        fallback_cookie: &'a wgpu::TextureView,
    ) -> Result<[wgpu::BindGroupEntry<'a>; 4], WgpuRenderError> {
        let (lights, geometry) = if self.tier == LightingTier::Raster {
            (
                view.light_records.binding(3)?,
                view.geometry_records.binding(7)?,
            )
        } else {
            (view.lights.binding(3)?, view.geometry.binding(7)?)
        };
        Ok([
            view.uniform.binding(1)?,
            lights,
            geometry,
            texture(8, view.cookies.view().unwrap_or(fallback_cookie)),
        ])
    }
}

pub(in crate::gpu) fn normal_lighting_layout(
    device: &wgpu::Device,
    tier: LightingTier,
) -> wgpu::BindGroupLayout {
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("nara_2d_normal_lighting"),
        entries: &normal_entries(tier),
    })
}

struct ShadowKernels {
    seed: ComputeKernel,
    flood: ComputeKernel,
    evaluate: ComputeKernel,
    jumps: wgpu::Buffer,
    jump_stride: u64,
}

impl ShadowKernels {
    fn new(ctx: &mut RenderPassContext<'_>) -> Self {
        let shader = shader(ctx.device, "nara_2d_shadow_field", SHADOW_FIELD_2D());
        let (seed, flood, evaluate) = shadow_entries();
        let cache = ctx.pipeline_cache();
        let seed = ComputeKernel::new(ctx.device, cache, &shader, "seed", &seed);
        let flood = ComputeKernel::new(ctx.device, cache, &shader, "flood", &flood);
        let evaluate = ComputeKernel::new(ctx.device, cache, &shader, "evaluate", &evaluate);
        let jump_stride = u64::from(ctx.device.limits().min_uniform_buffer_offset_alignment).max(4);
        let size = jump_stride * u64::from(JUMP_COUNT);
        let jumps = ctx.create_buffer(&wgpu::BufferDescriptor {
            label: Some("nara_2d_jfa_steps"),
            size,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut bytes = vec![0; size as usize];
        for exponent in 0..JUMP_COUNT {
            let offset = (u64::from(exponent) * jump_stride) as usize;
            bytes[offset..offset + 4].copy_from_slice(&(1_u32 << exponent).to_le_bytes());
        }
        ctx.write_buffer(&jumps, 0, &bytes);
        Self {
            seed,
            flood,
            evaluate,
            jumps,
            jump_stride,
        }
    }
}

struct ComputeKernel {
    label: &'static str,
    layout: wgpu::BindGroupLayout,
    pipeline: wgpu::ComputePipeline,
    groups: BindGroups,
}

impl ComputeKernel {
    fn new(
        device: &wgpu::Device,
        cache: Option<&wgpu::PipelineCache>,
        shader: &wgpu::ShaderModule,
        entry: &'static str,
        entries: &[wgpu::BindGroupLayoutEntry],
    ) -> Self {
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some(entry),
            entries,
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some(entry),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = nara_render_core::gpu::create_compute_pipeline(
            device,
            &wgpu::ComputePipelineDescriptor {
                label: Some(entry),
                layout: Some(&pipeline_layout),
                module: shader,
                entry_point: Some(entry),
                compilation_options: Default::default(),
                cache,
            },
        );
        Self {
            label: entry,
            layout,
            pipeline,
            groups: BindGroups::default(),
        }
    }

    fn dispatch<const N: usize, const M: usize>(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        residency: [Option<super::GpuAllocationId>; M],
        [x, y, z]: [u32; 3],
        entries: &[wgpu::BindGroupEntry<'_>; N],
    ) {
        let group = self
            .groups
            .get(ctx.device, &self.layout, residency, entries);
        ctx.insert_debug_marker("2d.lighting.compute");
        let mut pass = ctx
            .encoder
            .begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some(self.label),
                timestamp_writes: None,
            });
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.dispatch_workgroups(x, y, z);
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum CompositeMode {
    Lit,
    Mixed,
    MixedRgb,
    Alpha,
}

struct CompositePipelines {
    shader: wgpu::ShaderModule,
    rgb_layout: wgpu::BindGroupLayout,
    alpha_layout: wgpu::BindGroupLayout,
    rgb_groups: BindGroups,
    alpha_groups: BindGroups,
    pipeline_cache: Option<wgpu::PipelineCache>,
    cache: RenderPipelineCache<(wgpu::TextureFormat, CompositeMode), ()>,
    use_index: u64,
}

impl CompositePipelines {
    fn new(
        device: &wgpu::Device,
        pipeline_cache: Option<&wgpu::PipelineCache>,
        tier: LightingTier,
    ) -> Self {
        let source = if tier == LightingTier::Raster {
            LIGHTING_2D_RASTER()
        } else {
            LIGHTING_2D()
        };
        let shader = shader(device, LABEL, source);
        let rgb_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some(LABEL),
            entries: &composite_entries(tier),
        });
        let alpha_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some(LABEL),
            entries: &composite_alpha_entries(),
        });
        Self {
            shader,
            rgb_layout,
            alpha_layout,
            rgb_groups: BindGroups::default(),
            alpha_groups: BindGroups::default(),
            pipeline_cache: pipeline_cache.cloned(),
            cache: RenderPipelineCache::new(device, 16),
            use_index: 0,
        }
    }

    fn get(
        &mut self,
        format: wgpu::TextureFormat,
        mode: CompositeMode,
    ) -> Result<wgpu::RenderPipeline, WgpuRenderError> {
        self.use_index = self.use_index.saturating_add(1);
        let pipeline_cache = self.pipeline_cache.as_ref();
        let (pipeline, ()) =
            self.cache
                .get_or_try_create((format, mode), self.use_index, |device| {
                    let layout = if mode == CompositeMode::Alpha {
                        &self.alpha_layout
                    } else {
                        &self.rgb_layout
                    };
                    let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                        label: Some(LABEL),
                        bind_group_layouts: &[Some(layout)],
                        immediate_size: 0,
                    });
                    let write_mask = match mode {
                        CompositeMode::Lit | CompositeMode::Mixed => wgpu::ColorWrites::ALL,
                        CompositeMode::MixedRgb => wgpu::ColorWrites::COLOR,
                        CompositeMode::Alpha => wgpu::ColorWrites::ALPHA,
                    };
                    let pipeline = nara_render_core::gpu::GpuContext::create_render_pipeline(
                        device,
                        &wgpu::RenderPipelineDescriptor {
                            label: Some(LABEL),
                            layout: Some(&layout),
                            vertex: wgpu::VertexState {
                                module: &self.shader,
                                entry_point: Some("vs_main"),
                                compilation_options: Default::default(),
                                buffers: &[],
                            },
                            primitive: Default::default(),
                            depth_stencil: None,
                            multisample: Default::default(),
                            fragment: Some(wgpu::FragmentState {
                                module: &self.shader,
                                entry_point: Some(match mode {
                                    CompositeMode::Lit => "fs_main",
                                    CompositeMode::Mixed | CompositeMode::MixedRgb => "fs_mixed",
                                    CompositeMode::Alpha => "fs_alpha",
                                }),
                                compilation_options: Default::default(),
                                targets: &[Some(wgpu::ColorTargetState {
                                    format,
                                    blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                                    write_mask,
                                })],
                            }),
                            multiview_mask: None,
                            cache: pipeline_cache,
                        },
                    );
                    Ok((pipeline, ()))
                })?;
        Ok(pipeline)
    }
}

fn composite_pass(
    ctx: &mut RenderPassContext<'_>,
    viewport: ViewportRect,
    load: wgpu::LoadOp<wgpu::Color>,
    rgb: (wgpu::RenderPipeline, wgpu::BindGroup),
    alpha: Option<(wgpu::RenderPipeline, wgpu::BindGroup)>,
) {
    ctx.insert_debug_marker("nara.2d.lighting.draw");
    let mut pass = ctx.begin_color_pass(LABEL, load);
    #[cfg(all(test, not(target_family = "wasm")))]
    crate::gpu::tests::LIGHTING_PASSES.set(crate::gpu::tests::LIGHTING_PASSES.get() + 1);
    nara_render_core::gpu::set_viewport(&mut pass, viewport);
    for (pipeline, group) in std::iter::once(&rgb).chain(alpha.as_ref()) {
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, group, &[]);
        pass.draw(0..3, 0..1);
    }
    drop(pass);
    ctx.record_draw_calls(1 + usize::from(alpha.is_some()));
}

fn shader(device: &wgpu::Device, label: &'static str, source: &'static str) -> wgpu::ShaderModule {
    device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(label),
        source: wgpu::ShaderSource::Wgsl(source.into()),
    })
}

const MAX_BIND_GROUPS: usize = 4_096;

struct BindGroups(ResidencyBindGroupCache<BindGroupKey>);

impl Default for BindGroups {
    fn default() -> Self {
        Self(ResidencyBindGroupCache::new(MAX_BIND_GROUPS, 2))
    }
}

impl BindGroups {
    fn begin_frame(&mut self) {
        self.0.begin_frame();
    }

    fn get<const N: usize, const M: usize>(
        &mut self,
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        residency: [Option<super::GpuAllocationId>; M],
        entries: &[wgpu::BindGroupEntry<'_>; N],
    ) -> wgpu::BindGroup {
        self.get_with_revisions(device, layout, residency, entries, |_| {
            PhysicalImageRevision::ZERO
        })
    }

    fn get_with_revisions<const N: usize, const M: usize>(
        &mut self,
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        residency: [Option<super::GpuAllocationId>; M],
        entries: &[wgpu::BindGroupEntry<'_>; N],
        revision: impl Fn(u32) -> PhysicalImageRevision,
    ) -> wgpu::BindGroup {
        let resources = entries
            .each_ref()
            .map(|entry| BindGroupResource::from_entry(entry, revision(entry.binding)));
        let create = || bind(device, layout, entries);
        if resources.iter().any(Option::is_none) {
            return create();
        }
        self.0
            .get_or_create_borrowed(layout, &resources.map(Option::unwrap), residency, create)
    }
}

fn bind(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    entries: &[wgpu::BindGroupEntry<'_>],
) -> wgpu::BindGroup {
    nara_render_core::gpu::GpuContext::create_bind_group(
        device,
        &wgpu::BindGroupDescriptor {
            label: Some(LABEL),
            layout,
            entries,
        },
    )
}

fn texture(binding: u32, view: &wgpu::TextureView) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: wgpu::BindingResource::TextureView(view),
    }
}

const NORMAL: u32 = 6;
const SPECULAR: u32 = 9;
const MASK: u32 = 12;

fn surface_revision(
    binding: u32,
    [normal, specular, mask]: [PhysicalImageRevision; 3],
) -> PhysicalImageRevision {
    match binding {
        NORMAL => normal,
        SPECULAR => specular,
        MASK => mask,
        _ => PhysicalImageRevision::ZERO,
    }
}

const FRAGMENT: LayoutEntries = LayoutEntries(wgpu::ShaderStages::FRAGMENT);
const COMPUTE: LayoutEntries = LayoutEntries(wgpu::ShaderStages::COMPUTE);
const FLOAT: wgpu::BindingType = LayoutEntries::sampled(
    wgpu::TextureSampleType::Float { filterable: false },
    wgpu::TextureViewDimension::D2,
    false,
);
// The untyped view buffers keep their minimum binding sizes shader-defined.
const UNIFORM: wgpu::BindingType = LayoutEntries::uniform::<()>(false);
const READ_STORAGE: wgpu::BindingType = LayoutEntries::storage::<()>(true, false);

pub(in crate::gpu) fn normal_entries(tier: LightingTier) -> Vec<wgpu::BindGroupLayoutEntry> {
    let mut entries = lighting_entries(tier);
    if tier == LightingTier::Tiled {
        entries.push(FRAGMENT.at(GI, GI_ARRAY));
    }
    entries.extend([
        FRAGMENT.at(0, LayoutEntries::uniform::<LightingDraw2d>(true)),
        texture_layout_entry(NORMAL),
        texture_layout_entry(SPECULAR),
        texture_layout_entry(MASK),
    ]);
    entries
}

fn composite_entries(tier: LightingTier) -> Vec<wgpu::BindGroupLayoutEntry> {
    let mut entries = lighting_entries(tier);
    entries.extend([FRAGMENT.at(0, FLOAT), FRAGMENT.at(2, FLOAT)]);
    entries
}

fn unlit_entries() -> [wgpu::BindGroupLayoutEntry; 1] {
    [FRAGMENT.at(0, FLOAT)]
}

fn composite_alpha_entries() -> [wgpu::BindGroupLayoutEntry; 1] {
    [FRAGMENT.at(6, FLOAT)]
}

fn lighting_entries(tier: LightingTier) -> Vec<wgpu::BindGroupLayoutEntry> {
    let mut entries = vec![FRAGMENT.at(1, UNIFORM), FRAGMENT.at(8, FLOAT)];
    if tier == LightingTier::Raster {
        let records = LayoutEntries::sampled(
            wgpu::TextureSampleType::Uint,
            wgpu::TextureViewDimension::D2,
            false,
        );
        entries.extend([FRAGMENT.at(3, records), FRAGMENT.at(7, records)]);
    } else {
        entries.extend([
            FRAGMENT.at(3, READ_STORAGE),
            FRAGMENT.at(4, READ_STORAGE),
            FRAGMENT.at(5, FLOAT),
            FRAGMENT.at(7, READ_STORAGE),
        ]);
    }
    entries
}

fn bin_entries() -> [wgpu::BindGroupLayoutEntry; 3] {
    [
        COMPUTE.at(1, UNIFORM),
        COMPUTE.at(3, READ_STORAGE),
        COMPUTE.at(4, LayoutEntries::storage::<()>(false, false)),
    ]
}

fn shadow_entries() -> (
    [wgpu::BindGroupLayoutEntry; 3],
    [wgpu::BindGroupLayoutEntry; 4],
    [wgpu::BindGroupLayoutEntry; 3],
) {
    let output = |format| {
        LayoutEntries::storage_texture(
            wgpu::StorageTextureAccess::WriteOnly,
            format,
            wgpu::TextureViewDimension::D2,
        )
    };
    let params = COMPUTE.at(1, UNIFORM);
    let dest = COMPUTE.at(3, output(SEED_FORMAT));
    let source = COMPUTE.at(4, FLOAT);
    (
        [COMPUTE.at(0, READ_STORAGE), params, dest],
        [params, dest, source, COMPUTE.at(5, UNIFORM)],
        [params, source, COMPUTE.at(6, output(DISTANCE_FORMAT))],
    )
}

#[test]
fn surface_layout_tracks_only_sampled_map_revisions() {
    let first = PhysicalImageRevision::ZERO.next();
    let revisions = [first, first.next(), first.next().next()];
    for tier in [LightingTier::Tiled, LightingTier::Raster] {
        let entries = normal_entries(tier);
        let tracked: Vec<_> = entries
            .iter()
            .filter_map(|entry| {
                let revision = surface_revision(entry.binding, revisions);
                (revision != PhysicalImageRevision::ZERO).then_some((entry.binding, revision))
            })
            .collect();
        assert_eq!(
            tracked,
            [(6, revisions[0]), (9, revisions[1]), (12, revisions[2])]
        );
        let draw = entries.iter().find(|entry| entry.binding == 0).unwrap();
        assert_eq!(
            draw.ty,
            wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: true,
                min_binding_size: wgpu::BufferSize::new(64),
            }
        );
    }
}

#[test]
fn webgpu_core_lighting_and_jfa_layouts() {
    use crate::gpu::binding_budget::{check_layout, check_lighting_layout};
    let (seed, flood, evaluate) = shadow_entries();
    check_layout("unlit", &[&unlit_entries()]);
    check_layout("light binning", &[&bin_entries()]);
    for tier in [LightingTier::Tiled, LightingTier::Raster] {
        check_lighting_layout(
            &format!("{tier:?} composite RGB"),
            &[&composite_entries(tier)],
            tier,
        );
        check_lighting_layout(
            &format!("{tier:?} composite alpha"),
            &[&composite_alpha_entries()],
            tier,
        );
    }
    check_layout("JFA seed", &[&seed]);
    check_layout("JFA flood", &[&flood]);
    check_layout("JFA evaluate", &[&evaluate]);
}
