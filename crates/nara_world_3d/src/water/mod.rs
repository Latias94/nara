mod foam;
mod gpu;
mod ocean;
mod reflection;
mod river;
mod surface;
use crate::hydrology::{ExclusionQuery, Exclusions, MAX_WATER_EXCLUSIONS, exclusion_distance_sq};
use nara_render_data_3d::WorldBudgetCount3d;
pub use surface::{
    WaterSurfaceError, WaterSurfaceHook, WaterSurfaceHookError, WaterSurfaceParams3d,
};
#[cfg(test)]
mod sampling_tests;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use bytemuck::{Pod, Zeroable};
use nara_app::VirtualTime;
use nara_asset::Handle;
use nara_core::{Aabb3d, Affine3A, Mat3, Mat4, Vec2, Vec3};
use nara_ecs::{
    Entity, World,
    bevy_ecs::{query::QueryState, world::WorldId},
};
use nara_render_3d::{
    EffectPsoContext3d, EffectPsoOwnerId, EffectPsoPassKind, EffectPsoRecipeKey3d, EffectPsoView3d,
    PsoPrewarmOutcome, RenderFeature3d, RenderFeature3dPrepare, RenderFeature3dView,
    WorldFieldShared, WorldHydrologyFieldMetadata,
};
use nara_render_core::{
    ExtractedView, RenderFramePacket, RenderImage2d, RenderPresentationStamp, RenderTarget,
    gpu::{GpuAllocationId, WgpuRenderError},
};
use nara_render_data_3d::world3d::{Gerstner, ocean_time, wave_speed};
use nara_scene::WorldOriginOffset3d;
use nara_scene::spatial::wind3d::EnvironmentSnapshot3d;

use crate::gpu::{Surface, SurfaceFrustum};
use crate::gpu::{SurfaceExtraction, finite, padded_mat3, rgb};
use crate::interactors::{
    WorldInteractorSample, WorldInteractorSelection, select_layered_interactors,
    world_interactor_samples,
};

use self::{
    foam::{
        FoamPose, FoamPosePath, FoamUniform, WAKE_MARGIN, foam_region, relative_region,
        wake_affects_surface,
    },
    gpu::{GridKey, WaterBindingKey, WaterGpu, WaterUploadLayout},
    reflection::{CachedReflectionOutput, PlanarReflection, ReflectionHistoryCache},
};

pub use crate::water_presets::{WaterPreset3d, WaterSurfaceSample3d, WaterSurfaceSampler3d};
use crate::{OceanSpectrumConfig, River3d, Water3d, WaterPhase3d};
pub(crate) use reflection::install_planar_reflection_extraction;
pub use reflection::{
    AlwaysRenderPlanarReflection, PlanarReflectionEnvironmentOverrides, PlanarReflectionError,
    PlanarReflectionGuard, PlanarReflectionRefreshPolicy, PlanarReflectionView3d,
    WaterPlanarReflection, WaterPlanarReflectionRig3d, WaterPlanarReflections,
    plan_planar_reflection_view,
};

const CLIPMAP_RINGS: u32 = 10;
const CLIPMAP_DIAMETER: f32 = 16.0;

mod extraction;
mod prepare;
mod pso;
mod uniform;
#[cfg(test)]
use extraction::water_elapsed_from_time;
use extraction::{wake_count, water_visible};
#[cfg(test)]
use prepare::periodic_phase;
use uniform::{PixelWater, WaterUniform};
#[cfg(test)]
mod culling_tests;
struct WaterDraw {
    pipeline: wgpu::RenderPipeline,
    reactive: Option<wgpu::RenderPipeline>,
    entity: Entity,
    foam: wgpu::TextureView,
    foam_layer: Option<u32>,
    bindings: wgpu::BindGroup,
    index: wgpu::Buffer,
    vertices: Option<wgpu::Buffer>,
    count: u32,
    ring_start: u32,
    ring_count: u32,
    offsets: [u32; 2],
}

impl WaterDraw {
    fn record(
        &self,
        pass: &mut wgpu::RenderPass<'_>,
        grid_defaults: &wgpu::Buffer,
        pipeline: &wgpu::RenderPipeline,
    ) {
        pass.set_pipeline(pipeline);
        pass.set_vertex_buffer(0, self.vertices.as_ref().unwrap_or(grid_defaults).slice(..));
        pass.set_bind_group(0, &self.bindings, &self.offsets);
        pass.set_index_buffer(self.index.slice(..), wgpu::IndexFormat::Uint32);
        pass.draw_indexed(0..self.count, 0, 0..1);
        if self.ring_count > 1 {
            pass.draw_indexed(self.ring_start..self.count, 0, 1..self.ring_count);
        }
    }
}

struct PendingWater {
    entity: Entity,
    is_river: bool,
    grid: GridKey,
    uniform: WaterUniform,
    foam: FoamUniform,
    wake_lifetime: f32,
    anchor: [f64; 2],
    absolute_foam_region: [f64; 4],
    foam_pose: FoamPose,
    wakes: WorldInteractorSelection,
    reflection: Option<(wgpu::TextureView, GpuAllocationId)>,
    spectrum: Option<OceanSpectrumConfig>,
    time: f32,
}

struct StagedReflection {
    target: (RenderTarget, RenderPresentationStamp),
    image: Handle<RenderImage2d>,
    output: CachedReflectionOutput,
}

/// Composites water with the opaque scene's color and single-sample reverse-Z depth snapshots.
#[derive(Default)]
pub struct WaterFeature3d {
    compute_unavailable: bool,
    fft_unavailable: bool,
    previous_budget: crate::gpu::retention::EpochBudget,
    recipe_hooks: Mutex<HashMap<u64, surface::Shader>>,
    backend: Option<wgpu::Backend>,
    extraction: SurfaceExtraction<Water3d>,
    surfaces: Vec<ExtractedWater>,
    foam_pose_path: FoamPosePath,
    foam_poses: Vec<FoamPose>,
    visible: HashMap<nara_render_core::RenderViewId, VisibleWater>,
    reflections: HashMap<Entity, (Handle<RenderImage2d>, PlanarReflection)>,
    reflection_history: Option<Arc<Mutex<ReflectionHistoryCache>>>,
    elapsed: f64,
    phase: WaterPhase3d,
    river_query: Option<QueryState<(Entity, &'static River3d)>>,
    rivers: HashMap<Entity, river::RiverRibbon>,
    environment: EnvironmentSnapshot3d,
    interactors: Vec<WorldInteractorSample>,
    world_id: Option<WorldId>,
    exclusion_query: Option<QueryState<ExclusionQuery<'static>>>,
    exclusions: Exclusions,
    exclusion_scratch: Vec<(f64, Entity, usize)>,
    exclusion_stats: WorldBudgetCount3d,
    hooks: HashMap<Entity, (surface::Shader, WaterSurfaceParams3d)>,
    bytes: Vec<u8>,
    device: WaterDeviceState,
}

#[derive(Default)]
struct WaterDeviceState {
    prepared: Option<gpu::WaterPipelineCache>,
    staged_reflections: Vec<StagedReflection>,
    gpu: Option<WaterGpu>,
    lighting: Option<wgpu::BindGroup>,
    pending: Vec<PendingWater>,
    draws: Vec<WaterDraw>,
    replay: Option<(nara_render_core::RenderViewId, wgpu::BindGroup)>,
}

struct ExtractedWater {
    surface: Surface<Water3d>,
    is_river: bool,
}

struct VisibleWater {
    surfaces: Vec<usize>,
    foam_layers: u32,
}

const OWNER: EffectPsoOwnerId = EffectPsoOwnerId("nara.world.water");
const FOAM: u64 = 0;
const FFT_START: u64 = 1;

impl WaterFeature3d {
    fn reset_device_state(&mut self) {
        for river in self.rivers.values_mut() {
            river.clear_gpu();
        }
        if let Some(gpu) = self.device.gpu.take() {
            self.previous_budget.park(gpu.epoch, gpu.ocean_budget);
        }
        self.device = WaterDeviceState::default();
        self.reflections
            .retain(|_, (_, reflection)| !reflection.retains_published_output());
        if let Some(history) = &self.reflection_history {
            let retired = std::mem::take(&mut *crate::gpu::cache_lock(history));
            drop(retired);
        }
    }

    /// Current prepared FFT displacement and normal/Jacobian views for an entity.
    /// Layers are ordered swell, mid waves, capillary. XYZ is water-local displacement or
    /// an upward local normal. Alpha is instantaneous whitecap coverage or the Jacobian.
    pub fn ocean_maps(&self, entity: Entity) -> Option<(&wgpu::TextureView, &wgpu::TextureView)> {
        let maps = self.device.gpu.as_ref()?.oceans.get(&entity)?;
        maps.has_recorded_update()
            .then_some((&maps.displacement, &maps.normal))
    }

    /// Submitted vs applied water exclusion volumes across surfaces prepared in the latest frame.
    #[must_use]
    pub const fn exclusion_stats(&self) -> WorldBudgetCount3d {
        self.exclusion_stats
    }

    /// Foam history prepared for the active view, when admitted for this surface.
    /// Use during `prepare` or `record` to encode a copy into the same submission.
    /// Red is crest history and green is wake history.
    pub fn foam_history(&self, entity: Entity) -> Option<(&wgpu::TextureView, u32)> {
        self.device
            .draws
            .iter()
            .find(|draw| draw.entity == entity)
            .and_then(|draw| Some((&draw.foam, draw.foam_layer?)))
    }
}

impl RenderFeature3d for WaterFeature3d {
    fn collect_pso_recipes(&self, view: &EffectPsoView3d, out: &mut Vec<EffectPsoRecipeKey3d>) {
        self.collect_recipes(view, out)
    }
    fn prewarm_pso(
        &mut self,
        ctx: &EffectPsoContext3d<'_>,
        key: &EffectPsoRecipeKey3d,
    ) -> PsoPrewarmOutcome {
        self.prewarm_pipeline(ctx, key)
    }
    fn pso_shader_fingerprint(&self) -> [u8; 32] {
        use crate::shader::builtin::{FFT_OCEAN_3D, WATER_3D, WATER_CUSTOM};
        OWNER.shader_fingerprint(&[WATER_3D(), WATER_CUSTOM(), FFT_OCEAN_3D()])
    }

    fn prepare_device(
        &mut self,
        capabilities: nara_render_core::gpu::GpuCapabilitiesSummary,
        backend: wgpu::Backend,
    ) {
        self.compute_unavailable = !capabilities.supports_compute_storage_textures();
        self.fft_unavailable = !capabilities.supports_compute_storage_textures_count(2);
        self.backend = Some(backend);
    }

    fn descriptor(&self) -> nara_render_3d::FeatureDescriptor {
        nara_render_3d::FeatureDescriptor {
            flags: nara_render_3d::FeatureFlags::WRITE_REACTIVE_MASK
                | nara_render_3d::FeatureFlags::SCENE_COLOR
                | nara_render_3d::FeatureFlags::OPAQUE_DEPTH
                | nara_render_3d::FeatureFlags::SCENE_LIGHTING
                | nara_render_3d::FeatureFlags::SHADOW_CASCADES,
            shared_reads: &[
                nara_render_3d::FeatureTextureRead {
                    key: crate::CLOUD_LIGHT_MASK,
                    hook: nara_render_3d::FeatureHook::Prepare,
                    optional: true,
                },
                nara_render_3d::FeatureTextureRead {
                    key: WorldFieldShared::HYDROLOGY,
                    hook: nara_render_3d::FeatureHook::Prepare,
                    optional: true,
                },
            ],
            ..nara_render_3d::FeatureDescriptor::new(
                nara_render_3d::RenderFeature3dStage::BeforeTransparent,
            )
        }
    }

    fn is_active_for_view(&self, view: &ExtractedView) -> bool {
        self.visible.contains_key(&view.id)
    }

    fn declare_history(
        &self,
        view: &ExtractedView,
        graph: &mut nara_render_core::gpu::ViewGraph<'_>,
    ) {
        if let Some(water) = self.visible.get(&view.id)
            && water.foam_layers != 0
        {
            graph.history_textures(
                [(
                    foam::FOAM_LABEL,
                    gpu::foam_descriptor(water.foam_layers, self.backend),
                )],
                true,
            );
        }
    }

    fn finish_target(&mut self, frame: &RenderFramePacket, submitted: bool) {
        if let Some(gpu) = &mut self.device.gpu {
            gpu.finish_target(frame, submitted);
        }
        let target = (frame.target().logical_id(), frame.presentation_stamp());
        let mut index = 0;
        while index < self.device.staged_reflections.len() {
            if self.device.staged_reflections[index].target == target {
                let staged = self.device.staged_reflections.swap_remove(index);
                if submitted && let Some(history) = &self.reflection_history {
                    ReflectionHistoryCache::store_gpu(history, staged.image, staged.output);
                }
            } else {
                index += 1;
            }
        }
    }

    fn finish_frame_extraction(&mut self, submitted: bool) {
        self.device.draws.clear();
        self.device.replay = None;
        self.device.lighting = None;
        if !submitted {
            self.device.staged_reflections.clear();
        }
        if let Some(gpu) = &mut self.device.gpu {
            gpu.finish_frame(submitted);
        }
    }

    fn inspect_demand(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.inspect_surfaces(world, frames)
    }
    fn extract(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.inspect_demand(world, frames);
        self.extract_inspected(world, frames);
    }
    fn extract_inspected(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.capture_surfaces(world, frames)
    }
    fn prepare(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.prepare_water(gpu, board)
    }
    fn draw(
        &mut self,
        pass: &mut wgpu::RenderPass<'_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let view = board.attachments();
        if !self.device.draws.is_empty() {
            pass.insert_debug_marker("world.water.draw");
            let grid_defaults = &self
                .device
                .gpu
                .as_ref()
                .expect("prepared water GPU state")
                .grid_vertex_defaults;
            let scene_lighting =
                view.scene_lighting_group
                    .ok_or(WgpuRenderError::InvalidTarget(
                        "Water3d requires scene lighting bindings",
                    ))?;
            self.device.replay = Some((view.view.id, scene_lighting.clone()));
            pass.set_bind_group(3, scene_lighting, &[]);
            if let Some(lighting) = &self.device.lighting {
                pass.set_bind_group(1, lighting, &[]);
            }
            for draw in &self.device.draws {
                draw.record(pass, grid_defaults, &draw.pipeline);
            }
        }
        Ok(())
    }

    fn prepare_surface_output(
        &mut self,
        output: nara_render_3d::FeatureSurfaceOutputs,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        view: &RenderFeature3dView<'_>,
    ) -> Result<(), WgpuRenderError> {
        if output != nara_render_3d::FeatureSurfaceOutputs::ReactiveMask
            || self
                .device
                .replay
                .as_ref()
                .is_none_or(|(id, _)| *id != view.view.id)
        {
            return Ok(());
        }
        let Some(state) = &mut self.device.gpu else {
            return Ok(());
        };
        let target = crate::gpu::PipelineKey::from(view);
        let formats = EffectPsoView3d {
            color_format: view.color_format,
            depth_format: Some(view.depth_format),
            sample_count: view.sample_count,
        };
        let mut count = 0;
        for draw in &mut self.device.draws {
            let river = draw.vertices.is_some();
            if !state.cache.resident(target, river, true, None) {
                gpu::admit_surface(gpu.gpu_context().into(), Some(target), river)?;
            }
            draw.reactive = Some(
                state
                    .cache
                    .pipeline(gpu.device(), formats, river, true, None),
            );
            count += 1 + usize::from(draw.ring_count > 1);
        }
        gpu.record_draw_calls(count);
        Ok(())
    }

    fn draw_surface_output(
        &mut self,
        output: nara_render_3d::FeatureSurfaceOutputs,
        pass: &mut wgpu::RenderPass<'_>,
        view: &RenderFeature3dView<'_>,
    ) -> Result<(), WgpuRenderError> {
        if output == nara_render_3d::FeatureSurfaceOutputs::ReactiveMask
            && let Some((id, scene)) = &self.device.replay
            && *id == view.view.id
            && let Some(state) = &self.device.gpu
            && let Some(lighting) = &self.device.lighting
        {
            pass.set_bind_group(3, scene, &[]);
            pass.set_bind_group(1, lighting, &[]);
            for draw in &self.device.draws {
                if let Some(pipeline) = &draw.reactive {
                    draw.record(pass, &state.grid_vertex_defaults, pipeline);
                }
            }
        }
        Ok(())
    }

    fn clear_caches(&mut self) {
        self.reset_device_state();
    }
}
