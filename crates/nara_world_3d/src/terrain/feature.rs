use nara_ecs::{DetectChanges, bevy_ecs::change_detection::Tick};
use std::sync::Arc;
use std::{
    collections::{HashMap, HashSet},
    num::NonZeroU64,
    ops::Range,
};

use crate::shader::builtin::TERRAIN_3D;
use bytemuck::{Pod, Zeroable};
use nara_app::diagnostics::emit_diagnostic_to_tracing;
use nara_core::{Aabb3d, Diagnostic, DiagnosticSeverity, Mat3, Mat4, Vec2, Vec3};
use nara_ecs::{Entity, World, bevy_ecs::world::WorldId};
use nara_render_3d::{
    FeatureHook, FeatureTextureRead, RenderFeature3d, RenderFeature3dPrepare,
    RenderFeature3dShadowCasterView, RenderFeature3dView, ViewBlackboard,
    WorldAccumulationFieldMetadata, WorldFieldShared,
};
use nara_render_core::{
    ExtractedView, RenderFramePacket,
    gpu::{GpuAllocationId, SubmissionFieldTexture, WgpuRenderError, bind_group},
};
use nara_render_data::{RenderLayers, TerrainMaterialSet3d, TerrainMaterialSplat3d};

use crate::{
    clipmap::{MAX_RINGS, RingIndices, effective_ring_count, ring_resolution, ring_transforms},
    gpu::{
        ComponentQuery, PipelineKey, SurfaceExtraction, SurfaceFrustum, SurfacePipeline,
        ViewUniform, WorldLighting, buffer_layout, finite, immutable_buffer, padded_mat3, rgb,
        sampler_entry, shadow_view, texture_entry, texture_layout, uniform_entry,
    },
    heightfield::SharedHeightfieldBuffers,
};

use super::{
    Terrain3d, TerrainLayer3d,
    textures::{TerrainTextureCache, TerrainTextures},
};
use crate::{SurfaceAccumulation3d, SurfaceAccumulationOverrides3d};

fn terrain_accumulation<'a>(
    board: &'a ViewBlackboard<'_, '_>,
    mask: RenderLayers,
) -> Result<
    (
        Option<SubmissionFieldTexture<'a>>,
        Option<&'a WorldAccumulationFieldMetadata>,
    ),
    WgpuRenderError,
> {
    let Some(metadata) = board
        .get::<WorldAccumulationFieldMetadata>()
        .filter(|metadata| mask.intersects(metadata.render_layers))
    else {
        return Ok((None, None));
    };
    let Some(field) = board.submission_field(WorldFieldShared::ACCUMULATION)? else {
        return Ok((None, None));
    };
    let layers = field.texture.target.view.texture().depth_or_array_layers();
    if metadata.cascade_count > 3 || metadata.cascade_count > layers {
        return Err(WgpuRenderError::Validation(format!(
            "terrain accumulation has {} cascades for a {layers}-layer texture (maximum 3)",
            metadata.cascade_count,
        )));
    }
    Ok((Some(field), Some(metadata)))
}

#[cfg(all(test, not(target_family = "wasm")))]
mod gpu_tests;

const TERRAIN_LABEL: &str = "nara_terrain3d";
const MAX_LAYERS: usize = TerrainMaterialSet3d::MAX_LAYERS;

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
    layers: [LayerUniform; MAX_LAYERS],
    texture_masks: [[u32; 4]; MAX_LAYERS / 4],
    material_grid: [u32; 4],
    blend: [f32; 4],
    accumulation: AccumulationUniform,
}

impl TerrainUniform {
    #[allow(clippy::too_many_arguments)]
    fn build(
        view: &RenderFeature3dView<'_>,
        view_uniform: ViewUniform,
        surface: &crate::gpu::Surface<Arc<Terrain3d>>,
        tiles: &VisibleTiles,
        texture_masks: [u32; MAX_LAYERS],
        origin: [f64; 3],
        accumulation: Option<&WorldAccumulationFieldMetadata>,
        settings: SurfaceAccumulation3d,
        overrides: SurfaceAccumulationOverrides3d,
    ) -> Self {
        let terrain = &surface.component;
        let field = &terrain.heightfield;
        let resolution = ring_resolution(terrain.settings.ring_grid_resolution);
        let count = tiles.count;
        let layers = terrain.material_layers();
        let material_grid = terrain
            .settings
            .material_splat
            .as_ref()
            .map_or([0; 2], |splat| [splat.columns, splat.rows]);
        let fallback_layer = TerrainLayer3d::default();
        let slope = terrain
            .settings
            .slope_layer
            .filter(|&layer| usize::from(layer) < layers.len())
            .map_or(-1.0, f32::from);
        let start = finite(terrain.settings.slope_start, 0.15).clamp(0.0, 1.0);
        let end = finite(terrain.settings.slope_end, 0.45).clamp(start, 1.0);
        let world_from_local = Mat4::from(surface.world_from_local);
        let absolute = std::array::from_fn(|i| origin[i] + f64::from(world_from_local.w_axis[i]));
        let mut relative = world_from_local;
        relative.w_axis -= view.raster_origin().extend(0.0);
        Self {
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
                finite(terrain.settings.skirt_depth, 1.0).max(0.0),
            ],
            slope: [
                slope,
                start,
                end,
                f32::from(field.splat_weights().is_some()),
            ],
            rings: tiles.transforms,
            layers: std::array::from_fn(|i| {
                LayerUniform::new(layers.get(i).unwrap_or(&fallback_layer))
            }),
            texture_masks: std::array::from_fn(|i| texture_masks[i * 4..][..4].try_into().unwrap()),
            material_grid: [
                material_grid[0],
                material_grid[1],
                layers.len().max(1) as u32,
                0,
            ],
            blend: [
                finite(terrain.settings.height_blend_sharpness, 0.0).clamp(0.0, 32.0),
                0.0,
                0.0,
                0.0,
            ],
            accumulation: accumulation.map_or_else(AccumulationUniform::zeroed, |field| {
                AccumulationUniform::new(field, settings, overrides, absolute)
            }),
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct LayerUniform {
    color_roughness: [f32; 4],
    params: [f32; 4],
    receptivity_bias: [f32; 4],
    projection: [f32; 4],
}

impl LayerUniform {
    fn new(layer: &TerrainLayer3d) -> Self {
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
            receptivity_bias: [
                finite(layer.snow_receptivity, 1.0).clamp(0.0, 1.0),
                finite(layer.wetness_receptivity, 1.0).clamp(0.0, 1.0),
                finite(layer.litter_receptivity, 1.0).clamp(0.0, 1.0),
                finite(layer.height_blend_bias, 0.0).clamp(-1.0, 1.0),
            ],
            projection: [
                finite(layer.triplanar_cliff_weight, 1.0).clamp(0.0, 1.0),
                0.0,
                0.0,
                0.0,
            ],
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct AccumulationUniform {
    cascades: [[f32; 4]; 3],
    snow: [f32; 4],
    litter: [f32; 4],
    frost: [f32; 4],
    wet: [f32; 4],
    scales: [f32; 4],
}

impl AccumulationUniform {
    fn new(
        metadata: &WorldAccumulationFieldMetadata,
        settings: SurfaceAccumulation3d,
        overrides: SurfaceAccumulationOverrides3d,
        origin: [f64; 3],
    ) -> Self {
        let color =
            |color: nara_core::LinearRgb| color.to_vec3().map(|v| finite(v, 0.0).clamp(0.0, 1.0));
        Self {
            cascades: metadata
                .cascades
                .map(|bounds| bounds.camera_relative_uv_params(origin)),
            snow: color(settings.snow_albedo)
                .extend(finite(settings.snow_roughness, 0.78).clamp(0.045, 1.0))
                .to_array(),
            litter: color(settings.litter_color).extend(0.0).to_array(),
            frost: color(settings.frost_tint).extend(0.0).to_array(),
            wet: [
                finite(settings.wet_darkening, 0.3).clamp(0.0, 1.0),
                finite(settings.wet_roughness_scale, 0.36).clamp(0.045, 1.0),
                metadata.cascade_count as f32,
                0.0,
            ],
            scales: [
                overrides.snow_scale,
                overrides.wetness_scale,
                overrides.litter_scale,
                overrides.frost_scale,
            ]
            .map(|v| finite(v, 1.0).clamp(0.0, 16.0)),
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
    grids: HashMap<(u32, bool), Grid>,
    textures: TerrainTextureCache,
    uniforms: Option<wgpu::Buffer>,
    local_shadow_uniforms: Option<wgpu::Buffer>,
    material_splats: HashMap<Entity, (Arc<Terrain3d>, wgpu::Buffer)>,
    bindings: HashMap<TerrainBindingKey, TerrainBinding>,
    submission: Option<NonZeroU64>,
    frame: u64,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct TerrainBindingKey {
    uniforms: wgpu::Buffer,
    heights: wgpu::Buffer,
    splats: wgpu::Buffer,
    textures: [wgpu::TextureView; 3],
    coverage: wgpu::TextureView,
    coverage_id: Option<GpuAllocationId>,
}

struct TerrainBinding {
    group: wgpu::BindGroup,
    last_used: u64,
}

fn layout_entries() -> [wgpu::BindGroupLayoutEntry; 8] {
    let storage = wgpu::BufferBindingType::Storage { read_only: true };
    let [albedo, normal, ao_roughness_height, sampler] = TerrainTextureCache::layout();
    [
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
        ao_roughness_height,
        sampler,
        texture_layout(
            7,
            wgpu::ShaderStages::VERTEX_FRAGMENT,
            wgpu::TextureSampleType::Float { filterable: false },
            wgpu::TextureViewDimension::D2Array,
        ),
    ]
}

#[cfg(test)]
#[test]
fn webgpu_core_terrain_layout() {
    nara_render_3d::assert_webgpu_core_layout(
        TERRAIN_LABEL,
        &[
            &layout_entries(),
            &WorldLighting::layout_entries(true),
            &nara_render_3d::scene_lighting_layout_entries(),
        ],
    );
    #[cfg(feature = "shader-reflect")]
    for (entry, counts) in
        nara_pbr_shader::binding_budget::assert_webgpu_core(TERRAIN_LABEL, TERRAIN_3D(), false)
    {
        eprintln!("{entry} {counts:?}");
    }
}

impl TerrainGpu {
    fn new(gpu: &mut RenderFeature3dPrepare<'_, '_>, submission: Option<NonZeroU64>) -> Self {
        let lighting = WorldLighting::with_directional_cookies(gpu.device());
        let pipeline = SurfacePipeline::new(
            gpu.device(),
            TERRAIN_LABEL,
            TERRAIN_3D(),
            &layout_entries(),
            &lighting.layout,
        );
        Self {
            pipeline,
            lighting,
            grids: HashMap::new(),
            textures: TerrainTextureCache::new(gpu),
            uniforms: None,
            local_shadow_uniforms: None,
            material_splats: HashMap::new(),
            bindings: HashMap::new(),
            submission,
            frame: 0,
        }
    }

    fn begin_submission(&mut self, submission: Option<NonZeroU64>) {
        // Graph planning has no submission ID. All recorded targets share one ID.
        if submission.is_some() && self.submission != submission {
            self.submission = submission;
            self.frame += 1;
            // Both halves of the accumulation ping-pong recur every other submission.
            self.bindings.retain(|key, binding| {
                self.frame - binding.last_used <= 2
                    && key.coverage_id.is_none_or(GpuAllocationId::is_live)
            });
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

    fn upload_local_shadow_uniforms(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        bytes: &[u8],
        append_from: usize,
    ) -> Result<(wgpu::Buffer, bool), WgpuRenderError> {
        let size = bytes.len() as u64;
        let limit = gpu.device().limits().max_buffer_size;
        if size > limit.min(u64::from(u32::MAX)) {
            return Err(WgpuRenderError::Capacity("terrain local shadow uniforms"));
        }
        let (uniforms, reallocated) = match &self.local_shadow_uniforms {
            Some(buffer) if buffer.size() >= size => (buffer.clone(), false),
            _ => {
                let buffer = gpu.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("nara_terrain3d_local_shadow_uniforms"),
                    size: size.next_power_of_two().min(limit),
                    usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                });
                self.local_shadow_uniforms = Some(buffer.clone());
                (buffer, true)
            }
        };
        let (offset, slice) = if reallocated {
            (0u64, bytes)
        } else {
            (append_from as u64, &bytes[append_from..])
        };
        if !slice.is_empty() {
            let source = gpu.upload_buffer(
                "nara_terrain3d_local_shadow_upload",
                wgpu::BufferUsages::COPY_SRC,
                slice,
            )?;
            gpu.encoder()
                .copy_buffer_to_buffer(&source, 0, &uniforms, offset, slice.len() as u64);
        }
        Ok((uniforms, reallocated))
    }

    fn bind(&mut self, device: &wgpu::Device, resources: TerrainBindingKey) -> wgpu::BindGroup {
        let last_used = self.frame;
        let group = self.bindings.entry(resources).or_insert_with_key(|key| {
            let [albedo, normal, ao_roughness_height] = &key.textures;
            let group = bind_group(
                device,
                TERRAIN_LABEL,
                &self.pipeline.bindings,
                &[
                    uniform_entry::<TerrainUniform>(&key.uniforms, 0),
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
                    texture_entry(5, ao_roughness_height),
                    sampler_entry(6, &self.textures.sampler),
                    texture_entry(7, &key.coverage),
                ],
            );
            TerrainBinding { group, last_used }
        });
        group.last_used = last_used;
        group.group.clone()
    }

    fn material_splat(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        entity: Entity,
        snapshot: &Arc<Terrain3d>,
        source: &TerrainMaterialSplat3d,
    ) -> Result<wgpu::Buffer, WgpuRenderError> {
        if let Some((cached, buffer)) = self.material_splats.get_mut(&entity) {
            if Arc::ptr_eq(cached, snapshot) {
                return Ok(buffer.clone());
            }
            // Compare only once per changed snapshot, even across multiple cascades.
            if cached.settings.material_splat.as_ref() == Some(source) {
                *cached = Arc::clone(snapshot);
                return Ok(buffer.clone());
            }
        }
        let buffer = immutable_buffer(
            gpu,
            "nara_terrain3d_material_splats",
            wgpu::BufferUsages::STORAGE,
            bytemuck::cast_slice(&source.texels.0),
        )?;
        self.material_splats
            .insert(entity, (Arc::clone(snapshot), buffer.clone()));
        Ok(buffer)
    }

    fn grid(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        resolution: u32,
        skirts: bool,
    ) -> Result<&Grid, WgpuRenderError> {
        use std::collections::hash_map::Entry;

        Ok(match self.grids.entry((resolution, skirts)) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let mesh = RingIndices::new(resolution, skirts);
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
    quadrants: [u8; MAX_RINGS],
}

struct PendingDraw {
    surface_index: usize,
    uniform_offset: u32,
    quadrants: [u8; MAX_RINGS],
    textures: [wgpu::TextureView; 3],
}

/// Draws terrain into the opaque color and reverse-Z depth before translucency.
#[derive(Default)]
pub struct TerrainFeature3d {
    extraction: SurfaceExtraction<Terrain3d, Arc<Terrain3d>>,
    accumulation_query: ComponentQuery<SurfaceAccumulation3d>,
    accumulation_active: bool,
    snapshots: HashMap<Entity, (Option<Tick>, Arc<Terrain3d>)>,
    snapshot_world: Option<WorldId>,
    warned_splats: HashSet<Entity>,
    textures: Vec<TerrainTextures>,
    overrides: Vec<SurfaceAccumulationOverrides3d>,
    heightfield_buffers: SharedHeightfieldBuffers,
    gpu: Option<TerrainGpu>,
    submission: Option<NonZeroU64>,
    pipeline: Option<wgpu::RenderPipeline>,
    lighting: Option<wgpu::BindGroup>,
    bytes: Vec<u8>,
    pending: Vec<PendingDraw>,
    draws: Vec<TerrainDraw>,
    local_shadow_pipeline: Option<wgpu::RenderPipeline>,
    local_shadow_bytes: Vec<u8>,
    local_shadow_tiles: Vec<Range<usize>>,
    local_shadow_draws: Vec<TerrainDraw>,
    local_shadow_keys: Vec<TerrainBindingKey>,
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

    fn clear_local_shadows(&mut self) {
        self.local_shadow_pipeline = None;
        self.local_shadow_bytes.clear();
        self.local_shadow_tiles.clear();
        self.local_shadow_draws.clear();
        self.local_shadow_keys.clear();
    }

    fn retain_snapshots(&mut self, world: &World) {
        if self.snapshot_world != Some(world.id()) {
            self.snapshot_world = Some(world.id());
            self.warned_splats.clear();
            self.snapshots.clear();
        }
        self.warned_splats
            .retain(|&entity| world.get::<Terrain3d>(entity).is_some());
        self.snapshots
            .retain(|&entity, _| world.get::<Terrain3d>(entity).is_some());
    }

    fn capture_terrain(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.retain_snapshots(world);
        self.extraction.capture_with(world, frames, |entity, source| {
            // Direct World edits can share an open tick. Only compare settings while
            // sealing that snapshot. Scheduled frames reuse it by revision alone.
            let changed = source.last_changed();
            let revision = (changed != world.read_change_tick()).then_some(changed);
            if let Some((tick, terrain)) = self.snapshots.get_mut(&entity)
                && Arc::ptr_eq(&terrain.heightfield, &source.heightfield)
                && (*tick == Some(changed) || (tick.is_none() && terrain.settings == source.settings))
            {
                *tick = revision;
                return Arc::clone(terrain);
            }
            let mut terrain = (*source).clone();
            let layer_count = terrain.material_layers().len();
            let validation = terrain
                .settings
                .material_splat
                .as_ref()
                .map_or(Ok(()), |splat| splat.validate(layer_count));
            match validation {
                Ok(()) => {
                    self.warned_splats.remove(&entity);
                }
                Err(error) => {
                    terrain.settings.material_splat = None;
                    if self.warned_splats.insert(entity) {
                        emit_diagnostic_to_tracing(&Diagnostic {
                            severity: DiagnosticSeverity::Warning,
                            code: Some("terrain_material_splat".into()),
                            message: format!(
                                "Ignoring TerrainMaterialSplat3d on {:?} and using heightfield weights. {error}",
                                entity
                            ),
                            location: None,
                        });
                    }
                }
            }
            let terrain = Arc::new(terrain);
            self.snapshots.insert(entity, (revision, Arc::clone(&terrain)));
            terrain
        });
    }
}

impl RenderFeature3d for TerrainFeature3d {
    fn finish_frame_extraction(&mut self, _submitted: bool) {
        self.lighting = None;
        if let Some(gpu) = &mut self.gpu {
            gpu.lighting.finish_frame();
        }
    }

    fn descriptor(&self) -> nara_render_3d::FeatureDescriptor {
        nara_render_3d::FeatureDescriptor {
            flags: nara_render_3d::FeatureFlags::DIRECTIONAL_COOKIES
                | nara_render_3d::FeatureFlags::SCENE_LIGHTING
                | nara_render_3d::FeatureFlags::SHADOW_CASCADES
                | nara_render_3d::FeatureFlags::DEPTH_PREPASS
                | nara_render_3d::FeatureFlags::CAST_SHADOWS
                | nara_render_3d::FeatureFlags::CAST_LOCAL_SHADOWS,
            shared_reads: &[
                FeatureTextureRead {
                    key: crate::CLOUD_LIGHT_MASK,
                    hook: FeatureHook::Prepare,
                    optional: true,
                },
                FeatureTextureRead {
                    key: WorldFieldShared::ACCUMULATION,
                    hook: FeatureHook::Prepare,
                    optional: true,
                },
                FeatureTextureRead {
                    key: WorldFieldShared::ACCUMULATION,
                    hook: FeatureHook::DepthPrepare,
                    optional: true,
                },
                FeatureTextureRead {
                    key: WorldFieldShared::ACCUMULATION,
                    hook: FeatureHook::ShadowPrepare,
                    optional: true,
                },
                FeatureTextureRead {
                    key: WorldFieldShared::ACCUMULATION,
                    hook: FeatureHook::LocalShadow,
                    optional: true,
                },
            ],
            ..nara_render_3d::FeatureDescriptor::new(
                nara_render_3d::RenderFeature3dStage::AfterOpaque,
            )
        }
    }

    fn inspect_demand(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.capture_terrain(world, frames);
    }
    fn extract(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.inspect_demand(world, frames);
        self.extract_inspected(world, frames);
    }
    fn extract_inspected(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.clear_draws();
        self.clear_local_shadows();
        self.accumulation_active = self
            .accumulation_query
            .first_enabled(world, |settings| {
                settings.enabled && settings.cascade_extents_m[0] > 0.0
            })
            .is_some();
        self.submission = frames
            .first()
            .and_then(|frame| frame.presentation_stamp().submission_id);

        self.textures.clear();
        self.textures.extend(
            self.extraction.surfaces.iter().map(|surface| {
                TerrainTextures::capture(world, surface.component.material_layers())
            }),
        );
        self.overrides.clear();
        self.overrides
            .extend(self.extraction.surfaces.iter().map(|surface| {
                world
                    .get::<SurfaceAccumulationOverrides3d>(surface.entity)
                    .copied()
                    .unwrap_or_default()
            }));
        if let Some(gpu) = &mut self.gpu {
            gpu.begin_submission(self.submission);
            gpu.textures.retain(&self.textures);
            if self.extraction.surfaces.is_empty() {
                gpu.bindings.clear();
            }
            gpu.material_splats.retain(|entity, _| {
                !self.warned_splats.contains(entity)
                    && world
                        .get::<Terrain3d>(*entity)
                        .is_some_and(|terrain| terrain.settings.material_splat.is_some())
            });
        }
        self.heightfield_buffers.prune();
    }

    fn is_active_for_view(&self, view: &ExtractedView) -> bool {
        self.extraction
            .view_layers
            .get(&view.id)
            .is_some_and(|mask| {
                self.extraction.surfaces.iter().any(|surface| {
                    mask.sees(surface.entity, surface.component.settings.render_layers)
                })
            })
    }

    fn shadow_caster_bounds(&self, view: &ExtractedView, visit: &mut dyn FnMut(Aabb3d)) {
        let Some(mask) = self.extraction.view_layers.get(&view.id) else {
            return;
        };
        for surface in
            self.extraction.surfaces.iter().filter(|surface| {
                mask.sees(surface.entity, surface.component.settings.render_layers)
            })
        {
            if let Some(bounds) = terrain_bounds(surface)
                .and_then(|bounds| bounds.transformed(surface.world_from_local))
            {
                visit(bounds);
            }
        }
    }

    fn prepare_depth_prepass(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let view = board.attachments();
        self.prepare_surface(view, gpu, PipelineKey::depth(view, false), board, false)
    }

    fn depth_prepass(
        &mut self,
        pass: &mut wgpu::RenderPass<'_>,
        _board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.draw_surface(pass)
    }

    fn shadow_stability(
        &self,
        cascade: &RenderFeature3dShadowCasterView<'_>,
    ) -> nara_render_3d::ShadowStability {
        let Some(mask) = self.extraction.view_layers.get(&cascade.camera.view.id) else {
            return nara_render_3d::ShadowStability::Inactive;
        };
        let view = shadow_view(cascade);
        let frustum =
            SurfaceFrustum::relative(view.raster_relative_world_to_clip, view.raster_origin());
        let mut union: Option<Aabb3d> = None;
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        let mix = |hash: &mut u64, bytes: &[u8]| {
            for &byte in bytes {
                *hash ^= u64::from(byte);
                *hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
        };
        let mut any = false;
        for surface in &self.extraction.surfaces {
            if !mask.sees(surface.entity, surface.component.settings.render_layers) {
                continue;
            }
            let local_eye = surface.local_eye(view.raster_origin());
            if !local_eye.into_iter().all(f64::is_finite) {
                continue;
            }
            let Some(tiles) = visible_tiles(surface, local_eye, frustum.as_ref()) else {
                continue;
            };
            any = true;
            if self.accumulation_active {
                return nara_render_3d::ShadowStability::Dynamic;
            }
            let Some(bounds) = terrain_bounds(surface)
                .and_then(|bounds| bounds.transformed(surface.world_from_local))
            else {
                return nara_render_3d::ShadowStability::Dynamic;
            };
            union = Some(match union {
                Some(current) => Aabb3d::new(
                    current.min().min(bounds.min()),
                    current.max().max(bounds.max()),
                )
                .unwrap_or(current),
                None => bounds,
            });
            let terrain = &surface.component;
            let field = &terrain.heightfield;
            mix(&mut hash, &surface.entity.to_bits().to_le_bytes());
            for value in Mat4::from(surface.world_from_local).to_cols_array() {
                mix(&mut hash, &value.to_bits().to_le_bytes());
            }
            mix(&mut hash, &(Arc::as_ptr(field) as usize).to_le_bytes());
            mix(&mut hash, &(field.columns() as u64).to_le_bytes());
            mix(&mut hash, &(field.rows() as u64).to_le_bytes());
            mix(&mut hash, &field.size().x.to_bits().to_le_bytes());
            mix(&mut hash, &field.size().y.to_bits().to_le_bytes());
            mix(&mut hash, &field.height_scale().to_bits().to_le_bytes());
            mix(
                &mut hash,
                &ring_resolution(terrain.settings.ring_grid_resolution).to_le_bytes(),
            );
            mix(
                &mut hash,
                &finite(terrain.settings.skirt_depth, 1.0)
                    .max(0.0)
                    .to_bits()
                    .to_le_bytes(),
            );
            mix(&mut hash, &(tiles.count as u64).to_le_bytes());
            for ring in &tiles.transforms[..tiles.count] {
                for value in ring {
                    mix(&mut hash, &value.to_bits().to_le_bytes());
                }
            }
            mix(&mut hash, &tiles.quadrants[..tiles.count]);
        }
        if !any {
            return nara_render_3d::ShadowStability::Inactive;
        }
        match union {
            Some(bounds) => nara_render_3d::ShadowStability::Stable {
                revision: hash,
                bounds,
            },
            None => nara_render_3d::ShadowStability::Dynamic,
        }
    }

    fn prepare_shadow_cascade(
        &mut self,
        cascade: &RenderFeature3dShadowCasterView<'_>,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let view = shadow_view(cascade);
        self.prepare_surface(&view, gpu, PipelineKey::depth(&view, true), board, false)
    }

    fn shadow_cascade(
        &mut self,
        _cascade: &RenderFeature3dShadowCasterView<'_>,
        pass: &mut wgpu::RenderPass<'_>,
        _board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.draw_surface(pass)
    }

    fn prepare_local_shadow(
        &mut self,
        tile: &RenderFeature3dShadowCasterView<'_, true>,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        if tile.tile_index() == 0 {
            self.clear_local_shadows();
        }
        let view = shadow_view(tile);
        self.prepare_local_shadow_tile(&view, gpu, PipelineKey::depth(&view, true), board)
    }

    fn local_shadow(
        &mut self,
        tile: &RenderFeature3dShadowCasterView<'_, true>,
        pass: &mut wgpu::RenderPass<'_>,
        _board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let Some(range) = self.local_shadow_tiles.get(tile.tile_index()).cloned() else {
            return Ok(());
        };
        if let Some(pipeline) = &self.local_shadow_pipeline
            && !range.is_empty()
        {
            pass.set_pipeline(pipeline);
            for draw in &self.local_shadow_draws[range] {
                pass.set_bind_group(0, &draw.bindings, &[draw.uniform_offset]);
                pass.set_index_buffer(draw.index.slice(..), wgpu::IndexFormat::Uint32);
                draw.ranges(|indices, levels| pass.draw_indexed(indices, 0, levels));
            }
        }
        Ok(())
    }

    fn prepare(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let view = board.attachments();
        self.prepare_surface(view, gpu, view.into(), board, true)
    }

    fn draw(
        &mut self,
        pass: &mut wgpu::RenderPass<'_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        if let Some(group) = board.attachments().scene_lighting_group {
            pass.set_bind_group(3, group, &[]);
        }
        self.draw_surface(pass)
    }

    fn clear_caches(&mut self) {
        self.clear_gpu_caches();
    }
}

impl TerrainFeature3d {
    fn draw_surface(&self, pass: &mut wgpu::RenderPass<'_>) -> Result<(), WgpuRenderError> {
        if let Some(pipeline) = &self.pipeline {
            pass.insert_debug_marker("world.terrain");
            pass.set_pipeline(pipeline);
            if let Some(lighting) = &self.lighting {
                pass.set_bind_group(1, lighting, &[]);
            }
            for draw in &self.draws {
                pass.set_bind_group(0, &draw.bindings, &[draw.uniform_offset]);
                pass.set_index_buffer(draw.index.slice(..), wgpu::IndexFormat::Uint32);
                draw.ranges(|indices, levels| pass.draw_indexed(indices, 0, levels));
            }
        }
        Ok(())
    }

    fn clear_gpu_caches(&mut self) {
        self.heightfield_buffers.clear();
        self.clear_draws();
        self.clear_local_shadows();
        self.gpu = None;
    }

    fn prepare_surface(
        &mut self,
        view: &RenderFeature3dView<'_>,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        key: PipelineKey,
        board: &nara_render_3d::ViewBlackboard<'_, '_>,
        shade: bool,
    ) -> Result<(), WgpuRenderError> {
        self.clear_draws();
        self.bytes.clear();
        let Some(mask) = self.extraction.view_layers.get(&view.view.id) else {
            return Ok(());
        };
        let frustum =
            SurfaceFrustum::relative(view.raster_relative_world_to_clip, view.raster_origin());
        let mut surfaces = self
            .extraction
            .surfaces
            .iter()
            .enumerate()
            .filter_map(|(index, surface)| {
                if !mask.sees(surface.entity, surface.component.settings.render_layers) {
                    return None;
                }
                let local_eye = surface.local_eye(view.raster_origin());
                if !local_eye.into_iter().all(f64::is_finite) {
                    return None;
                }
                let tiles = visible_tiles(surface, local_eye, frustum.as_ref())?;
                Some((index, surface, tiles))
            })
            .peekable();
        if surfaces.peek().is_none() {
            return Ok(());
        }
        let state = self
            .gpu
            .get_or_insert_with(|| TerrainGpu::new(gpu, self.submission));
        let (coverage, accumulation) = terrain_accumulation(board, mask.layers())?;
        let coverage_id = coverage.and_then(|field| field.texture.allocation_id);
        let coverage_view = coverage.map_or_else(
            || state.textures.fallback.clone(),
            |field| field.texture.target.view.clone(),
        );
        let settings = board
            .get::<SurfaceAccumulation3d>()
            .copied()
            .unwrap_or_default();
        let origin = gpu.frame_packet().world_origin_offset();
        let alignment = gpu.device().limits().min_uniform_buffer_offset_alignment as usize;
        let view_uniform = ViewUniform::new(
            view,
            view.view_proj,
            board.get::<nara_render_3d::ProjectedLightMask>().copied(),
        );
        for (index, surface, tiles) in surfaces {
            let (textures, texture_masks) = state
                .textures
                .views(gpu, shade.then_some(&self.textures[index]))?;
            let uniform = TerrainUniform::build(
                view,
                view_uniform,
                surface,
                &tiles,
                texture_masks,
                origin,
                accumulation,
                settings,
                self.overrides[index],
            );
            let offset = self.bytes.len().next_multiple_of(alignment);
            self.bytes.resize(offset, 0);
            self.bytes.extend_from_slice(bytemuck::bytes_of(&uniform));
            self.pending.push(PendingDraw {
                surface_index: index,
                uniform_offset: u32::try_from(offset)
                    .map_err(|_| WgpuRenderError::Capacity("terrain uniforms"))?,
                quadrants: tiles.quadrants,
                textures,
            });
        }
        let uniforms = state.upload_uniforms(gpu, &self.bytes)?;
        let scene_lighting = if shade {
            self.lighting = Some(state.lighting.prepare(gpu, view, board)?);
            Some(
                gpu.scene_lighting_layout()
                    .ok_or(WgpuRenderError::InvalidTarget(
                        "TerrainFeature3d requires the scene lighting layout",
                    ))?,
            )
        } else {
            None
        };
        self.pipeline = Some(state.pipeline.pipeline_with_scene_lighting(
            gpu.device(),
            TERRAIN_LABEL,
            key,
            scene_lighting,
        ));
        for draw in self.pending.drain(..) {
            let surface = &self.extraction.surfaces[draw.surface_index];
            let terrain = &surface.component;
            let grid = state.grid(
                gpu,
                ring_resolution(terrain.settings.ring_grid_resolution),
                terrain.settings.skirt_depth > 0.0,
            )?;
            let index_buffer = grid.indices.clone();
            let total_indices = grid.total_indices;
            let center_indices = grid.center_indices;
            let (heights, mut splats) = self.heightfield_buffers.get(gpu, &terrain.heightfield)?;
            if let Some(source) = &terrain.settings.material_splat {
                splats = state.material_splat(gpu, surface.entity, terrain, source)?;
            }
            let bindings = state.bind(
                gpu.device(),
                TerrainBindingKey {
                    uniforms: uniforms.clone(),
                    heights,
                    splats,
                    textures: draw.textures,
                    coverage: coverage_view.clone(),
                    coverage_id,
                },
            );
            self.draws.push(TerrainDraw {
                bindings,
                uniform_offset: draw.uniform_offset,
                index: index_buffer,
                total_indices,
                center_indices,
                quadrants: draw.quadrants,
            });
        }
        gpu.record_draw_calls(self.draws.iter().map(|draw| draw.ranges(|_, _| {})).sum());
        Ok(())
    }

    fn prepare_local_shadow_tile(
        &mut self,
        view: &RenderFeature3dView<'_>,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        key: PipelineKey,
        board: &nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let draw_start = self.local_shadow_draws.len();
        let Some(mask) = self.extraction.view_layers.get(&view.view.id) else {
            self.local_shadow_tiles.push(draw_start..draw_start);
            return Ok(());
        };
        let frustum =
            SurfaceFrustum::relative(view.raster_relative_world_to_clip, view.raster_origin());
        let mut surfaces = self
            .extraction
            .surfaces
            .iter()
            .enumerate()
            .filter_map(|(index, surface)| {
                if !mask.sees(surface.entity, surface.component.settings.render_layers) {
                    return None;
                }
                let local_eye = surface.local_eye(view.raster_origin());
                if !local_eye.into_iter().all(f64::is_finite) {
                    return None;
                }
                let tiles = visible_tiles(surface, local_eye, frustum.as_ref())?;
                Some((index, surface, tiles))
            })
            .peekable();
        if surfaces.peek().is_none() {
            self.local_shadow_tiles.push(draw_start..draw_start);
            return Ok(());
        }
        let state = self
            .gpu
            .get_or_insert_with(|| TerrainGpu::new(gpu, self.submission));
        let (coverage, accumulation) = terrain_accumulation(board, mask.layers())?;
        let coverage_id = coverage.and_then(|field| field.texture.allocation_id);
        let coverage_view = coverage.map_or_else(
            || state.textures.fallback.clone(),
            |field| field.texture.target.view.clone(),
        );
        let settings = board
            .get::<SurfaceAccumulation3d>()
            .copied()
            .unwrap_or_default();
        let origin = gpu.frame_packet().world_origin_offset();
        let alignment = gpu.device().limits().min_uniform_buffer_offset_alignment as usize;
        let view_uniform = ViewUniform::new(
            view,
            view.view_proj,
            board.get::<nara_render_3d::ProjectedLightMask>().copied(),
        );
        let append_from = self.local_shadow_bytes.len();
        self.pending.clear();
        for (index, surface, tiles) in surfaces {
            let (textures, texture_masks) = state.textures.views(gpu, None)?;
            let uniform = TerrainUniform::build(
                view,
                view_uniform,
                surface,
                &tiles,
                texture_masks,
                origin,
                accumulation,
                settings,
                self.overrides[index],
            );
            let offset = self.local_shadow_bytes.len().next_multiple_of(alignment);
            self.local_shadow_bytes.resize(offset, 0);
            self.local_shadow_bytes
                .extend_from_slice(bytemuck::bytes_of(&uniform));
            self.pending.push(PendingDraw {
                surface_index: index,
                uniform_offset: u32::try_from(offset)
                    .map_err(|_| WgpuRenderError::Capacity("terrain local shadow uniforms"))?,
                quadrants: tiles.quadrants,
                textures,
            });
        }
        let (uniforms, reallocated) =
            state.upload_local_shadow_uniforms(gpu, &self.local_shadow_bytes, append_from)?;
        if reallocated {
            for (draw, key) in self
                .local_shadow_draws
                .iter_mut()
                .zip(self.local_shadow_keys.iter_mut())
            {
                key.uniforms = uniforms.clone();
                draw.bindings = state.bind(gpu.device(), key.clone());
            }
        }
        self.local_shadow_pipeline =
            Some(state.pipeline.pipeline(gpu.device(), TERRAIN_LABEL, key));
        for draw in self.pending.drain(..) {
            let surface = &self.extraction.surfaces[draw.surface_index];
            let terrain = &surface.component;
            let grid = state.grid(
                gpu,
                ring_resolution(terrain.settings.ring_grid_resolution),
                terrain.settings.skirt_depth > 0.0,
            )?;
            let index_buffer = grid.indices.clone();
            let total_indices = grid.total_indices;
            let center_indices = grid.center_indices;
            let (heights, mut splats) = self.heightfield_buffers.get(gpu, &terrain.heightfield)?;
            if let Some(source) = &terrain.settings.material_splat {
                splats = state.material_splat(gpu, surface.entity, terrain, source)?;
            }
            let binding_key = TerrainBindingKey {
                uniforms: uniforms.clone(),
                heights,
                splats,
                textures: draw.textures,
                coverage: coverage_view.clone(),
                coverage_id,
            };
            let bindings = state.bind(gpu.device(), binding_key.clone());
            self.local_shadow_keys.push(binding_key);
            self.local_shadow_draws.push(TerrainDraw {
                bindings,
                uniform_offset: draw.uniform_offset,
                index: index_buffer,
                total_indices,
                center_indices,
                quadrants: draw.quadrants,
            });
        }
        let draw_end = self.local_shadow_draws.len();
        gpu.record_draw_calls(
            self.local_shadow_draws[draw_start..draw_end]
                .iter()
                .map(|draw| draw.ranges(|_, _| {}))
                .sum(),
        );
        self.local_shadow_tiles.push(draw_start..draw_end);
        Ok(())
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../tests/unit/surface_terrain_seam.rs"]
mod surface_terrain_seam;

fn terrain_bounds(surface: &crate::gpu::Surface<Arc<Terrain3d>>) -> Option<Aabb3d> {
    let terrain = &surface.component;
    let field = &terrain.heightfield;
    let half = field.size() * 0.5;
    let (low, high) = field.height_range();
    let snow = 0.04 / surface.world_from_local.matrix3.y_axis.length().max(0.0001);
    let skirt = finite(terrain.settings.skirt_depth, 1.0).max(0.0);
    Aabb3d::new(
        Vec3::new(-half.x, low - skirt, -half.y),
        Vec3::new(half.x, high + snow, half.y),
    )
}

struct VisibleTiles {
    count: usize,
    transforms: [[f32; 4]; MAX_RINGS],
    quadrants: [u8; MAX_RINGS],
}

fn visible_tiles(
    surface: &crate::gpu::Surface<Arc<Terrain3d>>,
    eye: [f64; 3],
    frustum: Option<&SurfaceFrustum>,
) -> Option<VisibleTiles> {
    let terrain = &surface.component;
    let field = &terrain.heightfield;
    let resolution = ring_resolution(terrain.settings.ring_grid_resolution);
    let count = effective_ring_count(field, resolution, terrain.settings.lod_rings);
    let transform = surface.world_from_local;
    let visible = |bounds| frustum.is_none_or(|f| f.intersects(bounds, transform, 0.01));
    let bounds = terrain_bounds(surface);
    if bounds.is_some_and(|bounds| !visible(bounds)) {
        return None;
    }
    let transforms = ring_transforms(field, eye, count);
    let mut quadrants = [0; MAX_RINGS];
    let last = Vec2::new((field.columns() - 1) as f32, (field.rows() - 1) as f32);
    let local = |p: Vec2| ((p / last).clamp(Vec2::ZERO, Vec2::ONE) - 0.5) * field.size();
    for level in 0..count {
        let [x, z, step, _] = transforms[level];
        let center = Vec2::new(x, z);
        let radius = resolution as f32 * 0.5 * step;
        // The inner edge moves toward the previous ring's anchor by at most half a step.
        let shift = if level == 0 { 0.0 } else { step * 0.5 };
        for q in 0..4 {
            let start = center
                - Vec2::new(
                    if q & 1 == 0 { radius } else { 0.0 },
                    if q & 2 == 0 { radius } else { 0.0 },
                );
            let lo = local(start);
            let hi = local(start + (radius + shift));
            let tile = bounds.and_then(|b| {
                Aabb3d::new(
                    Vec3::new(lo.x, b.min().y, lo.y),
                    Vec3::new(hi.x, b.max().y, hi.y),
                )
            });
            if tile.is_none_or(visible) {
                quadrants[level] |= 1 << q;
            }
        }
    }
    quadrants.iter().any(|&q| q != 0).then_some(VisibleTiles {
        count,
        transforms,
        quadrants,
    })
}

impl TerrainDraw {
    // Keep the common fully visible case at two calls. Equal adjacent ring masks
    // can share an instanced draw, including when only part of the ring is visible.
    fn ranges(&self, mut emit: impl FnMut(Range<u32>, Range<u32>)) -> usize {
        let mut calls = 0;
        let mut level = 0;
        while level < MAX_RINGS {
            let start = level;
            let mask = self.quadrants[start];
            level += 1;
            if start > 0 {
                while level < MAX_RINGS && self.quadrants[level] == mask {
                    level += 1;
                }
            }
            if mask == 0 {
                continue;
            }
            let mut draw = |indices| {
                calls += 1;
                emit(indices, start as u32..level as u32);
            };
            if mask == 15 {
                let first = if start == 0 { 0 } else { self.center_indices };
                draw(first..self.total_indices);
                continue;
            }
            let mut remaining = mask;
            while remaining != 0 {
                let first = remaining.trailing_zeros();
                let end = first + (remaining >> first).trailing_ones();
                remaining &= !((1 << end) - 1);
                if start == 0 {
                    let stride = self.center_indices / 4;
                    draw(first * stride..end * stride);
                }
                let stride = (self.total_indices - self.center_indices) / 4;
                draw(self.center_indices + first * stride..self.center_indices + end * stride);
            }
        }
        calls
    }
}

#[test]
fn terrain_tiles_use_the_pass_frustum_and_include_skirts() {
    use nara_core::{Affine3A, Vec2, camera::rh::proj::directx};
    let mut terrain =
        Terrain3d::new(crate::Heightfield3dAsset::flat(129, 129, Vec2::splat(128.0), 0.0).unwrap());
    terrain.settings.skirt_depth = 2.0;
    terrain.settings.ring_grid_resolution = 32;
    let origin = Vec3::new(50000.0, 0.0, 0.0);
    let surface = crate::gpu::Surface::new(
        Entity::PLACEHOLDER,
        Arc::new(terrain),
        Affine3A::from_translation(origin),
    )
    .unwrap();
    let tiles = |x, y, z| {
        let clip = directx::orthographic(x, x + 3.0, y, y + 0.2, z + 3.0, z);
        let frustum = SurfaceFrustum::relative(clip, origin).unwrap();
        visible_tiles(&surface, [0.0; 3], Some(&frustum))
    };
    assert!(tiles(80.0, 0.0, 1.0).is_none());
    let visible = tiles(5.0, -1.0, 4.0).unwrap();
    assert_eq!(visible.quadrants[0], 0b0010);
    let far = tiles(40.0, 0.02, 30.0).unwrap();
    assert_eq!(far.quadrants[0], 0);
    assert!(far.quadrants.iter().any(|&q| q != 0));
}
