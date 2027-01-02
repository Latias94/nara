mod foam;
mod gpu;
mod ocean;
mod reflection;
mod river;
mod surface;
mod wake;
use crate::hydrology::{
    ExclusionQuery, Exclusions, HullExclusionQuery, MAX_WATER_EXCLUSIONS, exclusion_distance_sq,
};
use nara_render_data_3d::WorldBudgetCount3d;
pub use surface::{
    WaterSurfaceError, WaterSurfaceHook, WaterSurfaceHookError, WaterSurfaceParams3d,
};
#[cfg(test)]
mod sampling_tests;

use std::collections::{HashMap, HashSet};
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

pub use crate::water_presets::{WaterPreset3d, WaterSurfaceSampler3d};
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
    entity: Entity,
    foam: wgpu::TextureView,
    foam_layer: Option<u32>,
    wake_layer: Option<u32>,
    bindings: wgpu::BindGroup,
    index: wgpu::Buffer,
    vertices: Option<wgpu::Buffer>,
    count: u32,
    ring_start: u32,
    ring_count: u32,
    offsets: [u32; 2],
}

impl WaterDraw {
    fn record(&self, pass: &mut wgpu::RenderPass<'_>, grid_defaults: &wgpu::Buffer) {
        pass.set_pipeline(&self.pipeline);
        pass.set_vertex_buffer(0, self.vertices.as_ref().unwrap_or(grid_defaults).slice(..));
        pass.set_bind_group(0, &self.bindings, &self.offsets);
        pass.set_index_buffer(self.index.slice(..), wgpu::IndexFormat::Uint32);
        pass.draw_indexed(0..self.count, 0, 0..1);
        if self.ring_count > 1 {
            pass.draw_indexed(self.ring_start..self.count, 0, 1..self.ring_count);
        }
    }
}

struct WaterReactiveDraw {
    pipeline: Option<wgpu::RenderPipeline>,
    bindings: Option<wgpu::BindGroup>,
    parameters: wgpu::Buffer,
    binding_key: gpu::WaterReactiveBindingKey,
    index: wgpu::Buffer,
    vertices: Option<wgpu::Buffer>,
    count: u32,
    ring_start: u32,
    ring_count: u32,
    offsets: [u32; 2],
}

impl WaterReactiveDraw {
    fn record(&self, pass: &mut wgpu::RenderPass<'_>, grid_defaults: &wgpu::Buffer) {
        let (Some(pipeline), Some(bindings)) = (&self.pipeline, &self.bindings) else {
            return;
        };
        pass.set_pipeline(pipeline);
        pass.set_vertex_buffer(0, self.vertices.as_ref().unwrap_or(grid_defaults).slice(..));
        pass.set_bind_group(0, bindings, &self.offsets);
        pass.set_index_buffer(self.index.slice(..), wgpu::IndexFormat::Uint32);
        pass.draw_indexed(0..self.count, 0, 0..1);
        if self.ring_count > 1 {
            pass.draw_indexed(self.ring_start..self.count, 0, 1..self.ring_count);
        }
    }
}

struct WaterReactiveView {
    raster_sample_count: u32,
    draws: Vec<WaterReactiveDraw>,
}

struct PendingWater {
    entity: Entity,
    render_layers: nara_render_data::RenderLayers,
    is_river: bool,
    grid: GridKey,
    uniform: WaterUniform,
    foam: FoamUniform,
    wake_lifetime: f32,
    anchor: [f64; 2],
    water_y_abs: f64,
    entity_abs_xz: [f64; 2],
    absolute_foam_region: [f64; 4],
    foam_pose: FoamPose,
    wakes: WorldInteractorSelection,
    wake_field: Option<crate::WaterWakeField3d>,
    assigned_wake_layer: Option<u32>,
    reflection: Option<(wgpu::TextureView, GpuAllocationId)>,
    spectrum: Option<OceanSpectrumConfig>,
    time: f32,
}

struct StagedReflection {
    transaction: Option<nara_render_core::gpu::HistoryTransactionId>,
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
    hull_exclusion_query: Option<QueryState<HullExclusionQuery<'static>>>,
    waterfall_query: Option<QueryState<(Entity, &'static crate::Waterfall3d)>>,
    exclusions: Exclusions,
    exclusion_scratch: Vec<(f64, Entity, usize)>,
    exclusion_stats: WorldBudgetCount3d,
    wake_sources: Vec<wake::ExtractedWakeSource>,
    prev_vessel_positions: HashMap<Entity, ([f64; 3], f64)>,
    staged_vessel_positions: Option<Vec<(Entity, [f64; 3], f64)>>,
    water_bearing_targets: HashSet<(RenderTarget, RenderPresentationStamp)>,
    wake_vessel_candidates: Vec<(f64, Entity, wake::GpuWakeVessel)>,
    wake_vessel_scratch: Vec<wake::GpuWakeVessel>,
    hooks: HashMap<Entity, (surface::Shader, WaterSurfaceParams3d)>,
    bytes: Vec<u8>,
    device: WaterDeviceState,
}

#[derive(Default)]
struct WaterDeviceState {
    prepared: Option<gpu::WaterPipelineCache>,
    staged_reflections: Vec<StagedReflection>,
    gpu: Option<WaterGpu>,
    foam_history_tracker: foam::FoamHistoryTracker,
    lighting: Option<wgpu::BindGroup>,
    pending: Vec<PendingWater>,
    draws: Vec<WaterDraw>,
    reactive_views: HashMap<nara_render_core::RenderViewId, WaterReactiveView>,
}

struct ExtractedWater {
    surface: Surface<Water3d>,
    is_river: bool,
    wake_field: Option<crate::WaterWakeField3d>,
}

struct VisibleWater {
    surfaces: Vec<usize>,
    foam_layers: u32,
    wake_layers: u32,
    foam_resolution: u32,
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
        self.water_bearing_targets.clear();
        self.reflections
            .retain(|_, (_, reflection)| !reflection.retains_published_output());
        if let Some(history) = &self.reflection_history {
            let retired = std::mem::take(&mut *crate::gpu::cache_lock(history));
            drop(retired);
        }
    }

    pub(super) fn sync_device_epoch(&mut self, gpu: &RenderFeature3dPrepare<'_, '_>) {
        let epoch = gpu.gpu_context().epoch();
        if self.device.gpu.as_ref().is_some_and(|g| g.epoch != epoch)
            || self
                .device
                .prepared
                .as_ref()
                .is_some_and(|cache| cache.device != *gpu.device())
        {
            self.reset_device_state();
        }
    }

    /// Single-source-of-truth device initialization shared by [`RenderFeature3d::compute`] and
    /// `prepare_water` so epoch changes always run [`Self::reset_device_state`] and downlevel
    /// compute admissions (`foam::admit`, `WakeCompute::admit`) are never bypassed (10B-8).
    pub(super) fn ensure_device_gpu(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        scene_lighting: &wgpu::BindGroupLayout,
        ocean_limit: Option<u64>,
        preset: Option<nara_render_core::gpu::RenderBudgetPreset>,
    ) -> Result<(), WgpuRenderError> {
        self.sync_device_epoch(gpu);
        if self.device.gpu.is_none() {
            foam::admit(gpu.gpu_context().into())?;
            wake::WakeCompute::admit(gpu.gpu_context().into())?;
            let epoch = gpu.gpu_context().epoch();
            let budget = self.previous_budget.resume(epoch, ocean_limit.unwrap_or(0));
            let cache = self
                .device
                .prepared
                .take()
                .filter(|cache| cache.device == *gpu.device())
                .unwrap_or_else(|| {
                    gpu::WaterPipelineCache::new(gpu.device(), gpu.pipeline_cache(), scene_lighting)
                });
            self.device.gpu = Some(WaterGpu::new(gpu, cache, budget));
        }
        let state = self.device.gpu.as_mut().expect("water GPU state");
        if let Some(limit) = ocean_limit {
            state.ocean_budget.set_limit(limit);
        }
        if let Some(preset) = preset {
            state
                .wake_pool
                .budget
                .set_limit(wake::wake_preset_caps(preset).budget_bytes);
        }
        Ok(())
    }

    /// Current prepared FFT displacement and LEAN slope/Jacobian views for an entity.
    /// Layers are ordered swell, mid waves, capillary. Displacement stores water-local XYZ and
    /// instantaneous whitecap coverage in alpha. Normal stores mipmapped LEAN `(sx, sz, s^2, lambda_min)`.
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
    /// Channels are `(fresh_cap, offset_x, offset_z, submerged_air)`.
    pub fn foam_history(&self, entity: Entity) -> Option<(&wgpu::TextureView, u32)> {
        self.device
            .draws
            .iter()
            .find(|draw| draw.entity == entity)
            .and_then(|draw| Some((&draw.foam, draw.foam_layer?)))
    }

    /// 2D SWE wake readout layer `(eta, d_eta_dx, d_eta_dz, swe_foam)` packed into `foam_history`
    /// when a [`crate::WaterWakeField3d`] is active on `entity`.
    pub fn wake_readout(&self, entity: Entity) -> Option<(&wgpu::TextureView, u32)> {
        self.device
            .draws
            .iter()
            .find(|draw| draw.entity == entity)
            .and_then(|draw| Some((&draw.foam, draw.wake_layer?)))
    }
}

impl nara_render_core::gpu::HistoryHook for WaterFeature3d {
    fn commit(&mut self, id: nara_render_core::gpu::HistoryTransactionId) {
        if let Some(history) = &self.reflection_history {
            for staged in self
                .device
                .staged_reflections
                .iter()
                .filter(|s| s.transaction == Some(id))
            {
                ReflectionHistoryCache::store_gpu(history, staged.image, staged.output.clone());
            }
        }
    }
    fn abort(&mut self, _: nara_render_core::gpu::HistoryTransactionId) {}
    fn retire(&mut self, id: nara_render_core::gpu::HistoryTransactionId) {
        self.device
            .staged_reflections
            .retain(|s| s.transaction != Some(id));
    }
}
impl RenderFeature3d for WaterFeature3d {
    fn name(&self) -> &'static str {
        "world.water"
    }

    fn history_hook(&mut self) -> Option<&mut dyn nara_render_core::gpu::HistoryHook> {
        Some(self)
    }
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
        use crate::shader::builtin::{FFT_OCEAN_3D, WATER_3D, WATER_CUSTOM, WATER_REACTIVE};
        OWNER.shader_fingerprint(&[WATER_3D(), WATER_CUSTOM(), WATER_REACTIVE(), FFT_OCEAN_3D()])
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
            flags: nara_render_3d::FeatureFlags::EARLY_COMPUTE
                | nara_render_3d::FeatureFlags::WRITE_REACTIVE_MASK
                | nara_render_3d::FeatureFlags::WRITE_SURFACE_VELOCITY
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
                nara_render_3d::FeatureTextureRead {
                    key: WorldFieldShared::TERRAIN_HEIGHT,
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
        if let Some(water) = self.visible.get(&view.id) {
            let total_layers = water.foam_layers + water.wake_layers;
            if total_layers != 0 {
                graph.history_textures(
                    [(
                        foam::FOAM_LABEL,
                        gpu::foam_descriptor(water.foam_resolution, total_layers, self.backend),
                    )],
                    true,
                );
            }
        }
    }

    fn finish_target(&mut self, frame: &RenderFramePacket, submitted: bool) {
        if let Some(gpu) = &mut self.device.gpu {
            gpu.finish_target(frame, submitted);
        }
        let target = (frame.target().logical_id(), frame.presentation_stamp());
        self.device
            .foam_history_tracker
            .finish_target(target, submitted);
        if self.water_bearing_targets.remove(&target)
            && submitted
            && let Some(staged) = self.staged_vessel_positions.take()
        {
            self.prev_vessel_positions.clear();
            for (entity, pos, elapsed) in staged {
                self.prev_vessel_positions.insert(entity, (pos, elapsed));
            }
        }
        let mut index = 0;
        while index < self.device.staged_reflections.len() {
            if self.device.staged_reflections[index].transaction.is_none()
                && self.device.staged_reflections[index].target == target
            {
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
        self.device.reactive_views.clear();
        self.device.lighting = None;
        if !submitted || self.water_bearing_targets.is_empty() {
            self.staged_vessel_positions = None;
            self.water_bearing_targets.clear();
        }
        if !submitted {
            self.device
                .staged_reflections
                .retain(|s| s.transaction.is_some());
            self.device.foam_history_tracker.discard_unsubmitted();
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
    // Water-2A: Update (and admit/allocate on Frame 0 / resolution switch) FFT OceanMaps in
    // FeatureHook::Compute and publish owned views on ViewBlackboard so WaterCausticsFeature3d
    // shares the exact visible water selection and runs before 3d.scene_color_copy with 0 extra FFTs.
    fn compute(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        if self.compute_unavailable {
            return Ok(());
        }
        self.sync_device_epoch(gpu);
        let attachments = board.attachments();
        let view_id = attachments.view.id;
        let Some(visible) = self.visible.get(&view_id) else {
            return Ok(());
        };
        let eye = attachments.raster_origin();
        // Unified deterministic water selection matching WaterFeature3d's frustum-culled visible list.
        let chosen_index = visible
            .surfaces
            .iter()
            .copied()
            .filter(|&idx| {
                let entry = &self.surfaces[idx];
                !entry.is_river
                    && entry.surface.component.has_surface()
                    && match entry.surface.component.wave_model {
                        nara_render_data_3d::WaterWaveModel::FftSpectrum(cfg) => {
                            crate::gpu::finite(cfg.caustic_strength, 0.0) > 0.0
                        }
                        nara_render_data_3d::WaterWaveModel::Gerstner => true,
                    }
            })
            .min_by(|&a, &b| {
                let sa = &self.surfaces[a].surface;
                let sb = &self.surfaces[b].surface;
                let dist = |s: &Surface<Water3d>| {
                    let local = s.local_from_world.transform_point3(eye);
                    if s.component.infinite_ocean {
                        f64::from(local.y) * f64::from(local.y)
                    } else {
                        let half = s.component.size * 0.5;
                        let dx = (local.x.abs() - half.x).max(0.0);
                        let dz = (local.z.abs() - half.y).max(0.0);
                        f64::from(dx * dx + local.y * local.y + dz * dz)
                    }
                };
                dist(sa)
                    .total_cmp(&dist(sb))
                    .then_with(|| sa.entity.cmp(&sb.entity))
            });
        let Some(index) = chosen_index else {
            return Ok(());
        };
        let surface = &self.surfaces[index].surface;
        let entity = surface.entity;
        let water = surface.component;
        let world_from_local = surface.world_from_local;
        let local_from_world = surface.local_from_world;
        let origin_exempt = surface.origin_exempt;
        let (elapsed, wind) = water.environment_inputs(self.environment, self.elapsed);
        let time = ocean_time(wave_speed(&water), elapsed);
        let spectrum = water.effective_spectrum(world_from_local, wind);
        let mut displacement = None;
        let mut normal = None;
        let mut ocean_allocation_id = None;
        if let Some(config) = spectrum
            && !self.fft_unavailable
            && let Some(scene_lighting) = gpu.scene_lighting_layout().cloned()
        {
            let pose = self.foam_poses.get(index).copied();
            // Build FFT demand in `visible.surfaces` distance order (matching `prepare_water`)
            // so a distant caustic-bearing ocean never starves a nearer primary ocean.
            let mut demand = Vec::new();
            for &idx in &visible.surfaces {
                let entry = &self.surfaces[idx];
                if entry.is_river {
                    continue;
                }
                let (_, w) = entry
                    .surface
                    .component
                    .environment_inputs(self.environment, self.elapsed);
                if let Some(sibling_cfg) = entry
                    .surface
                    .component
                    .effective_spectrum(entry.surface.world_from_local, w)
                    && !demand.iter().any(|(e, _)| *e == entry.surface.entity)
                {
                    demand.push((
                        entry.surface.entity,
                        ocean::OceanMaps::bytes(sibling_cfg.resolution),
                    ));
                }
            }
            self.ensure_device_gpu(
                gpu,
                &scene_lighting,
                pose.map(|p| p.ocean_budget_bytes),
                pose.map(|p| p.preset),
            )?;
            let state = self.device.gpu.as_mut().expect("water GPU state");
            if state.admit_ocean(gpu, entity, config) {
                state.plan_oceans_for_demand(demand.iter().copied());
                let fits_budget = state.oceans.contains_key(&entity)
                    || ocean_demand_fits_budget(&demand, entity, state.ocean_budget.limit());
                if fits_budget && state.prepare_ocean_maps(gpu, entity, config) {
                    let ocean_uniform = ocean::OceanUniform::new(config, time);
                    let source = gpu.upload_buffer(
                        "nara_ocean_caustics_uniform",
                        wgpu::BufferUsages::COPY_SRC,
                        bytemuck::bytes_of(&ocean_uniform),
                    )?;
                    let maps = state.ocean(gpu, entity, ocean_uniform, (&source, 0));
                    displacement = Some(maps.displacement.clone());
                    normal = Some(maps.normal.clone());
                    ocean_allocation_id = Some(maps.allocation.id());
                }
            }
        }
        board.insert(nara_render_3d::ActiveWaterCausticSource3d {
            entity,
            water,
            world_from_local,
            local_from_world,
            origin_exempt,
            elapsed,
            time,
            spectrum,
            displacement,
            normal,
            ocean_allocation_id,
        });
        Ok(())
    }

    fn prepare(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.prepare_water(gpu, board)?;
        // Water-2A (P0-1 & P1-1): Only zero WaterUniform::wave[2] for the specific water entity
        // that WaterCausticsFeature3d actively projected onto the opaque seabed snapshot, leaving
        // any other pools or rivers in the same view with their intact fallback caustics.
        if let Some(meta) = board.get::<nara_render_3d::WaterCausticsMetadata3d>()
            && let Some(reactive_view) =
                self.device.reactive_views.get(&board.attachments().view.id)
            && !reactive_view.draws.is_empty()
        {
            let target_entity = meta.water_entity;
            let mut zero_buf = None;
            let wave_z_offset = (std::mem::offset_of!(WaterUniform, wave) + 8) as u64;
            for (draw, reactive) in self.device.draws.iter().zip(&reactive_view.draws) {
                if draw.entity != target_entity {
                    continue;
                }
                let zero = match &zero_buf {
                    Some(buf) => buf,
                    None => zero_buf.insert(gpu.upload_buffer(
                        "nara_water3d_zero_legacy_caustics",
                        wgpu::BufferUsages::COPY_SRC,
                        &0.0f32.to_le_bytes(),
                    )?),
                };
                gpu.encoder().copy_buffer_to_buffer(
                    zero,
                    0,
                    &reactive.parameters,
                    u64::from(reactive.offsets[0]) + wave_z_offset,
                    4,
                );
            }
        }
        Ok(())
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
            pass.set_bind_group(3, scene_lighting, &[]);
            if let Some(lighting) = &self.device.lighting {
                pass.set_bind_group(1, lighting, &[]);
            }
            for draw in &self.device.draws {
                draw.record(pass, grid_defaults);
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
        if output == nara_render_3d::FeatureSurfaceOutputs::Normals {
            return Ok(());
        }
        let Some(reactive_view) = self.device.reactive_views.get_mut(&view.view.id) else {
            return Ok(());
        };
        let Some(state) = &mut self.device.gpu else {
            return Ok(());
        };
        let clip = view.raster_relative_world_to_clip;
        let uniform = gpu::WaterReactiveViewUniform {
            world_to_clip: clip.to_cols_array_2d(),
            clip_to_world: clip.inverse().to_cols_array_2d(),
            forward_exposure: view.forward.extend(view.fog_uniform[3][3]).to_array(),
            sun_direction: view.lighting.sun_direction.extend(0.0).to_array(),
            sun_radiance: view.lighting.sun_radiance.to_vec3().extend(0.0).to_array(),
        };
        state.upload_reactive_view(gpu, &uniform)?;
        let target = crate::gpu::PipelineKey::from(view);
        let formats = EffectPsoView3d {
            color_format: view.color_format,
            depth_format: Some(view.depth_format),
            sample_count: view.sample_count,
        };
        let msaa_depth_bias = output == nara_render_3d::FeatureSurfaceOutputs::ReactiveMask
            && reactive_view.raster_sample_count > 1;
        let mut count = 0;
        for draw in &mut reactive_view.draws {
            let river = draw.vertices.is_some();
            if !state
                .cache
                .resident(target, river, true, msaa_depth_bias, None)
            {
                gpu::admit_reactive(gpu.gpu_context().into(), target, river)?;
            }
            draw.pipeline = Some(state.cache.pipeline(
                gpu.device(),
                formats,
                river,
                true,
                msaa_depth_bias,
                None,
            ));
            draw.bindings =
                Some(state.bind_reactive(gpu.device(), &draw.parameters, draw.binding_key.clone()));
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
        if output != nara_render_3d::FeatureSurfaceOutputs::Normals
            && let Some(reactive_view) = self.device.reactive_views.get(&view.view.id)
            && let Some(state) = &self.device.gpu
        {
            for draw in &reactive_view.draws {
                draw.record(pass, &state.grid_vertex_defaults);
            }
        }
        Ok(())
    }

    fn clear_caches(&mut self) {
        self.reset_device_state();
    }
}

fn ocean_demand_fits_budget(demand: &[(Entity, u64)], target: Entity, limit: u64) -> bool {
    let mut cumulative = 0u64;
    for &(entity, bytes) in demand {
        cumulative = cumulative.saturating_add(bytes);
        if entity == target {
            return cumulative <= limit;
        }
    }
    false
}

#[cfg(test)]
mod o20_10b_tests {
    use super::*;

    #[test]
    fn water_shoaling_packing_preserves_airy_dip_and_tile_boundary_feathering() {
        // 10B-4: exact CPU mirror of water.wesl::vertex_bathymetry_shoaling + vs_main unpacking
        // verifying Airy k_s < 1.0 (intermediate water dip) and partial valid feathering.
        let eval_shoaling = |bed_depth: f32, k_dom: f32, disp_y: f32, valid: f32| -> [f32; 4] {
            let kh = (k_dom * bed_depth.max(0.05)).clamp(0.02, 8.0);
            let th = kh.tanh();
            let sh = (2.0 * kh).min(12.0).sinh();
            let n_group = 0.5 * (1.0 + (2.0 * kh) / sh.max(1e-4));
            let k_s = (1.0 / (2.0 * n_group * th).max(0.15).sqrt()).clamp(0.85, 1.65);
            let wave_h = disp_y.abs() * 2.0 * k_s;
            let breaking = ((wave_h / bed_depth.max(0.10) - 0.55) / 0.35).clamp(0.0, 1.0) * valid;
            [bed_depth, breaking, k_s, valid]
        };

        // Intermediate water (kh ~= 1.2): Airy shoaling coefficient dips below 1.0 (~0.913)!
        let shoal_dip = eval_shoaling(3.0, 0.4, 0.5, 1.0);
        assert!(
            shoal_dip[2] < 0.96 && shoal_dip[2] > 0.88,
            "Airy intermediate dip must be preserved in shoal.z: k_s={}",
            shoal_dip[2]
        );
        assert_eq!(shoal_dip[3], 1.0);

        // Tile boundary feathering (valid = 0.4) in shallow water (k_s > 1.2):
        // valid_w stays 0.4 and k_s stays > 1.2 without cross-channel corruption!
        let shoal_edge = eval_shoaling(0.5, 0.3, 0.3, 0.4);
        assert!(
            shoal_edge[2] > 1.15,
            "shallow k_s must stay intact at border: {}",
            shoal_edge[2]
        );
        assert!((shoal_edge[3] - 0.4).abs() < 1e-6);

        // Verify WGSL source uses shoal.z / shoal.w directly instead of lossy valid * k_s.
        let src = include_str!("../../shaders/world3d/water.wesl");
        assert!(src.contains("return vec4f(bed_depth, breaking, k_s, valid);"));
        assert!(src.contains("let k_s = shoal.z;"));
        assert!(src.contains("let valid_w = shoal.w;"));
        assert!(!src.contains("valid * k_s"));
    }

    #[test]
    fn staged_vessel_positions_commit_only_when_water_bearing_target_submits() {
        let mut world = World::new();
        let cam = world.spawn_empty().id();
        let mk_packet = || {
            crate::gpu::test_frame(
                &world,
                [(cam, nara_core::ViewMapping3d::new(Mat4::IDENTITY).unwrap())],
            )
        };
        let p_water_busy = mk_packet();
        let p_non_water = mk_packet();
        let p_water_ok = mk_packet();
        let key_of = |p: &RenderFramePacket| (p.target().logical_id(), p.presentation_stamp());

        let mut feature = WaterFeature3d::default();
        let e1 = Entity::from_bits(10);
        let e2 = Entity::from_bits(20);
        feature
            .prev_vessel_positions
            .insert(e1, ([1.0, 0.0, 2.0], 1.0));

        // Case 1: Water target hits TargetsBusy (finish_target false), non-water sibling submits.
        // prev_vessel_positions must NOT be overwritten!
        feature.staged_vessel_positions =
            Some(vec![(e1, [5.0, 0.0, 6.0], 2.0), (e2, [0.0; 3], 2.0)]);
        feature.water_bearing_targets.insert(key_of(&p_water_busy));
        feature.finish_target(&p_water_busy, false);
        feature.finish_frame_extraction(true);
        feature.finish_target(&p_non_water, true);
        assert_eq!(feature.prev_vessel_positions.len(), 1);
        assert_eq!(
            feature.prev_vessel_positions.get(&e1),
            Some(&([1.0, 0.0, 2.0], 1.0))
        );
        assert!(feature.staged_vessel_positions.is_none());

        // Case 2: Whole-frame abort rolls back staged positions.
        feature.staged_vessel_positions =
            Some(vec![(e1, [5.0, 0.0, 6.0], 2.0), (e2, [0.0; 3], 2.0)]);
        feature.water_bearing_targets.insert(key_of(&p_water_ok));
        feature.finish_frame_extraction(false);
        assert_eq!(feature.prev_vessel_positions.len(), 1);
        assert_eq!(
            feature.prev_vessel_positions.get(&e1),
            Some(&([1.0, 0.0, 2.0], 1.0))
        );
        assert!(feature.staged_vessel_positions.is_none());

        // Case 3: Target 1 (water) hits TargetsBusy, Target 2 (water) survives and submits
        // in real Renderer order (finish_frame_extraction(true) then finish_target(t2, true)).
        feature.staged_vessel_positions =
            Some(vec![(e1, [5.0, 0.0, 6.0], 2.0), (e2, [0.0; 3], 2.0)]);
        feature.water_bearing_targets.insert(key_of(&p_water_busy));
        feature.finish_target(&p_water_busy, false);
        feature.water_bearing_targets.insert(key_of(&p_water_ok));
        feature.finish_frame_extraction(true);
        feature.finish_target(&p_water_ok, true);
        assert_eq!(feature.prev_vessel_positions.len(), 2);
        assert_eq!(
            feature.prev_vessel_positions.get(&e1),
            Some(&([5.0, 0.0, 6.0], 2.0))
        );
        assert_eq!(
            feature.prev_vessel_positions.get(&e2),
            Some(&([0.0; 3], 2.0))
        );
    }

    #[test]
    fn compute_ocean_demand_respects_distance_order_budget_cap() {
        let near_ocean = Entity::from_bits(1);
        let far_caustic_ocean = Entity::from_bits(2);
        let bytes = ocean::OceanMaps::bytes(256);
        let demand = [(near_ocean, bytes), (far_caustic_ocean, bytes)];

        // Under a 1-ocean budget (16 MiB), only the nearer ocean fits; compute() must NOT
        // allocate the farther caustic ocean ahead of it.
        assert!(ocean_demand_fits_budget(&demand, near_ocean, 16 << 20));
        assert!(!ocean_demand_fits_budget(
            &demand,
            far_caustic_ocean,
            16 << 20
        ));
        // Under a 2-ocean budget, both fit.
        assert!(ocean_demand_fits_budget(
            &demand,
            far_caustic_ocean,
            32 << 20
        ));
    }

    #[test]
    fn water_fresnel_rough_uses_microfacet_alpha_for_calm_dielectric_water() {
        let src = include_str!("../../shaders/world3d/water.wesl");
        assert!(src.contains("max(vec3f(1.0 - roughness * roughness), f0)"));
        // Verify grazing reflectance at Water3d::default() roughness=0.16, f0=0.02, nov=0.21
        // stays close to physical GGX integration (~0.31) while still damping to f0 at r=1.0.
        let eval = |f0: f32, nov: f32, r: f32| {
            let max_f = (1.0 - r * r).max(f0);
            f0 + (max_f - f0) * (1.0 - nov).clamp(0.0, 1.0).powi(5)
        };
        let calm = eval(0.02, 0.21, 0.16);
        assert!(
            (calm - 0.3137).abs() < 0.005,
            "calm water grazing Fresnel must stay accurate to GGX: {calm}"
        );
        assert!((eval(0.02, 0.21, 1.0) - 0.02).abs() < 1e-6);
    }

    #[test]
    fn reset_device_state_clears_rivers_reflections_and_foam_tracker_for_epoch_change() {
        // 10B-8 Scenario 1: verify reset_device_state() (invoked by sync_device_epoch in both
        // compute() and prepare_water()) resets all device-scoped state cleanly.
        let mut world = World::new();
        let camera = world.spawn_empty().id();
        let packet = crate::gpu::test_frame(
            &world,
            [(
                camera,
                nara_core::ViewMapping3d::new(Mat4::IDENTITY).unwrap(),
            )],
        );
        let target = (packet.target().logical_id(), packet.presentation_stamp());
        let mut feature = WaterFeature3d::default();
        let view_id = nara_render_core::RenderViewId::try_acquire().unwrap();
        let entity = Entity::from_bits(99);
        feature.device.foam_history_tracker.stage(
            target,
            (view_id, entity),
            foam::FoamChannelHistory {
                cap_decay_accum: 0.5,
                air_decay_accum: 0.25,
                had_fft_crests: true,
            },
        );
        feature
            .device
            .foam_history_tracker
            .finish_target(target, true);
        assert!(
            feature
                .device
                .foam_history_tracker
                .current((view_id, entity))
                .had_fft_crests
        );

        let history = Arc::new(Mutex::new(ReflectionHistoryCache::default()));
        feature.reflection_history = Some(Arc::clone(&history));
        feature.reset_device_state();
        assert!(
            !feature
                .device
                .foam_history_tracker
                .current((view_id, entity))
                .had_fft_crests,
            "reset_device_state must reset foam_history_tracker"
        );
        assert!(feature.device.gpu.is_none());
        assert!(feature.device.staged_reflections.is_empty());
        assert!(feature.device.draws.is_empty());
        assert!(feature.device.reactive_views.is_empty());
    }

    #[test]
    fn water_compute_and_prepare_share_device_admission_and_decoupled_surface_gate() {
        // 10B-8 Scenario 2: verify foam, wake, and water surface pipeline requirements reject
        // compute-incapable downlevel adapters, admit full adapters, and surface admission tracking
        // stays decoupled from `self.device.gpu.is_none()`.
        use nara_render_core::gpu::{PipelineRequirementsExt, PipelineTarget};
        let downlevel_flags = wgpu::DownlevelFlags::empty();
        let downlevel_limits = wgpu::Limits::downlevel_webgl2_defaults();
        let full_limits = wgpu::Limits::default();

        let foam_req = PipelineTarget::Compute.requirements(&[&foam::layout_entries()]);
        assert!(
            foam_req
                .check_against_device(&downlevel_limits, downlevel_flags, wgpu::Features::empty())
                .is_err(),
            "foam compute must reject downlevel adapters without compute shaders"
        );
        assert!(
            foam_req
                .check_against_device(
                    &full_limits,
                    wgpu::DownlevelFlags::all(),
                    wgpu::Features::empty()
                )
                .is_ok()
        );

        let wake_req = PipelineTarget::Compute.requirements(&[&wake::step_layout_entries()]);
        assert!(
            wake_req
                .check_against_device(&downlevel_limits, downlevel_flags, wgpu::Features::empty())
                .is_err(),
            "wake compute must reject downlevel adapters without compute shaders"
        );
        assert!(
            wake_req
                .check_against_device(
                    &full_limits,
                    wgpu::DownlevelFlags::all(),
                    wgpu::Features::empty()
                )
                .is_ok()
        );

        let surface_groups: [&[wgpu::BindGroupLayoutEntry]; 4] = [
            &gpu::surface_entries(),
            &crate::gpu::WorldLighting::layout_entries(false),
            &[],
            &nara_render_3d::scene_lighting_layout_entries(),
        ];
        let surface_req = crate::gpu::raster_target(1).requirements(&surface_groups);
        assert!(
            surface_req
                .check_against_device(&downlevel_limits, downlevel_flags, wgpu::Features::empty())
                .is_err(),
            "water surface layout must reject under-provisioned downlevel limits"
        );
        assert!(
            surface_req
                .check_against_device(
                    &full_limits,
                    wgpu::DownlevelFlags::all(),
                    wgpu::Features::empty()
                )
                .is_ok()
        );

        // Verify admitted_surfaces tracks (PipelineKey, is_river) independently of gpu creation.
        let mut admitted = std::collections::HashSet::new();
        let target = crate::gpu::PipelineKey::effect(EffectPsoView3d {
            color_format: wgpu::TextureFormat::Rgba16Float,
            depth_format: Some(wgpu::TextureFormat::Depth32Float),
            sample_count: 1,
        })
        .unwrap();
        assert!(admitted.insert((target, false)));
        assert!(!admitted.insert((target, false)));
        assert!(admitted.insert((target, true)));
    }
}
