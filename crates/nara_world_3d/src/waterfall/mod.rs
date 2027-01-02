use std::{collections::HashMap, num::NonZeroU64};

use bytemuck::{Pod, Zeroable};
use nara_core::{Aabb3d, Affine3A, Vec3};
use nara_ecs::{
    Entity, World,
    bevy_ecs::{query::QueryState, world::WorldId},
};
use nara_render_3d::{
    FeatureDescriptor, FeatureFlags, FeatureSurfaceOutputs, FeatureTextureRead, RenderFeature3d,
    RenderFeature3dPrepare, RenderFeature3dStage, RenderFeature3dView, ViewBlackboard,
    ViewVisibility,
};
use nara_render_core::{
    ExtractedView, RenderFramePacket, RenderViewId,
    gpu::{GpuAllocationId, GpuEpoch, RenderBudgetPreset, WgpuRenderError, bind_group},
};
use nara_scene::WorldOriginOffset3d;

use crate::{
    Waterfall3d,
    gpu::{
        PipelineKey, SurfaceFrustum, WorldLighting, finite, immutable_buffer, rgb, shader_module,
        texture_entry, texture_layout,
    },
    shader::builtin::{WATERFALL_3D, WATERFALL_REACTIVE},
    shallow_water::gpu::{
        ScopedBindGroupCache, ScopedViewBindKey, is_cacheable_allocation, push_aligned_bytes,
    },
};

const LABEL: &str = "nara_waterfall3d";
const REACTIVE_LABEL: &str = "nara_waterfall3d_reactive";

#[repr(C, align(16))]
#[derive(Clone, Copy, Pod, Zeroable)]
struct WaterfallCrestGpu {
    pos_speed: [f32; 4],
    dir_thick: [f32; 4],
    flight_span: [f32; 4],
}

#[repr(C, align(16))]
#[derive(Clone, Copy, Pod, Zeroable)]
struct WaterfallUniform {
    region: nara_render_core::gpu::RegionUniform,
    attachment: [f32; 4],
    physics: [f32; 4],
    water_color: [f32; 4],
    foam_color: [f32; 4],
    sky_horizon: [f32; 4],
    sky_zenith: [f32; 4],
    cloud_shadow_bounds: [f32; 4],
    cloud_shadow_direction: [f32; 4],
}

#[repr(C, align(16))]
#[derive(Clone, Copy, Pod, Zeroable)]
struct ReactiveViewUniform {
    world_to_clip: [[f32; 4]; 4],
    clip_to_world: [[f32; 4]; 4],
    forward_exposure: [f32; 4],
    sun_direction: [f32; 4],
    sun_radiance: [f32; 4],
}

const VERTEX_LAYOUT: wgpu::VertexBufferLayout<'static> = wgpu::VertexBufferLayout {
    array_stride: size_of::<[f32; 2]>() as u64,
    step_mode: wgpu::VertexStepMode::Vertex,
    attributes: &wgpu::vertex_attr_array![0 => Float32x2],
};

fn surface_entries() -> [wgpu::BindGroupLayoutEntry; 3] {
    [
        wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: true,
                min_binding_size: wgpu::BufferSize::new(size_of::<WaterfallUniform>() as u64),
            },
            count: None,
        },
        wgpu::BindGroupLayoutEntry {
            binding: 1,
            visibility: wgpu::ShaderStages::VERTEX,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Storage { read_only: true },
                has_dynamic_offset: false,
                min_binding_size: wgpu::BufferSize::new(size_of::<WaterfallCrestGpu>() as u64),
            },
            count: None,
        },
        texture_layout(
            2,
            wgpu::ShaderStages::FRAGMENT,
            wgpu::TextureSampleType::Depth,
            wgpu::TextureViewDimension::D2,
        ),
    ]
}

fn reactive_entries() -> [wgpu::BindGroupLayoutEntry; 3] {
    [
        wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::VERTEX,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: true,
                min_binding_size: wgpu::BufferSize::new(size_of::<WaterfallUniform>() as u64),
            },
            count: None,
        },
        wgpu::BindGroupLayoutEntry {
            binding: 1,
            visibility: wgpu::ShaderStages::VERTEX,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Storage { read_only: true },
                has_dynamic_offset: false,
                min_binding_size: wgpu::BufferSize::new(size_of::<WaterfallCrestGpu>() as u64),
            },
            count: None,
        },
        wgpu::BindGroupLayoutEntry {
            binding: 2,
            visibility: wgpu::ShaderStages::VERTEX,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: wgpu::BufferSize::new(size_of::<ReactiveViewUniform>() as u64),
            },
            count: None,
        },
    ]
}

struct LodMesh {
    vertices: wgpu::Buffer,
    indices: wgpu::Buffer,
    index_count: u32,
}

impl LodMesh {
    const VERTEX_ATTRS: [wgpu::VertexAttribute; 1] = wgpu::vertex_attr_array![0 => Float32x2];
    const VERTEX_LAYOUT: wgpu::VertexBufferLayout<'static> = wgpu::VertexBufferLayout {
        array_stride: size_of::<[f32; 2]>() as u64,
        step_mode: wgpu::VertexStepMode::Vertex,
        attributes: &Self::VERTEX_ATTRS,
    };

    fn build(
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        cols: u32,
        rows: u32,
    ) -> Result<Self, WgpuRenderError> {
        let mut verts = Vec::with_capacity(((cols + 1) * (rows + 1)) as usize);
        for iy in 0..=rows {
            let v = iy as f32 / rows as f32;
            for ix in 0..=cols {
                let u = ix as f32 / cols as f32;
                verts.push([u, v]);
            }
        }
        let mut indices = Vec::with_capacity((cols * rows * 6) as usize);
        let stride = cols + 1;
        for iy in 0..rows {
            for ix in 0..cols {
                let a = iy * stride + ix;
                let b = a + 1;
                let c = a + stride;
                let d = c + 1;
                indices.extend_from_slice(&[a, c, b, b, c, d]);
            }
        }
        Ok(Self {
            vertices: immutable_buffer(
                gpu,
                "nara_waterfall_lod_vbo",
                wgpu::BufferUsages::VERTEX,
                bytemuck::cast_slice(&verts),
            )?,
            indices: immutable_buffer(
                gpu,
                "nara_waterfall_lod_ibo",
                wgpu::BufferUsages::INDEX,
                bytemuck::cast_slice(&indices),
            )?,
            index_count: indices.len() as u32,
        })
    }
}

type WaterfallSurfaceCacheKey = (
    ScopedViewBindKey,
    GpuAllocationId,
    GpuAllocationId,
    u64,
    u64,
);
type WaterfallReactiveCacheKey = (GpuAllocationId, GpuAllocationId, u64, u64, GpuAllocationId);

struct WaterfallGpuState {
    epoch: GpuEpoch,
    surface_layout: wgpu::BindGroupLayout,
    reactive_layout: wgpu::BindGroupLayout,
    pipeline_layout: wgpu::PipelineLayout,
    reactive_pipeline_layout: wgpu::PipelineLayout,
    shader: wgpu::ShaderModule,
    reactive_shader: wgpu::ShaderModule,
    pipelines: HashMap<PipelineKey, wgpu::RenderPipeline>,
    reactive_pipelines: HashMap<PipelineKey, wgpu::RenderPipeline>,
    lighting: WorldLighting,
    lods: [LodMesh; 3], // LOD0=32x24, LOD1=16x12, LOD2=8x6
    surface_groups: ScopedBindGroupCache<WaterfallSurfaceCacheKey>,
    reactive_groups: ScopedBindGroupCache<WaterfallReactiveCacheKey>,
}

impl WaterfallGpuState {
    fn new(
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        scene_lighting: &wgpu::BindGroupLayout,
        target: PipelineKey,
    ) -> Result<Self, WgpuRenderError> {
        // P2-16: verify render pipeline capabilities via PipelineTarget admission before layout creation.
        target.target(1).admit_with_vertices(
            gpu.gpu_context(),
            LABEL,
            &[
                &surface_entries(),
                &WorldLighting::layout_entries(false),
                &[],
                &nara_render_3d::scene_lighting_layout_entries(),
            ],
            &[LodMesh::VERTEX_LAYOUT],
        )?;
        let device = gpu.device();
        let lighting = WorldLighting::new(device);
        let surface_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some(LABEL),
            entries: &surface_entries(),
        });
        let reactive_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some(REACTIVE_LABEL),
            entries: &reactive_entries(),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some(LABEL),
            bind_group_layouts: &[
                Some(&surface_layout),
                Some(&lighting.layout),
                None,
                Some(scene_lighting),
            ],
            immediate_size: 0,
        });
        let reactive_pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some(REACTIVE_LABEL),
                bind_group_layouts: &[Some(&reactive_layout)],
                immediate_size: 0,
            });
        let shader = shader_module(device, LABEL, WATERFALL_3D());
        let reactive_shader = shader_module(device, REACTIVE_LABEL, WATERFALL_REACTIVE());
        let lods = [
            LodMesh::build(gpu, 32, 24)?,
            LodMesh::build(gpu, 16, 12)?,
            LodMesh::build(gpu, 8, 6)?,
        ];
        Ok(Self {
            epoch: gpu.gpu_context().epoch(),
            surface_layout,
            reactive_layout,
            pipeline_layout,
            reactive_pipeline_layout,
            shader,
            reactive_shader,
            pipelines: HashMap::new(),
            reactive_pipelines: HashMap::new(),
            lighting,
            lods,
            surface_groups: ScopedBindGroupCache::default(),
            reactive_groups: ScopedBindGroupCache::default(),
        })
    }

    fn surface_pipeline(
        &mut self,
        device: &wgpu::Device,
        cache: Option<&wgpu::PipelineCache>,
        view: &RenderFeature3dView<'_>,
    ) -> wgpu::RenderPipeline {
        let key = PipelineKey::from(view);
        self.pipelines
            .entry(key)
            .or_insert_with(|| {
                nara_render_core::gpu::GpuContext::create_render_pipeline(
                    device,
                    &wgpu::RenderPipelineDescriptor {
                        label: Some(LABEL),
                        layout: Some(&self.pipeline_layout),
                        vertex: wgpu::VertexState {
                            module: &self.shader,
                            entry_point: Some("vs_main"),
                            compilation_options: Default::default(),
                            buffers: &[Some(VERTEX_LAYOUT)],
                        },
                        primitive: wgpu::PrimitiveState {
                            cull_mode: None,
                            ..Default::default()
                        },
                        depth_stencil: Some(wgpu::DepthStencilState {
                            format: view.depth_format,
                            depth_write_enabled: Some(false),
                            depth_compare: Some(wgpu::CompareFunction::GreaterEqual),
                            stencil: Default::default(),
                            bias: Default::default(),
                        }),
                        multisample: wgpu::MultisampleState {
                            count: view.sample_count,
                            ..Default::default()
                        },
                        fragment: Some(wgpu::FragmentState {
                            module: &self.shader,
                            entry_point: Some("fs_main"),
                            compilation_options: Default::default(),
                            targets: &[Some(wgpu::ColorTargetState {
                                format: view.color_format,
                                blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                                write_mask: wgpu::ColorWrites::ALL,
                            })],
                        }),
                        multiview_mask: None,
                        cache,
                    },
                )
            })
            .clone()
    }

    fn reactive_pipeline(
        &mut self,
        device: &wgpu::Device,
        cache: Option<&wgpu::PipelineCache>,
        view: &RenderFeature3dView<'_>,
    ) -> wgpu::RenderPipeline {
        let key = PipelineKey::from(view);
        let max = wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::One,
            dst_factor: wgpu::BlendFactor::One,
            operation: wgpu::BlendOperation::Max,
        };
        self.reactive_pipelines
            .entry(key)
            .or_insert_with(|| {
                nara_render_core::gpu::GpuContext::create_render_pipeline(
                    device,
                    &wgpu::RenderPipelineDescriptor {
                        label: Some(REACTIVE_LABEL),
                        layout: Some(&self.reactive_pipeline_layout),
                        vertex: wgpu::VertexState {
                            module: &self.reactive_shader,
                            entry_point: Some("vs_main"),
                            compilation_options: Default::default(),
                            buffers: &[Some(VERTEX_LAYOUT)],
                        },
                        primitive: wgpu::PrimitiveState {
                            cull_mode: None,
                            ..Default::default()
                        },
                        depth_stencil: Some(wgpu::DepthStencilState {
                            format: view.depth_format,
                            depth_write_enabled: Some(false),
                            depth_compare: Some(wgpu::CompareFunction::GreaterEqual),
                            stencil: Default::default(),
                            bias: Default::default(),
                        }),
                        multisample: wgpu::MultisampleState {
                            count: view.sample_count,
                            ..Default::default()
                        },
                        fragment: Some(wgpu::FragmentState {
                            module: &self.reactive_shader,
                            entry_point: Some("fs_reactive"),
                            compilation_options: Default::default(),
                            targets: &[Some(wgpu::ColorTargetState {
                                format: view.color_format,
                                blend: Some(wgpu::BlendState {
                                    color: max,
                                    alpha: max,
                                }),
                                write_mask: wgpu::ColorWrites::RED,
                            })],
                        }),
                        multiview_mask: None,
                        cache,
                    },
                )
            })
            .clone()
    }
}

struct ExtractedWaterfall {
    entity: Entity,
    component: Waterfall3d,
    anchor: [f64; 3],
    bounds: Aabb3d,
}

struct PreparedWaterfallDraw {
    pipeline: wgpu::RenderPipeline,
    bindings: wgpu::BindGroup,
    lod_index: usize,
    uniform_offset: u32,
}

struct PreparedReactiveDraw {
    lod_index: usize,
    uniform_buf: wgpu::Buffer,
    uniform_id: GpuAllocationId,
    uniform_offset: u32,
    crest_buf: wgpu::Buffer,
    crest_id: GpuAllocationId,
    crest_offset: u64,
    crest_size: u64,
    pipeline: Option<wgpu::RenderPipeline>,
    bindings: Option<wgpu::BindGroup>,
}

/// Renders analytic parabolic [`Waterfall3d`] sheets with continuity thinning, gravity-accelerated
/// foam streaks, soft plunge-pool depth contact fade, and TAA reactive mask support.
#[derive(Default)]
pub struct WaterfallFeature3d {
    world_id: Option<WorldId>,
    preset: Option<RenderBudgetPreset>,
    origin: WorldOriginOffset3d,
    query: Option<QueryState<(Entity, &'static Waterfall3d)>>,
    waterfalls: Vec<ExtractedWaterfall>,
    visible: HashMap<RenderViewId, Vec<usize>>,
    gpu: Option<WaterfallGpuState>,
    lighting: Option<wgpu::BindGroup>,
    draws: Vec<PreparedWaterfallDraw>,
    reactive: HashMap<RenderViewId, Vec<PreparedReactiveDraw>>,
    crest_scratch: Vec<WaterfallCrestGpu>,
    uniform_bytes: Vec<u8>,
    crest_bytes: Vec<u8>,
}

impl RenderFeature3d for WaterfallFeature3d {
    fn name(&self) -> &'static str {
        "world.waterfall"
    }

    fn descriptor(&self) -> FeatureDescriptor {
        FeatureDescriptor {
            flags: FeatureFlags::WRITE_REACTIVE_MASK
                | FeatureFlags::OPAQUE_DEPTH
                | FeatureFlags::SCENE_LIGHTING
                | FeatureFlags::SHADOW_CASCADES,
            shared_reads: &[FeatureTextureRead {
                key: crate::CLOUD_LIGHT_MASK,
                hook: nara_render_3d::FeatureHook::Prepare,
                optional: true,
            }],
            ..FeatureDescriptor::new(RenderFeature3dStage::BeforeTransparent)
        }
    }

    fn is_active_for_view(&self, view: &ExtractedView) -> bool {
        self.visible.contains_key(&view.id)
    }

    fn extract(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        if self.world_id != Some(world.id()) {
            self.query = None;
            self.world_id = Some(world.id());
        }
        if self.query.is_none() {
            self.query = QueryState::try_new(world);
        }
        self.preset = Some(nara_render_core::gpu::RenderMemoryPressure::budget(world).preset);
        self.origin = world
            .get_resource::<WorldOriginOffset3d>()
            .copied()
            .unwrap_or_default();
        self.waterfalls.clear();
        if let Some(query) = &mut self.query {
            query.update_archetypes(world);
            for (entity, wf) in query.iter_manual(world) {
                if !wf.enabled || wf.crest.len() < 2 {
                    continue;
                }
                if world
                    .get::<nara_scene::spatial::InheritedVisibility>(entity)
                    .is_some_and(|v| !v.get())
                {
                    continue;
                }
                let Some(anchor) = wf.anchor() else {
                    continue;
                };
                // P2-17: conservative per-segment ballistic AABB covering every control point & bulge.
                let Some((min, max)) = wf.ballistic_bounds_local(anchor) else {
                    continue;
                };
                let Some(bounds) = Aabb3d::new(min - Vec3::splat(0.5), max + Vec3::splat(0.5))
                else {
                    continue;
                };
                self.waterfalls.push(ExtractedWaterfall {
                    entity,
                    component: wf.clone(),
                    anchor,
                    bounds,
                });
            }
        }
        self.visible.clear();
        if self.waterfalls.is_empty() {
            return;
        }
        for view in frames.iter().flat_map(|f| f.views()) {
            let mask = ViewVisibility::capture(world, view);
            let frustum = SurfaceFrustum::new(view);
            let mut list = Vec::new();
            for (idx, wf) in self.waterfalls.iter().enumerate() {
                if !mask.sees(wf.entity, wf.component.render_layers) {
                    continue;
                }
                let local_anchor = self.origin.world_f64_to_local(wf.anchor);
                if frustum.as_ref().is_none_or(|f| {
                    f.intersects(wf.bounds, Affine3A::from_translation(local_anchor), 0.5)
                }) {
                    list.push(idx);
                }
            }
            if !list.is_empty() {
                self.visible.insert(view.id, list);
            }
        }
    }

    fn prepare(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        if self
            .gpu
            .as_ref()
            .is_some_and(|g| g.epoch != gpu.gpu_context().epoch())
        {
            self.gpu = None;
        }
        self.draws.clear();
        self.lighting = None;
        let view = board.attachments();
        self.reactive.remove(&view.view.id);
        let Some(indices) = self.visible.get(&view.view.id) else {
            return Ok(());
        };
        let Some(opaque_depth) = view.opaque_depth else {
            return Ok(());
        };
        let scene_lighting = gpu
            .scene_lighting_layout()
            .cloned()
            .ok_or(WgpuRenderError::InvalidTarget("Waterfall3d scene lighting"))?;
        if self.gpu.is_none() {
            self.gpu = Some(WaterfallGpuState::new(
                gpu,
                &scene_lighting,
                PipelineKey::from(view),
            )?);
        }
        let state = self.gpu.as_mut().unwrap();
        self.lighting = Some(state.lighting.prepare(gpu, view, board)?);

        let origin = view.raster_origin();
        let abs_origin = crate::gpu::effective_temporal(view)
            .world_position_f64(origin)
            .to_array();
        let (cloud_bounds, cloud_dir) = board
            .get::<nara_render_3d::ProjectedLightMask>()
            .copied()
            .map_or(([0.0; 4], [0.0; 4]), |cloud| {
                (
                    cloud.relative_to(origin).uniform(),
                    (-cloud.light_direction).extend(0.0).to_array(),
                )
            });
        let width = view.attachment_extent.width as f32;
        let height = view.attachment_extent.height as f32;
        let seconds = finite(view.temporal.time_seconds as f32, 0.0);
        let lod_index = match self.preset.unwrap_or(RenderBudgetPreset::Desktop) {
            RenderBudgetPreset::CompactTbdr => 2,
            RenderBudgetPreset::BalancedUma => 1,
            RenderBudgetPreset::Desktop => 0,
        };
        let pipeline = state.surface_pipeline(gpu.device(), gpu.pipeline_cache(), view);
        let limits = gpu.device().limits();
        let uniform_align = limits.min_uniform_buffer_offset_alignment.max(16) as usize;
        let storage_align = limits.min_storage_buffer_offset_alignment.max(16) as usize;

        self.uniform_bytes.clear();
        self.crest_bytes.clear();
        let mut slices: Vec<(u32, u64, u64)> = Vec::with_capacity(indices.len());

        for &idx in indices {
            let wf = &self.waterfalls[idx];
            let comp = &wf.component;
            // P1-8: use canonical resolved_gravity() and upload drop_height per control point so
            // waterfall.wesl computes the exact same flight_time = sqrt(2 * drop_h / g) as CPU.
            let Some(pts) = comp.normalized_crest_points() else {
                continue;
            };
            let g = comp.resolved_gravity();
            self.crest_scratch.clear();
            let mut accum_span = 0.0_f32;
            for (ci, pt) in pts.iter().enumerate() {
                if ci > 0 {
                    let d = pt.position - pts[ci - 1].position;
                    accum_span += d.x.hypot(d.z);
                }
                let rel = Vec3::new(
                    (f64::from(pt.position.x) - abs_origin[0]) as f32,
                    (f64::from(pt.position.y) - abs_origin[1]) as f32,
                    (f64::from(pt.position.z) - abs_origin[2]) as f32,
                );
                let drop_height = (pt.position.y - pt.plunge_y).max(0.0);
                self.crest_scratch.push(WaterfallCrestGpu {
                    pos_speed: rel.extend(pt.launch_speed).to_array(),
                    dir_thick: pt.launch_direction.extend(pt.sheet_thickness).to_array(),
                    flight_span: [drop_height, accum_span, 0.0, 0.0],
                });
            }
            let uniform = WaterfallUniform {
                region: view.render_region(),
                attachment: [width, height, width.recip(), height.recip()],
                physics: [
                    g,
                    finite(comp.aeration_rate, 1.4).clamp(0.0, 10.0),
                    seconds,
                    self.crest_scratch.len() as f32,
                ],
                water_color: rgb(comp.water_color)
                    .extend(finite(comp.plunge_strength, 1.0).clamp(0.0, 4.0))
                    .to_array(),
                foam_color: rgb(comp.foam_color).extend(0.0).to_array(),
                sky_horizon: view.lighting.sky_horizon.to_vec3().extend(0.0).to_array(),
                sky_zenith: view.lighting.sky_zenith.to_vec3().extend(0.0).to_array(),
                cloud_shadow_bounds: cloud_bounds,
                cloud_shadow_direction: cloud_dir,
            };
            let (uniform_offset, _) = push_aligned_bytes(
                &mut self.uniform_bytes,
                bytemuck::bytes_of(&uniform),
                uniform_align,
            )?;
            let (crest_offset, crest_size) = push_aligned_bytes(
                &mut self.crest_bytes,
                bytemuck::cast_slice(&self.crest_scratch),
                storage_align,
            )?;
            slices.push((uniform_offset as u32, crest_offset, crest_size));
        }
        if slices.is_empty() {
            return Ok(());
        }

        // 10B-2: suballocate per-view/per-draw uniform & camera-relative crest slices in
        // submission-scoped upload buffers so concurrent views never clobber each other.
        let (uniform_buf, uniform_id) = gpu.upload_buffer_with_allocation(
            "nara_waterfall_uniforms",
            wgpu::BufferUsages::UNIFORM,
            &self.uniform_bytes,
        )?;
        let (crest_buf, crest_id) = gpu.upload_buffer_with_allocation(
            "nara_waterfall_crests",
            wgpu::BufferUsages::STORAGE,
            &self.crest_bytes,
        )?;

        state
            .surface_groups
            .retain(|(depth_key, u_id, c_id, ..), _| {
                depth_key.is_cacheable()
                    && is_cacheable_allocation(Some(*u_id))
                    && is_cacheable_allocation(Some(*c_id))
            });
        let depth_key = ScopedViewBindKey::new(opaque_depth.clone(), view.opaque_depth_residency);
        let cacheable_base = depth_key.is_cacheable()
            && is_cacheable_allocation(Some(uniform_id))
            && is_cacheable_allocation(Some(crest_id));

        let mut reactive_list = Vec::with_capacity(slices.len());
        for (uniform_offset, crest_offset, crest_size) in slices {
            let bg = state.surface_groups.get_or_create(
                (
                    depth_key.clone(),
                    uniform_id,
                    crest_id,
                    crest_offset,
                    crest_size,
                ),
                cacheable_base,
                || {
                    bind_group(
                        gpu.device(),
                        LABEL,
                        &state.surface_layout,
                        &[
                            wgpu::BindGroupEntry {
                                binding: 0,
                                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                                    buffer: &uniform_buf,
                                    offset: 0,
                                    size: NonZeroU64::new(size_of::<WaterfallUniform>() as u64),
                                }),
                            },
                            wgpu::BindGroupEntry {
                                binding: 1,
                                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                                    buffer: &crest_buf,
                                    offset: crest_offset,
                                    size: NonZeroU64::new(crest_size),
                                }),
                            },
                            texture_entry(2, opaque_depth),
                        ],
                    )
                },
            );
            self.draws.push(PreparedWaterfallDraw {
                pipeline: pipeline.clone(),
                bindings: bg,
                lod_index,
                uniform_offset,
            });
            reactive_list.push(PreparedReactiveDraw {
                lod_index,
                uniform_buf: uniform_buf.clone(),
                uniform_id,
                uniform_offset,
                crest_buf: crest_buf.clone(),
                crest_id,
                crest_offset,
                crest_size,
                pipeline: None,
                bindings: None,
            });
        }
        if !reactive_list.is_empty() {
            self.reactive.insert(view.view.id, reactive_list);
        }
        gpu.record_draw_calls(self.draws.len());
        Ok(())
    }

    fn draw(
        &mut self,
        pass: &mut wgpu::RenderPass<'_>,
        board: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        if self.draws.is_empty() {
            return Ok(());
        }
        let state = self.gpu.as_ref().expect("waterfall gpu");
        let view = board.attachments();
        let scene_lighting = view
            .scene_lighting_group
            .ok_or(WgpuRenderError::InvalidTarget("Waterfall3d scene lighting"))?;
        pass.insert_debug_marker("world.waterfall.draw");
        pass.set_bind_group(3, scene_lighting, &[]);
        if let Some(lighting) = &self.lighting {
            pass.set_bind_group(1, lighting, &[]);
        }
        for draw in &self.draws {
            let lod = &state.lods[draw.lod_index];
            pass.set_pipeline(&draw.pipeline);
            pass.set_bind_group(0, &draw.bindings, &[draw.uniform_offset]);
            pass.set_vertex_buffer(0, lod.vertices.slice(..));
            pass.set_index_buffer(lod.indices.slice(..), wgpu::IndexFormat::Uint32);
            pass.draw_indexed(0..lod.index_count, 0, 0..1);
        }
        Ok(())
    }

    fn prepare_surface_output(
        &mut self,
        output: FeatureSurfaceOutputs,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        view: &RenderFeature3dView<'_>,
    ) -> Result<(), WgpuRenderError> {
        if output != FeatureSurfaceOutputs::ReactiveMask {
            return Ok(());
        }
        let Some(draws) = self.reactive.get_mut(&view.view.id) else {
            return Ok(());
        };
        let Some(state) = self.gpu.as_mut() else {
            return Ok(());
        };
        let clip = view.raster_relative_world_to_clip;
        let uniform = ReactiveViewUniform {
            world_to_clip: clip.to_cols_array_2d(),
            clip_to_world: clip.inverse().to_cols_array_2d(),
            forward_exposure: view.forward.extend(view.fog_uniform[3][3]).to_array(),
            sun_direction: view.lighting.sun_direction.extend(0.0).to_array(),
            sun_radiance: view.lighting.sun_radiance.to_vec3().extend(0.0).to_array(),
        };
        let (reactive_view_buf, reactive_view_id) = gpu.upload_buffer_with_allocation(
            "nara_waterfall_reactive_u",
            wgpu::BufferUsages::UNIFORM,
            bytemuck::bytes_of(&uniform),
        )?;
        let pipeline = state.reactive_pipeline(gpu.device(), gpu.pipeline_cache(), view);
        state.reactive_groups.retain(|&(u, c, _, _, rv), _| {
            is_cacheable_allocation(Some(u))
                && is_cacheable_allocation(Some(c))
                && is_cacheable_allocation(Some(rv))
        });
        for draw in draws.iter_mut() {
            let cacheable = is_cacheable_allocation(Some(draw.uniform_id))
                && is_cacheable_allocation(Some(draw.crest_id))
                && is_cacheable_allocation(Some(reactive_view_id));
            let bg = state.reactive_groups.get_or_create(
                (
                    draw.uniform_id,
                    draw.crest_id,
                    draw.crest_offset,
                    draw.crest_size,
                    reactive_view_id,
                ),
                cacheable,
                || {
                    bind_group(
                        gpu.device(),
                        REACTIVE_LABEL,
                        &state.reactive_layout,
                        &[
                            wgpu::BindGroupEntry {
                                binding: 0,
                                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                                    buffer: &draw.uniform_buf,
                                    offset: 0,
                                    size: NonZeroU64::new(size_of::<WaterfallUniform>() as u64),
                                }),
                            },
                            wgpu::BindGroupEntry {
                                binding: 1,
                                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                                    buffer: &draw.crest_buf,
                                    offset: draw.crest_offset,
                                    size: NonZeroU64::new(draw.crest_size),
                                }),
                            },
                            wgpu::BindGroupEntry {
                                binding: 2,
                                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                                    buffer: &reactive_view_buf,
                                    offset: 0,
                                    size: NonZeroU64::new(size_of::<ReactiveViewUniform>() as u64),
                                }),
                            },
                        ],
                    )
                },
            );
            draw.pipeline = Some(pipeline.clone());
            draw.bindings = Some(bg);
        }
        gpu.record_draw_calls(draws.len());
        Ok(())
    }

    fn draw_surface_output(
        &mut self,
        output: FeatureSurfaceOutputs,
        pass: &mut wgpu::RenderPass<'_>,
        view: &RenderFeature3dView<'_>,
    ) -> Result<(), WgpuRenderError> {
        if output != FeatureSurfaceOutputs::ReactiveMask {
            return Ok(());
        }
        let Some(draws) = self.reactive.get(&view.view.id) else {
            return Ok(());
        };
        let Some(state) = self.gpu.as_ref() else {
            return Ok(());
        };
        for draw in draws {
            if let (Some(pipeline), Some(bg)) = (&draw.pipeline, &draw.bindings) {
                let lod = &state.lods[draw.lod_index];
                pass.set_pipeline(pipeline);
                pass.set_bind_group(0, bg, &[draw.uniform_offset]);
                pass.set_vertex_buffer(0, lod.vertices.slice(..));
                pass.set_index_buffer(lod.indices.slice(..), wgpu::IndexFormat::Uint32);
                pass.draw_indexed(0..lod.index_count, 0, 0..1);
            }
        }
        Ok(())
    }

    fn finish_frame_extraction(&mut self, _submitted: bool) {
        self.draws.clear();
        self.lighting = None;
        self.reactive.clear();
        if let Some(state) = self.gpu.as_mut() {
            state.lighting.finish_frame();
            state
                .surface_groups
                .retain(|(depth_key, u_id, c_id, ..), _| {
                    depth_key.is_cacheable()
                        && is_cacheable_allocation(Some(*u_id))
                        && is_cacheable_allocation(Some(*c_id))
                });
            state.reactive_groups.retain(|&(u, c, _, _, rv), _| {
                is_cacheable_allocation(Some(u))
                    && is_cacheable_allocation(Some(c))
                    && is_cacheable_allocation(Some(rv))
            });
        }
    }

    fn clear_caches(&mut self) {
        self.gpu = None;
        self.draws.clear();
        self.lighting = None;
        self.reactive.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webgpu_core_waterfall_layout() {
        crate::gpu::assert_visibility(WATERFALL_3D(), 0, &surface_entries());
        nara_render_core::gpu::adapter_matrix::check(
            crate::gpu::raster_target(1),
            &[
                &surface_entries(),
                &WorldLighting::layout_entries(false),
                &[],
                &nara_render_3d::scene_lighting_layout_entries(),
            ],
            (5, 3),
            "Portable-Core",
        );
        crate::gpu::assert_visibility(WATERFALL_REACTIVE(), 0, &reactive_entries());
        nara_render_3d::assert_webgpu_core_layout(REACTIVE_LABEL, &[&reactive_entries()]);
    }

    #[test]
    fn waterfall_suballocation_aligns_uniform_and_variable_crest_slices() {
        let mut uniform_buf = Vec::new();
        let mut crest_buf = Vec::new();
        let u = WaterfallUniform::zeroed();
        let crest_2 = [WaterfallCrestGpu::zeroed(); 2];
        let crest_5 = [WaterfallCrestGpu::zeroed(); 5];

        let (u0, u0_len) =
            push_aligned_bytes(&mut uniform_buf, bytemuck::bytes_of(&u), 256).unwrap();
        let (c0, c0_len) =
            push_aligned_bytes(&mut crest_buf, bytemuck::cast_slice(&crest_2), 256).unwrap();
        let (u1, u1_len) =
            push_aligned_bytes(&mut uniform_buf, bytemuck::bytes_of(&u), 256).unwrap();
        let (c1, c1_len) =
            push_aligned_bytes(&mut crest_buf, bytemuck::cast_slice(&crest_5), 256).unwrap();

        assert_eq!((u0, u1), (0, 256));
        assert_eq!(u0_len, size_of::<WaterfallUniform>() as u64);
        assert_eq!(u1_len, u0_len);
        assert_eq!((c0, c1), (0, 256));
        assert_eq!(c0_len, 2 * size_of::<WaterfallCrestGpu>() as u64);
        assert_eq!(c1_len, 5 * size_of::<WaterfallCrestGpu>() as u64);
        assert!(c1 + c1_len <= crest_buf.len() as u64);
    }

    #[test]
    fn waterfall_shader_has_no_discard_before_derivatives() {
        let src = include_str!("../../shaders/world3d/waterfall.wesl");
        let fs_main = src
            .split_once("fn fs_main(")
            .expect("fs_main")
            .1
            .split("\n}")
            .next()
            .expect("fs_main body");
        assert!(
            !fs_main.contains("discard;"),
            "waterfall fs_main should stay in uniform control flow without discard"
        );
    }
}
