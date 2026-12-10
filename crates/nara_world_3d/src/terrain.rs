use std::{collections::HashMap, num::NonZeroU64, sync::Arc};

use crate::shader::builtin::TERRAIN_3D;
use bytemuck::{Pod, Zeroable};
use nara_asset::AssetProductRef;
use nara_core::{Aabb3d, Mat3, Mat4, Vec3};
use nara_ecs::{Component, World};
use nara_render_3d::{
    RenderFeature3d, RenderFeature3dPrepare, RenderFeature3dShadowCasterView, RenderFeature3dView,
};
use nara_render_core::{ExtractedView, RenderFramePacket, gpu::WgpuRenderError};
use nara_render_data::{RenderLayers, Terrain3dSource};
use nara_scene::spatial::Transform3d;

use crate::{
    Heightfield3dAsset,
    clipmap::{MAX_RINGS, RingIndices, effective_ring_count, ring_resolution, ring_transforms},
    gpu::{
        PipelineKey, SurfaceExtraction, SurfacePipeline, ViewUniform, WorldLighting, buffer_layout,
        finite, immutable_buffer, padded_mat3, rgb, sampler_entry, shadow_view, texture_entry,
        uniform_entry,
    },
    heightfield::SharedHeightfieldBuffers,
};

pub use nara_render_data::TerrainLayer3d;

mod textures;
use textures::{TerrainTextureCache, TerrainTextures};

#[cfg(all(test, not(target_family = "wasm")))]
mod gpu_tests;

const TERRAIN_LABEL: &str = "nara_terrain3d";

pub(crate) fn layer_texture_refs(layer: &TerrainLayer3d) -> [Option<AssetProductRef>; 3] {
    [
        layer.base_color_texture,
        layer.normal_texture,
        layer.roughness_ao_texture,
    ]
}

/// A finite heightfield rendered with camera-centered, nested levels of detail.
#[derive(Clone, Debug, Component)]
#[require(Transform3d)]
pub struct Terrain3d {
    pub heightfield: Arc<Heightfield3dAsset>,
    pub layers: [TerrainLayer3d; 4],
    pub slope_layer: Option<u8>,
    /// Start of the cliff blend, measured as `1 - dot(normal, terrain_up)`.
    pub slope_start: f32,
    pub slope_end: f32,
    /// Clamped to 1 through 6. The center grid is the first level.
    pub lod_rings: u32,
    /// Quads per ring edge, rounded up to a multiple of four in 16 through 128.
    pub ring_grid_resolution: u32,
    /// Depth of each rim's vertical skirt in local units.
    pub skirt_depth: f32,
    pub render_layers: RenderLayers,
}

impl Terrain3d {
    pub fn new(heightfield: impl Into<Arc<Heightfield3dAsset>>) -> Self {
        Self::from_source(heightfield.into(), &Terrain3dSource::default())
    }

    pub(crate) fn from_source(
        heightfield: Arc<Heightfield3dAsset>,
        source: &Terrain3dSource,
    ) -> Self {
        Self {
            heightfield,
            layers: std::array::from_fn(|i| source.layers.get(i).copied().unwrap_or_default()),
            slope_layer: source.slope_layer,
            slope_start: source.slope_start,
            slope_end: source.slope_end,
            lod_rings: source.lod_rings,
            ring_grid_resolution: source.ring_grid_resolution,
            skirt_depth: source.skirt_depth,
            render_layers: source.render_layers,
        }
    }
}
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct TerrainUniform {
    view: ViewUniform,
    world_from_local: [[f32; 4]; 4],
    clip_from_local: [[f32; 4]; 4],
    normal_from_local: [[f32; 4]; 3],
    grid: [u32; 4],
    terrain: [f32; 4],
    slope: [f32; 4],
    rings: [[f32; 4]; MAX_RINGS],
    layers: [LayerUniform; 4],
    texture_masks: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct LayerUniform {
    color_roughness: [f32; 4],
    params: [f32; 4],
}

impl LayerUniform {
    fn new(layer: TerrainLayer3d) -> Self {
        Self {
            color_roughness: rgb(layer.base_color)
                .extend(finite(layer.roughness, 0.85).clamp(0.045, 1.0))
                .to_array(),
            params: [
                finite(layer.metallic, 0.0).clamp(0.0, 1.0),
                finite(layer.uv_scale, 1.0).clamp(0.0, 16_384.0),
                finite(layer.triplanar_blend_sharpness, 4.0).clamp(1.0, 16.0),
                finite(layer.triplanar_slope_threshold, 0.35).clamp(0.0, 1.0),
            ],
        }
    }
}

struct Grid {
    indices: wgpu::Buffer,
    center_indices: u32,
    total_indices: u32,
}

struct TerrainGpu {
    pipeline: SurfacePipeline,
    lighting: WorldLighting,
    grids: HashMap<u32, Grid>,
    textures: TerrainTextureCache,
    uniforms: Option<wgpu::Buffer>,
    bindings: HashMap<TerrainBindingKey, TerrainBinding>,
    submission: Option<NonZeroU64>,
}

#[derive(PartialEq, Eq, Hash)]
struct TerrainBindingKey {
    heights: wgpu::Buffer,
    splats: wgpu::Buffer,
    textures: [wgpu::TextureView; 3],
}

struct TerrainBinding {
    group: wgpu::BindGroup,
    last_used: Option<NonZeroU64>,
}

impl TerrainGpu {
    fn new(gpu: &mut RenderFeature3dPrepare<'_, '_>, submission: Option<NonZeroU64>) -> Self {
        let storage = wgpu::BufferBindingType::Storage { read_only: true };
        let lighting = WorldLighting::with_directional_cookies(gpu.device());
        let [albedo, normal, roughness_ao, sampler] = TerrainTextureCache::layout();
        let pipeline = SurfacePipeline::new(
            gpu.device(),
            TERRAIN_LABEL,
            TERRAIN_3D,
            &[
                wgpu::BindGroupLayoutEntry {
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: true,
                        min_binding_size: wgpu::BufferSize::new(size_of::<TerrainUniform>() as u64),
                    },
                    ..buffer_layout(0, wgpu::BufferBindingType::Uniform)
                },
                buffer_layout(1, storage),
                buffer_layout(2, storage),
                albedo,
                normal,
                roughness_ao,
                sampler,
            ],
            &lighting.layout,
        );
        Self {
            pipeline,
            lighting,
            grids: HashMap::new(),
            textures: TerrainTextureCache::new(gpu),
            uniforms: None,
            bindings: HashMap::new(),
            submission,
        }
    }

    fn begin_submission(&mut self, submission: Option<NonZeroU64>) {
        // Graph planning has no submission ID. All recorded targets share one ID.
        if submission.is_some() && self.submission != submission {
            let previous = std::mem::replace(&mut self.submission, submission);
            self.bindings
                .retain(|_, binding| binding.last_used == previous);
        }
    }

    fn upload_uniforms(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        bytes: &[u8],
    ) -> Result<wgpu::Buffer, WgpuRenderError> {
        let size = bytes.len() as u64;
        let limit = gpu.device().limits().max_buffer_size;
        if size > limit.min(u64::from(u32::MAX)) {
            return Err(WgpuRenderError::Capacity("terrain uniforms"));
        }
        let source =
            gpu.upload_buffer("nara_terrain3d_upload", wgpu::BufferUsages::COPY_SRC, bytes)?;
        let uniforms = match &self.uniforms {
            Some(buffer) if buffer.size() >= size => buffer.clone(),
            _ => {
                let buffer = gpu.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("nara_terrain3d_uniforms"),
                    size: size.next_power_of_two().min(limit),
                    usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                });
                self.uniforms = Some(buffer.clone());
                self.bindings.clear();
                buffer
            }
        };
        // Keep view and cascade writes ordered with their draws while sharing the bind groups.
        gpu.encoder()
            .copy_buffer_to_buffer(&source, 0, &uniforms, 0, size);
        Ok(uniforms)
    }

    fn bind(
        &mut self,
        device: &wgpu::Device,
        uniforms: &wgpu::Buffer,
        resources: TerrainBindingKey,
    ) -> wgpu::BindGroup {
        let last_used = self.submission;
        let group = self.bindings.entry(resources).or_insert_with_key(|key| {
            let [albedo, normal, roughness_ao] = &key.textures;
            let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some(TERRAIN_LABEL),
                layout: &self.pipeline.bindings,
                entries: &[
                    uniform_entry::<TerrainUniform>(uniforms, 0),
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: key.heights.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: key.splats.as_entire_binding(),
                    },
                    texture_entry(3, albedo),
                    texture_entry(4, normal),
                    texture_entry(5, roughness_ao),
                    sampler_entry(6, &self.textures.sampler),
                ],
            });
            TerrainBinding { group, last_used }
        });
        group.last_used = last_used;
        group.group.clone()
    }

    fn grid(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        resolution: u32,
    ) -> Result<&Grid, WgpuRenderError> {
        use std::collections::hash_map::Entry;

        Ok(match self.grids.entry(resolution) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let mesh = RingIndices::new(resolution);
                let indices = immutable_buffer(
                    gpu,
                    "nara_terrain3d_indices",
                    wgpu::BufferUsages::INDEX,
                    bytemuck::cast_slice(&mesh.indices),
                )?;
                entry.insert(Grid {
                    indices,
                    center_indices: mesh.ring_start,
                    total_indices: mesh.indices.len() as u32,
                })
            }
        })
    }
}

struct TerrainDraw {
    bindings: wgpu::BindGroup,
    uniform_offset: u32,
    index: wgpu::Buffer,
    total_indices: u32,
    center_indices: u32,
    rings: u32,
}

struct PendingDraw {
    surface_index: usize,
    uniform_offset: u32,
    rings: u32,
    textures: [wgpu::TextureView; 3],
}

/// Draws terrain into the opaque color and reverse-Z depth before translucency.
#[derive(Default)]
pub struct TerrainFeature3d {
    extraction: SurfaceExtraction<Terrain3d>,
    textures: Vec<TerrainTextures>,
    heightfield_buffers: SharedHeightfieldBuffers,
    gpu: Option<TerrainGpu>,
    submission: Option<NonZeroU64>,
    pipeline: Option<wgpu::RenderPipeline>,
    lighting: Option<wgpu::BindGroup>,
    bytes: Vec<u8>,
    pending: Vec<PendingDraw>,
    draws: Vec<TerrainDraw>,
}

impl TerrainFeature3d {
    pub(crate) fn with_heightfield_buffers(heightfield_buffers: SharedHeightfieldBuffers) -> Self {
        Self {
            heightfield_buffers,
            ..Self::default()
        }
    }

    fn clear_draws(&mut self) {
        self.pending.clear();
        self.draws.clear();
        self.pipeline = None;
        self.lighting = None;
    }
}

impl RenderFeature3d for TerrainFeature3d {
    fn shared_texture_inputs(&self) -> &'static [&'static str] {
        &[nara_render_3d::CLOUD_SHADOW_LABEL]
    }

    fn extract(&mut self, world: &World, frame: &RenderFramePacket) {
        self.clear_draws();
        self.submission = frame.presentation_stamp().submission_id;
        self.extraction.capture(world, frame);
        self.textures.clear();
        self.textures.extend(
            self.extraction
                .surfaces
                .iter()
                .map(|surface| TerrainTextures::capture(world, &surface.component.layers)),
        );
        if let Some(gpu) = &mut self.gpu {
            gpu.begin_submission(self.submission);
            gpu.textures.retain(&self.textures);
            if self.extraction.surfaces.is_empty() {
                gpu.bindings.clear();
            }
        }
        self.heightfield_buffers.prune();
    }

    fn is_active_for_view(&self, view: &ExtractedView) -> bool {
        self.extraction
            .view_layers
            .get(&view.id)
            .is_some_and(|mask| {
                self.extraction
                    .surfaces
                    .iter()
                    .any(|surface| mask.intersects(surface.component.render_layers))
            })
    }

    fn participates_in_depth_prepass(&self) -> bool {
        true
    }
    fn casts_shadows(&self) -> bool {
        true
    }
    fn needs_shadow_cascades(&self) -> bool {
        true
    }

    fn needs_directional_light_cookies(&self) -> bool {
        true
    }

    fn shadow_caster_bounds(&self, view: &ExtractedView, visit: &mut dyn FnMut(Aabb3d)) {
        let Some(mask) = self.extraction.view_layers.get(&view.id) else {
            return;
        };
        for surface in self
            .extraction
            .surfaces
            .iter()
            .filter(|surface| mask.intersects(surface.component.render_layers))
        {
            let terrain = &surface.component;
            let field = &terrain.heightfield;
            let half = field.size() * 0.5;
            let (low, high) = field.height_range();
            if let Some(bounds) = Aabb3d::new(
                Vec3::new(
                    -half.x,
                    low - finite(terrain.skirt_depth, 1.0).max(0.0),
                    -half.y,
                ),
                Vec3::new(half.x, high, half.y),
            )
            .and_then(|bounds| bounds.transformed(surface.world_from_local))
            {
                visit(bounds);
            }
        }
    }

    fn prepare_depth_prepass(
        &mut self,
        view: &RenderFeature3dView<'_>,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.prepare_surface(view, gpu, PipelineKey::depth(view, false), false)
    }

    fn record_depth_prepass(
        &mut self,
        view: &RenderFeature3dView<'_>,
        pass: &mut wgpu::RenderPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        self.record(view, pass)
    }

    fn prepare_shadow_caster(
        &mut self,
        cascade: &RenderFeature3dShadowCasterView<'_>,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let view = shadow_view(cascade);
        self.prepare_surface(&view, gpu, PipelineKey::depth(&view, true), false)
    }

    fn record_shadow_caster(
        &mut self,
        cascade: &RenderFeature3dShadowCasterView<'_>,
        pass: &mut wgpu::RenderPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        self.record(&cascade.camera, pass)
    }

    fn prepare(
        &mut self,
        view: &RenderFeature3dView<'_>,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.prepare_surface(view, gpu, view.into(), true)
    }

    fn record(
        &mut self,
        _: &RenderFeature3dView<'_>,
        pass: &mut wgpu::RenderPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        if let Some(pipeline) = &self.pipeline {
            pass.set_pipeline(pipeline);
            if let Some(lighting) = &self.lighting {
                pass.set_bind_group(1, lighting, &[]);
            }
            for draw in &self.draws {
                pass.set_bind_group(0, &draw.bindings, &[draw.uniform_offset]);
                pass.set_index_buffer(draw.index.slice(..), wgpu::IndexFormat::Uint32);
                pass.draw_indexed(0..draw.total_indices, 0, 0..1);
                if draw.rings > 1 {
                    pass.draw_indexed(draw.center_indices..draw.total_indices, 0, 1..draw.rings);
                }
            }
        }
        Ok(())
    }

    fn clear_caches(&mut self) {
        self.clear_draws();
        self.gpu = None;
    }
}

impl TerrainFeature3d {
    fn prepare_surface(
        &mut self,
        view: &RenderFeature3dView<'_>,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        key: PipelineKey,
        shade: bool,
    ) -> Result<(), WgpuRenderError> {
        self.clear_draws();
        self.bytes.clear();
        let Some(&mask) = self.extraction.view_layers.get(&view.view.id) else {
            return Ok(());
        };
        let mut surfaces = self
            .extraction
            .surfaces
            .iter()
            .enumerate()
            .filter_map(|(index, surface)| {
                if !mask.intersects(surface.component.render_layers) {
                    return None;
                }
                let local_eye = surface.local_eye(view.raster_origin());
                local_eye
                    .iter()
                    .all(|axis| axis.is_finite())
                    .then_some((index, surface, local_eye))
            })
            .peekable();
        if surfaces.peek().is_none() {
            return Ok(());
        }
        let state = self
            .gpu
            .get_or_insert_with(|| TerrainGpu::new(gpu, self.submission));
        let alignment = gpu.device().limits().min_uniform_buffer_offset_alignment as usize;
        let view_uniform = ViewUniform::new(view);
        for (index, surface, local_eye) in surfaces {
            let terrain = &surface.component;
            let field = &terrain.heightfield;
            let resolution = ring_resolution(terrain.ring_grid_resolution);
            let count = effective_ring_count(field, resolution, terrain.lod_rings);
            let slope = terrain
                .slope_layer
                .filter(|&layer| layer < 4)
                .map_or(-1.0, f32::from);
            let start = finite(terrain.slope_start, 0.15).clamp(0.0, 1.0);
            let end = finite(terrain.slope_end, 0.45).clamp(start, 1.0);
            let (textures, texture_masks) = state
                .textures
                .views(gpu, shade.then_some(&self.textures[index]))?;
            let world_from_local = Mat4::from(surface.world_from_local);
            let mut relative = world_from_local;
            relative.w_axis -= view.raster_origin().extend(0.0);
            let uniform = TerrainUniform {
                view: view_uniform,
                world_from_local: world_from_local.to_cols_array_2d(),
                clip_from_local: (view.raster_relative_world_to_clip * relative).to_cols_array_2d(),
                normal_from_local: padded_mat3(
                    Mat3::from(surface.local_from_world.matrix3).transpose(),
                ),
                grid: [
                    field.columns() as u32,
                    field.rows() as u32,
                    resolution,
                    count as u32,
                ],
                terrain: [
                    field.size().x,
                    field.size().y,
                    field.height_scale(),
                    finite(terrain.skirt_depth, 1.0).max(0.0),
                ],
                slope: [
                    slope,
                    start,
                    end,
                    f32::from(field.splat_weights().is_some()),
                ],
                rings: ring_transforms(field, local_eye, count),
                layers: terrain.layers.map(LayerUniform::new),
                texture_masks,
            };
            let offset = self.bytes.len().next_multiple_of(alignment);
            self.bytes.resize(offset, 0);
            self.bytes.extend_from_slice(bytemuck::bytes_of(&uniform));
            self.pending.push(PendingDraw {
                surface_index: index,
                uniform_offset: u32::try_from(offset)
                    .map_err(|_| WgpuRenderError::Capacity("terrain uniforms"))?,
                rings: count as u32,
                textures,
            });
        }
        let uniforms = state.upload_uniforms(gpu, &self.bytes)?;
        if shade {
            self.lighting = Some(state.lighting.prepare(gpu, view)?);
        }
        self.pipeline = Some(state.pipeline.pipeline(gpu.device(), TERRAIN_LABEL, key));
        for draw in self.pending.drain(..) {
            let terrain = &self.extraction.surfaces[draw.surface_index].component;
            let grid = state.grid(gpu, ring_resolution(terrain.ring_grid_resolution))?;
            let (heights, splats) = self.heightfield_buffers.get(gpu, &terrain.heightfield)?;
            let index_buffer = grid.indices.clone();
            let total_indices = if terrain.skirt_depth > 0.0 {
                grid.total_indices
            } else {
                grid.total_indices - ring_resolution(terrain.ring_grid_resolution) * 24
            };
            let center_indices = grid.center_indices;
            let bindings = state.bind(
                gpu.device(),
                &uniforms,
                TerrainBindingKey {
                    heights,
                    splats,
                    textures: draw.textures,
                },
            );
            self.draws.push(TerrainDraw {
                bindings,
                uniform_offset: draw.uniform_offset,
                index: index_buffer,
                total_indices,
                center_indices,
                rings: draw.rings,
            });
        }
        gpu.record_draw_calls(
            self.draws
                .iter()
                .map(|draw| 1 + usize::from(draw.rings > 1))
                .sum(),
        );
        Ok(())
    }
}
