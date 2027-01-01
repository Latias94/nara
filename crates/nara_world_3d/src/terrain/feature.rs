use nara_ecs::{DetectChanges, bevy_ecs::change_detection::Tick};
use std::{
    collections::{HashMap, HashSet},
    hash::{DefaultHasher, Hash, Hasher},
    num::NonZeroU64,
    ops::Range,
    sync::{Arc, Mutex, OnceLock, PoisonError},
};

use crate::shader::builtin::TERRAIN_3D;
use bytemuck::{Pod, Zeroable};
use nara_app::diagnostics::emit_diagnostic_to_tracing;
use nara_core::{Aabb3d, Diagnostic, DiagnosticSeverity, Mat3, Mat4, Vec2, Vec3};
use nara_ecs::{Entity, World, bevy_ecs::world::WorldId};
use nara_render_3d::{
    FeatureHook, FeatureTextureRead, RenderFeature3d, RenderFeature3dPrepare,
    RenderFeature3dShadowCasterView, RenderFeature3dView, ShadowStability, ViewBlackboard,
    WorldAccumulationFieldMetadata, WorldFieldShared,
};
use nara_render_core::{
    ExtractedView, RenderFramePacket, RenderPresentationStamp, RenderTarget, RenderViewId,
    gpu::{GpuAllocationId, SubmissionFieldTexture, WgpuRenderError, bind_group},
};
use nara_render_data::{Camera, CameraShading3d, RenderLayers};
use nara_render_data_3d::{RenderDebugView3d, TerrainMaterialSet3d, TerrainMaterialSplat3d};

use crate::{
    clipmap::{MAX_RINGS, RingIndices, effective_ring_count, ring_resolution, ring_transforms},
    gpu::{
        PipelineKey, SurfaceExtraction, SurfaceFrustum, SurfacePipeline, ViewUniform,
        WorldLighting, buffer_layout, finite, immutable_buffer, padded_mat3, rgb, sampler_entry,
        shadow_view, texture_entry, texture_layout, uniform_entry,
    },
    heightfield::SharedHeightfieldBuffers,
    surface_accumulation::SnowRevision,
};

use super::{
    Terrain3d, TerrainLayer3d,
    textures::{TerrainTextureCache, TerrainTextures},
};
use crate::{SurfaceAccumulation3d, SurfaceAccumulationOverrides3d};

mod apron;
mod clipmap;
mod prepare;
mod resources;
mod uniforms;
use uniforms::AccumulationUniform;

use clipmap::{TileCache, terrain_bounds, visible_tiles};

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../tests/unit/terrain_gpu.rs"]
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
    projection: [f32; 4],
    macro_phase: [f32; 4],
    cutout: [f32; 4],
    edge_steps: [f32; 4],
    edge_half: [f32; 4],
    edge_camera: [f32; 4],
    rings: [[f32; 4]; MAX_RINGS],
    layers: [LayerUniform; MAX_LAYERS],
    texture_masks: [[u32; 4]; MAX_LAYERS / 4],
    material_grid: [u32; 4],
    blend: [f32; 4],
    accumulation: PackedAccumulation,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct LayerUniform {
    color_roughness: [f32; 4],
    params: [f32; 4],
    receptivity_bias: [f32; 4],
    phase_cliff: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct PackedAccumulation {
    cascades: [[f32; 4]; 3],
    snow: [f32; 4],
    litter: [f32; 4],
    frost: [f32; 4],
    wet: [f32; 4],
    scales: [f32; 4],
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
    uniforms: Option<nara_render_core::gpu::ResidentBuffer>,
    local_shadow_uniforms: Option<nara_render_core::gpu::ResidentBuffer>,
    material_splats: HashMap<Entity, (Arc<Terrain3d>, Arc<crate::heightfield::IndexedSplat>)>,
    bindings: HashMap<TerrainBindingKey, TerrainBinding>,
    submission: Option<NonZeroU64>,
    frame: u64,
    demands: [crate::gpu::retention::BufferDemand; 2],
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct TerrainBindingKey {
    uniforms: wgpu::Buffer,
    heights: wgpu::Buffer,
    splats: wgpu::Buffer,
    textures: super::textures::TerrainArrays,
    coverage: wgpu::TextureView,
    coverage_id: Option<GpuAllocationId>,
}

struct TerrainBinding {
    group: wgpu::BindGroup,
    last_used: u64,
}

struct TerrainDraw {
    pipeline: wgpu::RenderPipeline,
    bindings: wgpu::BindGroup,
    uniform_offset: u32,
    index: wgpu::Buffer,
    total_indices: u32,
    center_indices: u32,
    quadrants: [u8; MAX_RINGS],
}

struct PendingDraw {
    pipeline: wgpu::RenderPipeline,
    samples: Arc<[f32]>,
    surface_index: usize,
    uniform_offset: u32,
    quadrants: [u8; MAX_RINGS],
    textures: super::textures::TerrainArrays,
}

fn normalized_terrain(source: &Terrain3d) -> Terrain3d {
    let mut terrain = source.clone();
    let settings = &mut terrain.settings;
    settings.skirt_depth = finite(settings.skirt_depth, 1.).max(0.);
    settings.slope_start = finite(settings.slope_start, 0.15).clamp(0., 1.);
    settings.slope_end = finite(settings.slope_end, 0.45).clamp(settings.slope_start, 1.);
    settings.height_blend_sharpness = finite(settings.height_blend_sharpness, 0.).clamp(0., 32.);
    terrain
}
#[test]
fn skirt_topology_and_revision_share_the_extracted_depth() {
    let mut terrain = Terrain3d::new(crate::Heightfield3dAsset::flat(3, 3, Vec2::ONE, 1.).unwrap());
    for (raw, expected) in [(f32::NAN, 1.), (f32::INFINITY, 1.), (-1., 0.), (0.5, 0.5)] {
        terrain.settings.skirt_depth = raw;
        let snapshot = normalized_terrain(&terrain);
        assert_eq!(snapshot.settings.skirt_depth, expected);
        assert_eq!(terrain.settings.skirt_depth.to_bits(), raw.to_bits());
    }
}
struct TerrainSnapshot {
    tick: Option<Tick>,
    terrain: Arc<Terrain3d>,
    snow_material: OnceLock<Option<u64>>,
}

#[derive(Default)]
struct TerrainView {
    shading: u32,
    target: Option<(RenderTarget, RenderTarget, RenderPresentationStamp)>,
    world_origin: [f64; 3],
    snow: Option<SnowRevision>,
    untracked_snow: bool,
    tiles: TileCache,
}

#[derive(Clone, Copy)]
struct TerrainOverrides {
    accumulation: SurfaceAccumulationOverrides3d,
    shading: u32,
}

/// Draws terrain into the opaque color and reverse-Z depth before translucency.
#[derive(Default)]
pub struct TerrainFeature3d {
    extraction: SurfaceExtraction<Terrain3d, Arc<Terrain3d>>,
    // Metadata publication and cascade planning both take &self.
    views: Mutex<HashMap<RenderViewId, TerrainView>>,
    snapshots: HashMap<Entity, TerrainSnapshot>,
    geometry: HashMap<Entity, apron::TileGeometry>,
    snapshot_world: Option<WorldId>,
    warned_splats: HashSet<Entity>,
    textures: Vec<TerrainTextures>,
    overrides: Vec<TerrainOverrides>,
    heightfield_buffers: SharedHeightfieldBuffers,
    gpu: Option<TerrainGpu>,
    submission: Option<NonZeroU64>,
    lighting: Option<wgpu::BindGroup>,
    bytes: Vec<u8>,
    pending: Vec<PendingDraw>,
    draws: Vec<TerrainDraw>,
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
        self.lighting = None;
    }

    fn clear_local_shadows(&mut self) {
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
            self.geometry.clear();
        }
        self.warned_splats
            .retain(|&entity| world.get::<Terrain3d>(entity).is_some());
        self.snapshots
            .retain(|&entity, _| world.get::<Terrain3d>(entity).is_some());
    }

    fn capture_terrain(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.clear_views();
        self.retain_snapshots(world);
        self.extraction.capture_with(world, frames, |entity, source| {
            // Direct World edits can share an open tick. Only compare settings while
            // sealing that snapshot. Scheduled frames reuse it by revision alone.
            let changed = source.last_changed();
            let revision = (changed != world.read_change_tick()).then_some(changed);
            if let Some(snapshot) = self.snapshots.get_mut(&entity)
                && Arc::ptr_eq(&snapshot.terrain.heightfield, &source.heightfield)
                && (snapshot.tick == Some(changed)
                    || (snapshot.tick.is_none() && snapshot.terrain.settings == source.settings))
            {
                snapshot.tick = revision;
                return Arc::clone(&snapshot.terrain);
            }
            let mut terrain = normalized_terrain(&source);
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
            self.snapshots.insert(entity, TerrainSnapshot {
                tick: revision,
                terrain: Arc::clone(&terrain),
                snow_material: OnceLock::new(),
            });
            terrain
        });
    }

    fn clear_views(&mut self) {
        self.views
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }
}

impl RenderFeature3d for TerrainFeature3d {
    fn name(&self) -> &'static str {
        "world.terrain"
    }

    fn begin_frame_extraction(&mut self, _: &World, _: &[&RenderFramePacket], _: bool) {
        self.clear_views();
    }

    fn finish_target(&mut self, frame: &RenderFramePacket, _: bool) {
        let views = self.views.get_mut().unwrap_or_else(PoisonError::into_inner);
        for view in frame.views() {
            views.remove(&view.id);
        }
    }

    fn retire_targets(&mut self, retired: &dyn Fn(RenderTarget, RenderPresentationStamp) -> bool) {
        self.views
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|_, view| {
                view.target.is_none_or(|(logical, temporal, stamp)| {
                    !retired(logical, stamp) && !retired(temporal, stamp)
                })
            });
    }

    fn finish_frame_extraction(&mut self, submitted: bool) {
        self.clear_views();
        self.lighting = None;
        if let Some(gpu) = &mut self.gpu {
            gpu.lighting.finish_frame();
            if gpu.submission.take().is_some() && submitted {
                gpu.frame += 1;
            }
            for (demand, buffer) in gpu
                .demands
                .iter_mut()
                .zip([&mut gpu.uniforms, &mut gpu.local_shadow_uniforms])
            {
                if demand.release(
                    submitted,
                    buffer.as_ref().map_or(0, |b| b.capacity_bytes()),
                    crate::GpuRetentionPolicy::TERRAIN,
                ) {
                    *buffer = None;
                    gpu.bindings.clear();
                }
            }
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
        let views = self.views.get_mut().unwrap_or_else(PoisonError::into_inner);
        for frame in frames {
            for view in frame.views() {
                if self.extraction.view_layers.contains_key(&view.id) {
                    let camera = world
                        .get::<Camera>(view.camera_entity)
                        .and_then(Camera::pbr)
                        .map_or(CameraShading3d::Lit, |camera| camera.shading);
                    let debug = world
                        .get::<RenderDebugView3d>(view.camera_entity)
                        .copied()
                        .unwrap_or_default();
                    views.insert(
                        view.id,
                        TerrainView {
                            shading: debug.shading_id(camera),
                            target: Some((
                                frame.target().logical_id(),
                                frame.temporal_target(),
                                frame.presentation_stamp(),
                            )),
                            world_origin: frame.world_origin_offset(),
                            ..Default::default()
                        },
                    );
                }
            }
        }
        self.submission = frames
            .first()
            .and_then(|frame| frame.presentation_stamp().submission_id);

        apron::refresh(
            world,
            &mut self.geometry,
            &self.extraction.surfaces,
            frames.first().map_or([0.; 3], |f| f.world_origin_offset()),
        );
        self.textures.clear();
        self.textures.extend(
            self.extraction.surfaces.iter().map(|surface| {
                TerrainTextures::capture(world, surface.component.material_layers())
            }),
        );
        self.overrides.clear();
        self.overrides
            .extend(self.extraction.surfaces.iter().map(|surface| {
                TerrainOverrides {
                    accumulation: world
                        .get::<SurfaceAccumulationOverrides3d>(surface.entity)
                        .copied()
                        .unwrap_or_default(),
                    shading: CameraShading3d::Lit as u32,
                }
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

    fn publish_view_metadata(
        &self,
        view: &ExtractedView,
        metadata: &mut nara_render_3d::ViewMetadata,
    ) {
        let mut views = self.views.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(state) = views.get_mut(&view.id) {
            state.snow = metadata.get::<SnowRevision>().cloned();
            // A custom field producer may supply coverage without a revision.
            state.untracked_snow =
                state.snow.is_none() && metadata.get::<WorldAccumulationFieldMetadata>().is_some();
        }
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
        for surface in self.extraction.surfaces.iter().filter(|surface| {
            surface.component.settings.cast_shadows
                && mask.sees(surface.entity, surface.component.settings.render_layers)
        }) {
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

    fn shadow_stability(&self, cascade: &RenderFeature3dShadowCasterView<'_>) -> ShadowStability {
        let view = shadow_view(cascade);
        self.cascade_stability(
            view.view.id,
            view.raster_origin(),
            view.raster_relative_world_to_clip,
        )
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
        for draw in &self.local_shadow_draws[range] {
            draw.record(pass);
        }
        Ok(())
    }

    fn prepare(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let view = board.attachments();
        let shading = self
            .views
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&view.view.id)
            .map_or(0, |state| state.shading);
        // All surfaces in a color pass use the same camera. Only switch on a mode change.
        if self
            .overrides
            .first()
            .is_some_and(|item| item.shading != shading)
        {
            for item in &mut self.overrides {
                item.shading = shading;
            }
        }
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

impl TerrainSnapshot {
    // terrain.wesl::displaced_height uses palette weights but no color textures.
    // Hash the packed splat at most once per immutable snapshot, only under snow.
    fn snow_material(&self) -> Option<u64> {
        *self.snow_material.get_or_init(|| {
            let terrain = &self.terrain;
            let settings = &terrain.settings;
            let mut hash = DefaultHasher::new();
            let layers = terrain.material_layers();
            // An empty palette uses the default layer, which receives snow.
            if !layers.is_empty()
                && layers
                    .iter()
                    .all(|layer| finite(layer.snow_receptivity, 1.0) <= 0.0)
            {
                return None;
            }
            layers.len().hash(&mut hash);
            for layer in layers {
                layer.snow_receptivity.to_bits().hash(&mut hash);
                if settings.height_blend_sharpness > 0.0 {
                    layer.height_blend_bias.to_bits().hash(&mut hash);
                }
            }
            settings.height_blend_sharpness.to_bits().hash(&mut hash);
            settings.slope_layer.hash(&mut hash);
            if settings.slope_layer.is_some() {
                settings.slope_start.to_bits().hash(&mut hash);
                settings.slope_end.to_bits().hash(&mut hash);
            }
            if let Some(splat) = &settings.material_splat {
                splat.columns.hash(&mut hash);
                splat.rows.hash(&mut hash);
                splat.texels.0.hash(&mut hash);
            } else {
                terrain.heightfield.generation().hash(&mut hash);
            }
            Some(hash.finish())
        })
    }
}

impl TerrainFeature3d {
    fn cascade_stability(&self, id: RenderViewId, origin: Vec3, clip: Mat4) -> ShadowStability {
        let Some(mask) = self.extraction.view_layers.get(&id) else {
            return ShadowStability::Inactive;
        };
        let mut views = self.views.lock().unwrap_or_else(PoisonError::into_inner);
        let view = views.entry(id).or_default();
        let visible = view
            .tiles
            .get(&self.extraction.surfaces, mask, origin, clip);
        let snow = view.snow.as_ref().map_or(0, SnowRevision::get);
        let mut union: Option<Aabb3d> = None;
        let mut hash = DefaultHasher::new();
        for (index, tiles) in visible {
            let surface = &self.extraction.surfaces[*index];
            let settings = &surface.component.settings;
            if !settings.cast_shadows {
                continue;
            }
            settings.cast_shadows.hash(&mut hash);
            let geometry = &self.geometry[&surface.entity];
            geometry.revision.hash(&mut hash);
            settings
                .vista_cutout_rect
                .map(|rect| [rect.min_x, rect.min_z, rect.max_x, rect.max_z].map(f64::to_bits))
                .hash(&mut hash);
            if settings.vista_cutout_rect.is_some() {
                geometry.anchor.map(f64::to_bits).hash(&mut hash);
            }
            let Some(bounds) = terrain_bounds(surface)
                .and_then(|bounds| bounds.transformed(surface.world_from_local))
            else {
                return ShadowStability::Dynamic;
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
            surface.entity.hash(&mut hash);
            surface
                .world_from_local
                .to_cols_array()
                .map(f32::to_bits)
                .hash(&mut hash);
            terrain.heightfield.id().hash(&mut hash);
            ring_resolution(terrain.settings.ring_grid_resolution).hash(&mut hash);
            terrain.settings.skirt_depth.to_bits().hash(&mut hash);
            tiles.quadrants[..tiles.count].hash(&mut hash);
            for ring in &tiles.transforms[..tiles.count] {
                ring.map(f32::to_bits).hash(&mut hash);
            }
            let scale =
                finite(self.overrides[*index].accumulation.snow_scale, 1.0).clamp(0.0, 16.0);
            if (snow != 0 || view.untracked_snow)
                && scale > 0.0
                && let Some(material) = self.snapshots[&surface.entity].snow_material()
            {
                if view.untracked_snow {
                    return ShadowStability::Dynamic;
                }
                snow.hash(&mut hash);
                scale.to_bits().hash(&mut hash);
                crate::coordinates::WorldCoordResolver::new(
                    view.world_origin,
                    surface.origin_exempt,
                )
                .offset
                .map(f64::to_bits)
                .hash(&mut hash);
                material.hash(&mut hash);
            }
        }
        match union {
            Some(bounds) => ShadowStability::Stable {
                revision: hash.finish(),
                bounds,
            },
            None => ShadowStability::Inactive,
        }
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../tests/unit/surface_terrain_seam.rs"]
mod surface_terrain_seam;

struct VisibleTiles {
    count: usize,
    transforms: [[f32; 4]; MAX_RINGS],
    quadrants: [u8; MAX_RINGS],
}

#[test]
fn cascade_revision_tracks_snow_displacement_and_terrain_geometry() {
    use nara_core::ViewMapping3d;
    use nara_scene::spatial::{GlobalTransform, InheritedVisibility};

    let mut world = World::new();
    let entity = world
        .spawn((
            Terrain3d::new(crate::Heightfield3dAsset::flat(5, 5, Vec2::splat(4.0), 0.0).unwrap()),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ))
        .id();
    let camera = world.spawn_empty().id();
    let frame = crate::gpu::test_frame(
        &world,
        [(camera, ViewMapping3d::new(Mat4::IDENTITY).unwrap())],
    );
    let view = &frame.views()[0];
    let mut feature = TerrainFeature3d::default();
    let mut metadata = nara_render_3d::ViewMetadata::default();
    let revision = |feature: &TerrainFeature3d| {
        let ShadowStability::Stable { revision, .. } =
            feature.cascade_stability(view.id, Vec3::ZERO, Mat4::IDENTITY)
        else {
            panic!("expected stable terrain");
        };
        revision
    };
    feature.extract(&world, &[&frame]);
    let bare = revision(&feature);
    let snow = SnowRevision::default();
    metadata.insert(snow.clone());
    feature.publish_view_metadata(view, &mut metadata);
    assert_eq!(bare, revision(&feature));
    snow.set(1);
    let covered = revision(&feature);
    assert_ne!(bare, covered);
    feature.extract(&world, &[&frame]);
    feature.publish_view_metadata(view, &mut metadata);
    assert_eq!(covered, revision(&feature));
    snow.set(2);
    assert_ne!(covered, revision(&feature));
    snow.set(1);
    world.get_mut::<Terrain3d>(entity).unwrap().settings.layers[0].snow_receptivity = 0.5;
    feature.extract(&world, &[&frame]);
    feature.publish_view_metadata(view, &mut metadata);
    assert_ne!(covered, revision(&feature));
    world
        .entity_mut(entity)
        .insert(SurfaceAccumulationOverrides3d {
            snow_scale: 0.0,
            ..Default::default()
        });
    feature.extract(&world, &[&frame]);
    feature.publish_view_metadata(view, &mut metadata);
    assert_eq!(bare, revision(&feature));
    world
        .get_mut::<Terrain3d>(entity)
        .unwrap()
        .settings
        .skirt_depth += 0.5;
    feature.extract(&world, &[&frame]);
    feature.publish_view_metadata(view, &mut metadata);
    assert_ne!(bare, revision(&feature));
    let solid = revision(&feature);
    world
        .get_mut::<Terrain3d>(entity)
        .unwrap()
        .settings
        .vista_cutout_rect = Some(nara_render_data_3d::WorldRectXz3d {
        min_x: -0.5,
        min_z: -0.5,
        max_x: 0.5,
        max_z: 0.5,
    });
    feature.extract(&world, &[&frame]);
    assert_ne!(solid, revision(&feature));
    world
        .get_mut::<Terrain3d>(entity)
        .unwrap()
        .settings
        .cast_shadows = false;
    feature.extract(&world, &[&frame]);
    assert_eq!(
        feature.cascade_stability(view.id, Vec3::ZERO, Mat4::IDENTITY),
        ShadowStability::Inactive
    );
    feature.shadow_caster_bounds(view, &mut |_| panic!("disabled caster"));
}

#[test]
fn retire_targets_preserves_unrelated_active_views() {
    use nara_asset::Handle;
    use nara_core::{Extent2d, ViewMapping3d};
    use nara_render_core::{
        ExtractedView, ExtractedViews, RenderFrameBuilder, RenderFrameSourceGeneration,
        RenderImage2d, RenderImagePacket, ViewLoadOp, ViewportRect,
    };
    use nara_scene::spatial::{GlobalTransform, InheritedVisibility};

    let mut world = World::new();
    world.spawn((
        Terrain3d::new(crate::Heightfield3dAsset::flat(5, 5, Vec2::splat(4.0), 0.0).unwrap()),
        GlobalTransform::IDENTITY,
        InheritedVisibility::VISIBLE,
    ));
    let cam_a = world.spawn_empty().id();
    let cam_b = world.spawn_empty().id();
    let extent = Extent2d::new(16, 16).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let img_a: Handle<RenderImage2d> = RenderImage2d::allocate_handle().unwrap();
    let img_b: Handle<RenderImage2d> = RenderImage2d::allocate_handle().unwrap();
    let view_a = RenderViewId::try_acquire().unwrap();
    let view_b = RenderViewId::try_acquire().unwrap();
    let mut views = ExtractedViews::default();
    for (id, camera_entity, image) in [(view_a, cam_a, img_a), (view_b, cam_b, img_b)] {
        views.push(ExtractedView {
            view_layers: Default::default(),
            id,
            camera_entity,
            target: RenderTarget::Image(image),
            order: 0,
            viewport,
            mapping: ViewMapping3d::new(Mat4::IDENTITY).unwrap().into(),
            load: ViewLoadOp::Clear(nara_core::Color::BLACK),
        });
    }
    let mut builder = RenderFrameBuilder::new(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
    );
    builder.add_image(RenderImagePacket::new(img_a, extent).unwrap());
    builder.add_image(RenderImagePacket::new(img_b, extent).unwrap());
    let batch = builder.build().unwrap();
    let packets: Vec<&RenderFramePacket> = batch.packets().iter().collect();

    let mut feature = TerrainFeature3d::default();
    feature.extract(&world, &packets);
    assert_eq!(feature.views.get_mut().unwrap().len(), 2);

    let retired_target = RenderTarget::Image(img_a);
    feature.retire_targets(&|target, _| target == retired_target);
    let remaining = feature.views.get_mut().unwrap();
    assert!(!remaining.contains_key(&view_a));
    assert!(remaining.contains_key(&view_b));
}
