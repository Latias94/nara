use std::{
    collections::HashMap,
    sync::{Arc, Weak},
};

use crate::shader::builtin::TERRAIN_3D;
use bytemuck::{Pod, Zeroable};
use nara_core::{Aabb3d, Color, Mat3, Mat4, Vec3};
use nara_ecs::{Component, World};
use nara_render_3d::{
    RenderFeature3d, RenderFeature3dPrepare, RenderFeature3dShadowCasterView, RenderFeature3dView,
};
use nara_render_core::{ExtractedView, RenderFramePacket, gpu::WgpuRenderError};
use nara_render_data::RenderLayers;
use nara_scene::spatial::Transform3d;

use crate::{
    Heightfield3dAsset,
    clipmap::{MAX_RINGS, RingIndices, effective_ring_count, ring_resolution, ring_transforms},
    gpu::{
        PipelineKey, SurfaceExtraction, SurfacePipeline, UniformBytes, ViewUniform, WorldLighting,
        buffer_layout, finite, immutable_buffer, padded_mat3, rgb, shadow_view, uniform_entry,
    },
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TerrainLayer3d {
    pub base_color: Color,
    pub roughness: f32,
    pub metallic: f32,
    /// Repeats of the procedural detail per local unit.
    pub uv_scale: f32,
}

impl Default for TerrainLayer3d {
    fn default() -> Self {
        Self {
            base_color: Color::rgb(0.21, 0.33, 0.13),
            roughness: 0.85,
            metallic: 0.0,
            uv_scale: 1.0,
        }
    }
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
        Self {
            heightfield: heightfield.into(),
            layers: [TerrainLayer3d::default(); 4],
            slope_layer: None,
            slope_start: 0.15,
            slope_end: 0.45,
            lod_rings: 4,
            ring_grid_resolution: 32,
            skirt_depth: 1.0,
            render_layers: RenderLayers::DEFAULT,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct TerrainUniform {
    view: ViewUniform,
    world_from_local: [[f32; 4]; 4],
    normal_from_local: [[f32; 4]; 3],
    grid: [u32; 4],
    terrain: [f32; 4],
    slope: [f32; 4],
    rings: [[f32; 4]; MAX_RINGS],
    layers: [LayerUniform; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct LayerUniform {
    color_roughness: [f32; 4],
    params: [f32; 4],
}

impl From<TerrainLayer3d> for LayerUniform {
    fn from(layer: TerrainLayer3d) -> Self {
        Self {
            color_roughness: rgb(layer.base_color)
                .extend(finite(layer.roughness, 0.85).clamp(0.045, 1.0))
                .to_array(),
            params: [
                finite(layer.metallic, 0.0).clamp(0.0, 1.0),
                finite(layer.uv_scale, 1.0).max(0.0),
                0.0,
                0.0,
            ],
        }
    }
}

struct Grid {
    indices: wgpu::Buffer,
    center_indices: u32,
    total_indices: u32,
}

type SampleKey = (usize, usize);

struct Samples<T> {
    source: Weak<[T]>,
    buffer: wgpu::Buffer,
}

struct TerrainGpu {
    pipeline: SurfacePipeline,
    lighting: WorldLighting,
    grids: HashMap<u32, Grid>,
    heights: HashMap<SampleKey, Samples<f32>>,
    splats: HashMap<SampleKey, Samples<[u8; 4]>>,
    default_splat: wgpu::Buffer,
}

impl TerrainGpu {
    fn new(gpu: &mut RenderFeature3dPrepare<'_, '_>) -> Result<Self, WgpuRenderError> {
        let storage = wgpu::BufferBindingType::Storage { read_only: true };
        let lighting = WorldLighting::new(gpu.device());
        let pipeline = SurfacePipeline::new(
            gpu.device(),
            "nara_terrain3d",
            TERRAIN_3D,
            &[
                buffer_layout(0, wgpu::BufferBindingType::Uniform),
                buffer_layout(1, storage),
                buffer_layout(2, storage),
            ],
            &lighting.layout,
        );
        let default_splat = immutable_buffer(
            gpu,
            "nara_terrain3d_default_splat",
            wgpu::BufferUsages::STORAGE,
            &[255, 0, 0, 0],
        )?;
        Ok(Self {
            pipeline,
            lighting,
            grids: HashMap::new(),
            heights: HashMap::new(),
            splats: HashMap::new(),
            default_splat,
        })
    }

    fn buffers(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        field: &Heightfield3dAsset,
        resolution: u32,
    ) -> Result<(&Grid, &wgpu::Buffer, &wgpu::Buffer), WgpuRenderError> {
        use std::collections::hash_map::Entry;

        let grid = match self.grids.entry(resolution) {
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
        };
        let heights = resident_samples(
            &mut self.heights,
            field.heights(),
            gpu,
            "nara_terrain3d_heights",
        )?;
        let splats = match field.splat_weights() {
            Some(source) => {
                resident_samples(&mut self.splats, source, gpu, "nara_terrain3d_splats")?
            }
            None => &self.default_splat,
        };
        Ok((grid, heights, splats))
    }
}

fn resident_samples<'a, T: Pod>(
    cache: &'a mut HashMap<SampleKey, Samples<T>>,
    source: &Arc<[T]>,
    gpu: &mut RenderFeature3dPrepare<'_, '_>,
    label: &'static str,
) -> Result<&'a wgpu::Buffer, WgpuRenderError> {
    let key = (Arc::as_ptr(source) as *const T as usize, source.len());
    let weak = Arc::downgrade(source);
    let reuse = cache
        .get(&key)
        .is_some_and(|entry| entry.source.strong_count() > 0 && Weak::ptr_eq(&entry.source, &weak));
    if !reuse {
        cache.insert(
            key,
            Samples {
                source: weak,
                buffer: immutable_buffer(
                    gpu,
                    label,
                    wgpu::BufferUsages::STORAGE,
                    bytemuck::cast_slice(source),
                )?,
            },
        );
    }
    Ok(&cache[&key].buffer)
}

struct TerrainDraw {
    bindings: wgpu::BindGroup,
    index: wgpu::Buffer,
    total_indices: u32,
    center_indices: u32,
    rings: u32,
}

/// Draws terrain into the opaque color and reverse-Z depth before translucency.
#[derive(Default)]
pub struct TerrainFeature3d {
    extraction: SurfaceExtraction<Terrain3d>,
    gpu: Option<TerrainGpu>,
    pipeline: Option<wgpu::RenderPipeline>,
    lighting: Option<wgpu::BindGroup>,
    bytes: UniformBytes,
    pending: Vec<(usize, u64, u32)>,
    draws: Vec<TerrainDraw>,
}

impl RenderFeature3d for TerrainFeature3d {
    fn shared_texture_inputs(&self) -> &'static [&'static str] {
        &[nara_render_3d::CLOUD_SHADOW_LABEL]
    }

    fn extract(&mut self, world: &World, frame: &RenderFramePacket) {
        self.extraction.capture(world, frame);
        if let Some(gpu) = &mut self.gpu {
            gpu.heights
                .retain(|_, samples| samples.source.strong_count() > 0);
            gpu.splats
                .retain(|_, samples| samples.source.strong_count() > 0);
        }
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
                pass.set_bind_group(0, &draw.bindings, &[]);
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
        self.draws.clear();
        self.pipeline = None;
        self.gpu = None;
        self.lighting = None;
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
        self.draws.clear();
        self.lighting = None;
        self.pipeline = None;
        self.bytes.clear();
        self.pending.clear();
        let Some(&mask) = self.extraction.view_layers.get(&view.view.id) else {
            return Ok(());
        };
        let alignment = gpu.device().limits().min_uniform_buffer_offset_alignment as usize;
        let view_uniform = ViewUniform::new(view);
        for (index, surface) in self.extraction.surfaces.iter().enumerate() {
            let terrain = &surface.component;
            if !mask.intersects(terrain.render_layers) {
                continue;
            }
            let local_eye = surface
                .local_from_world
                .transform_point3(view.camera_position);
            if !local_eye.is_finite() {
                continue;
            }
            let field = &terrain.heightfield;
            let resolution = ring_resolution(terrain.ring_grid_resolution);
            let count = effective_ring_count(field, resolution, terrain.lod_rings);
            let slope = terrain
                .slope_layer
                .filter(|&layer| layer < 4)
                .map_or(-1.0, f32::from);
            let start = finite(terrain.slope_start, 0.15).clamp(0.0, 1.0);
            let end = finite(terrain.slope_end, 0.45).clamp(start, 1.0);
            let uniform = TerrainUniform {
                view: view_uniform,
                world_from_local: Mat4::from(surface.world_from_local).to_cols_array_2d(),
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
                rings: ring_transforms(field, local_eye, resolution, count),
                layers: terrain.layers.map(LayerUniform::from),
            };
            self.pending
                .push((index, self.bytes.push(&uniform, alignment), count as u32));
        }
        if self.pending.is_empty() {
            return Ok(());
        }
        if self.gpu.is_none() {
            self.gpu = Some(TerrainGpu::new(gpu)?);
        }
        let Some(state) = &mut self.gpu else {
            return Ok(());
        };
        let uniforms = self.bytes.upload(gpu, "nara_terrain3d_uniforms")?;
        if shade {
            self.lighting = Some(state.lighting.prepare(gpu, view)?);
        }
        self.pipeline = Some(state.pipeline.pipeline(gpu.device(), "nara_terrain3d", key));
        for &(index, offset, rings) in &self.pending {
            let terrain = &self.extraction.surfaces[index].component;
            let (grid, heights, splats) = state.buffers(
                gpu,
                &terrain.heightfield,
                ring_resolution(terrain.ring_grid_resolution),
            )?;
            let index = grid.indices.clone();
            let total_indices = if terrain.skirt_depth > 0.0 {
                grid.total_indices
            } else {
                grid.total_indices - ring_resolution(terrain.ring_grid_resolution) * 24
            };
            let center_indices = grid.center_indices;
            let height_binding = heights.clone();
            let splat_binding = splats.clone();
            let bindings = gpu.device().create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("nara_terrain3d"),
                layout: &state.pipeline.bindings,
                entries: &[
                    uniform_entry::<TerrainUniform>(&uniforms, offset),
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: height_binding.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: splat_binding.as_entire_binding(),
                    },
                ],
            });
            self.draws.push(TerrainDraw {
                bindings,
                index,
                total_indices,
                center_indices,
                rings,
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
