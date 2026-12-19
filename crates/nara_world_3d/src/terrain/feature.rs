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

mod clipmap;
mod prepare;
mod resources;
mod uniforms;

use clipmap::{terrain_bounds, visible_tiles};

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

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct LayerUniform {
    color_roughness: [f32; 4],
    params: [f32; 4],
    receptivity_bias: [f32; 4],
    projection: [f32; 4],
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

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../tests/unit/surface_terrain_seam.rs"]
mod surface_terrain_seam;

struct VisibleTiles {
    count: usize,
    transforms: [[f32; 4]; MAX_RINGS],
    quadrants: [u8; MAX_RINGS],
}
