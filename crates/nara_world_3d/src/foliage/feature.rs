mod gpu;
mod interactions;
mod trail;

use std::{
    collections::{HashMap, HashSet},
    ops::Range,
    sync::Arc,
};

use nara_app::VirtualTime;
use nara_core::{Aabb3d, Vec3};
use nara_ecs::{
    DetectChanges, Entity, World,
    bevy_ecs::{query::QueryState, world::WorldId},
};
use nara_render_3d::{
    Gpu3dPass, RenderFeature3d, RenderFeature3dPrepare, RenderFeature3dShadowCasterView,
    RenderFeature3dView,
};
use nara_render_core::{
    ExtractedView, RenderFramePacket, RenderPresentationStamp, RenderTarget, RenderViewId,
    ViewDimension, gpu::WgpuRenderError,
};
use nara_render_data::RenderLayers;
use nara_render_data_3d::{FoliageSettings3d, TerrainMaterialSet3d, TerrainMaterialSplat3d};
use nara_scene::spatial::{GlobalTransform, InheritedVisibility};

use crate::{
    GpuWorldInteractor3d, Heightfield3dAsset, MAX_WORLD_INTERACTORS, Terrain3d,
    clipmap::{effective_ring_count, ring_resolution},
    gpu::{Surface, finite, rgb, shadow_view},
    heightfield::SharedHeightfieldBuffers,
};
use gpu::{BladePass, FoliageGpu, FoliageUniform};
use interactions::FootprintTrail;
use trail::{FoliageTrailPreVisibility, FoliageTrailShared, TrailSampleBinding};

use super::{FoliageField3d, foliage_envelope, view_distance};

type FieldQuery = (
    Entity,
    &'static FoliageField3d,
    &'static GlobalTransform,
    &'static InheritedVisibility,
);
type TerrainQuery = (
    nara_ecs::Ref<'static, Terrain3d>,
    &'static GlobalTransform,
    &'static InheritedVisibility,
);

pub(super) struct TerrainMaterialInfo {
    pub(super) entity: Entity,
    pub(super) layer_colors: [[f32; 4]; TerrainMaterialSet3d::MAX_LAYERS],
    pub(super) layer_count: u32,
    pub(super) slope: [f32; 4],
    pub(super) material_splat: Option<Arc<TerrainMaterialSplat3d>>,
}

impl TerrainMaterialInfo {
    fn from_terrain(entity: Entity, terrain: &Terrain3d) -> Self {
        let layers = terrain.material_layers();
        let layer_count = layers.len().clamp(1, TerrainMaterialSet3d::MAX_LAYERS);
        let fallback = crate::TerrainLayer3d::default();
        let layer_colors = std::array::from_fn(|i| {
            let layer = layers.get(i).unwrap_or(&fallback);
            rgb(layer.base_color).extend(0.0).to_array()
        });
        let slope_layer = terrain
            .settings
            .slope_layer
            .filter(|&layer| usize::from(layer) < layer_count)
            .map_or(-1.0, f32::from);
        let slope_start = finite(terrain.settings.slope_start, 0.15).clamp(0.0, 1.0);
        let slope_end = finite(terrain.settings.slope_end, 0.45).clamp(slope_start, 1.0);
        let has_rgba_splat = f32::from(terrain.heightfield.splat_weights().is_some());
        let material_splat = terrain
            .settings
            .material_splat
            .as_ref()
            .filter(|splat| splat.validate(layer_count).is_ok())
            .cloned()
            .map(Arc::new);
        Self {
            entity,
            layer_colors,
            layer_count: layer_count as u32,
            slope: [slope_layer, slope_start, slope_end, has_rgba_splat],
            material_splat,
        }
    }
}

pub(super) struct TerrainClipmap {
    surface: Surface<FoliageField3d>,
    pub(super) heightfield: Arc<Heightfield3dAsset>,
    pub(super) resolution: u32,
    pub(super) rings: usize,
    pub(super) layers: RenderLayers,
    pub(super) material: Arc<TerrainMaterialInfo>,
}

impl TerrainClipmap {
    fn from_terrain(
        surface: Surface<FoliageField3d>,
        terrain: &Terrain3d,
        material: Arc<TerrainMaterialInfo>,
    ) -> Self {
        let resolution = ring_resolution(terrain.settings.ring_grid_resolution);
        Self {
            surface,
            heightfield: Arc::clone(&terrain.heightfield),
            resolution,
            rings: effective_ring_count(
                &terrain.heightfield,
                resolution,
                terrain.settings.lod_rings,
            ),
            layers: terrain.settings.render_layers,
            material,
        }
    }
}

pub(super) struct ExtractedField {
    pub(super) surface: Surface<FoliageField3d>,
    pub(super) layers: RenderLayers,
    pub(super) terrain: Option<TerrainClipmap>,
}

fn interaction_layers(view: RenderLayers, field: RenderLayers) -> RenderLayers {
    RenderLayers::from_bits(view.bits() & field.bits())
}
#[derive(Clone, Copy)]
struct ResolvedField<'a> {
    surface: &'a Surface<FoliageField3d>,
    layers: RenderLayers,
    terrain: Option<&'a TerrainClipmap>,
}
impl ExtractedField {
    fn resolve(&self, view: &nara_render_3d::ViewVisibility) -> ResolvedField<'_> {
        let terrain = self
            .terrain
            .as_ref()
            .filter(|t| view.sees(t.material.entity, t.layers));
        ResolvedField {
            surface: terrain.map_or(&self.surface, |t| &t.surface),
            layers: self.layers,
            terrain,
        }
    }
    #[cfg(test)]
    fn standalone(&self) -> ResolvedField<'_> {
        ResolvedField {
            surface: &self.surface,
            layers: self.layers,
            terrain: None,
        }
    }
}
impl ResolvedField<'_> {
    fn bounds(&self) -> Option<Aabb3d> {
        let terrain = self
            .terrain
            .map_or(&self.surface.component.heightfield, |clipmap| {
                &clipmap.heightfield
            });
        let half = terrain.size() * 0.5;
        let (low, high) = terrain.height_range();
        Aabb3d::new(
            Vec3::new(-half.x, low, -half.y),
            Vec3::new(half.x, high, half.y),
        )?
        .transformed(self.surface.world_from_local)
    }
}
/// Computes and draws visible grass in the stock 3D opaque pass.
#[derive(Default)]
pub struct FoliageFeature3d {
    compute_unavailable: bool,
    query: Option<(WorldId, QueryState<FieldQuery>)>,
    terrains: Option<(WorldId, QueryState<TerrainQuery>)>,
    heightfield_buffers: SharedHeightfieldBuffers,
    materials: HashMap<
        Entity,
        (
            Option<nara_ecs::bevy_ecs::change_detection::Tick>,
            Arc<TerrainMaterialInfo>,
        ),
    >,
    captured: HashSet<Entity>,
    field_trails: Vec<(usize, f32, bool, TrailSampleBinding)>,
    pending_trails: Vec<(bool, TrailSampleBinding)>,
    selection_ranges: Vec<Range<u64>>,
    offsets: Vec<usize>,
    selections: HashMap<(bool, RenderLayers, u32, Entity), (usize, u32)>,
    fields: Vec<ExtractedField>,
    uniforms: Vec<FoliageUniform>,
    upload_bytes: Vec<u8>,
    pending: Vec<usize>,
    views: HashMap<RenderViewId, nara_render_3d::ViewVisibility>,
    reflections: HashSet<RenderViewId>,
    elapsed: f64,
    footprints: FootprintTrail,
    trail: Arc<crate::gpu::CacheSlot<FoliageTrailShared>>,
    trail_producer_registered: bool,
    stamp: Option<RenderPresentationStamp>,
    recording_stamp: Option<RenderPresentationStamp>,
    next_slot: usize,
    draws: Range<usize>,
    velocity_draws: HashMap<RenderViewId, Range<usize>>,
    depth_draws: HashMap<RenderViewId, Range<usize>>,
    pipeline: Option<wgpu::RenderPipeline>,
    coverage_pipeline: Option<wgpu::RenderPipeline>,
    lighting: Option<wgpu::BindGroup>,
    gpu: Option<FoliageGpu>,
    clock: crate::gpu::retention::RetentionClock,
    blade_budget: u64,
    previous_budget: crate::gpu::retention::EpochBudget,
}

impl FoliageFeature3d {
    // Direct registration owns the trail lifecycle here. Paired registration delegates
    // it to the submission producer, while the renderer still extracts the visible fields.
    fn owned_trail(&self) -> Option<crate::gpu::Checkout<'_, FoliageTrailShared>> {
        (!self.trail_producer_registered).then(|| self.trail.checkout())
    }

    /// Submitted vs applied foliage trail interactors across fields extracted in the latest frame.
    #[must_use]
    pub fn trail_interactor_stats(&self) -> nara_render_data_3d::WorldBudgetCount3d {
        self.trail.checkout().interactor_stats()
    }
}

impl RenderFeature3d for FoliageFeature3d {
    fn prepare_device(
        &mut self,
        capabilities: nara_render_core::gpu::GpuCapabilitiesSummary,
        _backend: wgpu::Backend,
    ) {
        self.compute_unavailable = !capabilities.supports_compute();
        if let Some(mut trail) = self.owned_trail() {
            trail.prepare_device(capabilities);
        }
    }

    fn begin_frame_extraction(
        &mut self,
        world: &World,
        frames: &[&RenderFramePacket],
        complete: bool,
    ) {
        if let Some(mut trail) = self.owned_trail() {
            trail.begin_frame_extraction(world, frames, complete);
        }
    }

    fn finish_target(&mut self, frame: &RenderFramePacket, submitted: bool) {
        if let Some(mut trail) = self.owned_trail() {
            trail.finish_target(frame, submitted);
        }
    }

    fn retire_targets(&mut self, retired: &dyn Fn(RenderTarget, RenderPresentationStamp) -> bool) {
        if let Some(mut trail) = self.owned_trail() {
            trail.retire_targets(retired);
        }
    }

    fn finish_frame_extraction(&mut self, submitted: bool) {
        self.lighting = None;
        self.field_trails.clear();
        self.pending_trails.clear();
        if let Some(gpu) = &mut self.gpu {
            gpu.lighting.finish_frame();
            gpu.settle(self.clock.settle(submitted));
        }
        if let Some(mut trail) = self.owned_trail() {
            trail.finish_submission(submitted);
        }
    }

    fn descriptor(&self) -> nara_render_3d::FeatureDescriptor {
        nara_render_3d::FeatureDescriptor {
            flags: nara_render_3d::FeatureFlags::DIRECTIONAL_COOKIES
                | nara_render_3d::FeatureFlags::SCENE_LIGHTING
                | nara_render_3d::FeatureFlags::SHADOW_CASCADES
                | nara_render_3d::FeatureFlags::DEPTH_PREPASS
                | nara_render_3d::FeatureFlags::CAST_SHADOWS
                | nara_render_3d::FeatureFlags::WRITE_SURFACE_VELOCITY,
            shared_reads: &[nara_render_3d::FeatureTextureRead {
                key: crate::CLOUD_LIGHT_MASK,
                hook: nara_render_3d::FeatureHook::Prepare,
                optional: true,
            }],
            ..nara_render_3d::FeatureDescriptor::new(
                nara_render_3d::RenderFeature3dStage::AfterOpaque,
            )
        }
    }

    fn inspect_demand(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.fields.clear();
        self.views.clear();
        self.reflections.clear();
        if self.compute_unavailable {
            return;
        }
        self.views.extend(
            frames
                .iter()
                .flat_map(|frame| frame.views())
                .filter(|view| view.dimension() == ViewDimension::ThreeD)
                .map(|view| {
                    if world
                        .get::<crate::PlanarReflectionGuard>(view.camera_entity)
                        .is_some()
                    {
                        self.reflections.insert(view.id);
                    }
                    (
                        view.id,
                        nara_render_3d::ViewVisibility::capture(world, view),
                    )
                }),
        );
        if self.views.is_empty() {
            return;
        }
        match &mut self.query {
            Some((id, query)) if *id == world.id() => query.update_archetypes(world),
            slot => *slot = QueryState::try_new(world).map(|query| (world.id(), query)),
        }
        if self
            .terrains
            .as_ref()
            .is_none_or(|(id, _)| *id != world.id())
        {
            self.materials.clear();
        }
        self.materials
            .retain(|&entity, _| world.get::<Terrain3d>(entity).is_some());
        let captured = &mut self.captured;
        captured.clear();
        match &mut self.terrains {
            Some((id, query)) if *id == world.id() => query.update_archetypes(world),
            slot => *slot = QueryState::try_new(world).map(|query| (world.id(), query)),
        }
        if let Some((_, query)) = &self.query {
            self.fields.extend(query.iter_manual(world).filter_map(
                |(entity, field, transform, visibility)| {
                    if !field.settings.enabled
                        || field.settings.max_blades == 0
                        || !visibility.get()
                    {
                        return None;
                    }
                    let terrain_entity = field.terrain.unwrap_or(entity);
                    let terrain = self.terrains.as_ref().and_then(|(_, query)| {
                        let (terrain, pose, visibility) =
                            query.get_manual(world, terrain_entity).ok()?;
                        if !visibility.get() {
                            return None;
                        }
                        let pose = world
                            .get_resource::<nara_render_data::CameraPresentationPoses>()
                            .map_or_else(
                                || pose.affine(),
                                |poses| poses.resolve(terrain_entity, pose),
                            );
                        let mut surface = Surface::new(entity, field.clone(), pose)?;
                        surface.origin_exempt =
                            nara_scene::spatial::is_origin_exempt(world, terrain_entity);
                        let changed = terrain.last_changed();
                        if captured.insert(terrain_entity)
                            && self
                                .materials
                                .get(&terrain_entity)
                                .is_none_or(|(tick, _)| *tick != Some(changed))
                        {
                            let revision = (world.read_change_tick() != changed).then_some(changed);
                            self.materials.insert(
                                terrain_entity,
                                (
                                    revision,
                                    Arc::new(TerrainMaterialInfo::from_terrain(
                                        terrain_entity,
                                        &terrain,
                                    )),
                                ),
                            );
                        }
                        let material = Arc::clone(&self.materials.get(&terrain_entity)?.1);
                        Some(TerrainClipmap::from_terrain(surface, &terrain, material))
                    });
                    let pose = world
                        .get_resource::<nara_render_data::CameraPresentationPoses>()
                        .map_or_else(
                            || transform.affine(),
                            |poses| poses.resolve(entity, transform),
                        );
                    let mut surface = Surface::new(entity, field.clone(), pose)?;
                    surface.origin_exempt = nara_scene::spatial::is_origin_exempt(world, entity);
                    Some(ExtractedField {
                        surface,
                        layers: world
                            .get::<RenderLayers>(entity)
                            .copied()
                            .unwrap_or_default(),
                        terrain,
                    })
                },
            ));
        }
    }

    fn extract(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.inspect_demand(world, frames);
        self.extract_inspected(world, frames);
    }

    fn extract_inspected(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.blade_budget = nara_render_core::gpu::RenderMemoryPressure::budget(world)
            .mesh_pool_max_bytes
            .filter(|&bytes| bytes > 0)
            .unwrap_or(256 << 20);
        self.stamp = frames.first().map(|frame| frame.presentation_stamp());
        self.draws = 0..0;
        self.depth_draws.clear();
        self.velocity_draws.clear();
        self.pipeline = None;
        self.coverage_pipeline = None;
        self.lighting = None;
        if self
            .stamp
            .is_some_and(|stamp| stamp.submission_id.is_some())
        {
            self.begin_recording_submission();
        }
        let time = frames
            .first()
            .and_then(|frame| frame.captured_time())
            .map(|time| time.virtual_time())
            .or_else(|| world.get_resource::<VirtualTime>().copied())
            .unwrap_or_default();
        self.elapsed = time.elapsed_seconds();

        self.heightfield_buffers.prune();
        if let Some(state) = &mut self.gpu {
            state.prune_bindings();
        }
        if !self.fields.is_empty() {
            let supported = self.trail.checkout().supports_gpu_trail();
            if self.fields.iter().any(|f| {
                (!supported || !f.surface.component.settings.trail_enabled)
                    && self
                        .views
                        .values()
                        .any(|mask| mask.sees(f.surface.entity, f.layers))
            }) {
                self.footprints.extract(world, time);
            } else {
                self.footprints.extract_live(world);
            }
        }
        self.trail.checkout().extract_submission(
            world,
            frames,
            &self.fields,
            &self.views,
            &self.reflections,
            self.stamp,
        );
    }

    fn is_active_for_view(&self, view: &ExtractedView) -> bool {
        self.views.get(&view.id).is_some_and(|mask| {
            let reflection = self.reflections.contains(&view.id);
            self.fields.iter().any(|field| {
                mask.sees(field.surface.entity, field.layers)
                    && effective_distance(&field.surface.component.settings, reflection, None)
                        .is_some()
            })
        })
    }

    fn shadow_caster_bounds(&self, view: &ExtractedView, visit: &mut dyn FnMut(Aabb3d)) {
        let Some(mask) = self.views.get(&view.id) else {
            return;
        };
        for field in self
            .fields
            .iter()
            .filter(|field| mask.sees(field.surface.entity, field.layers))
        {
            let settings = &field.surface.component.settings;
            let Some(distance) =
                effective_distance(settings, self.reflections.contains(&view.id), Some(0))
            else {
                continue;
            };
            if let Some(bounds) = field.resolve(mask).bounds() {
                let extent = Vec3::splat(distance + blade_reach(settings));
                if let Some(bounds) = Aabb3d::new(bounds.min() - extent, bounds.max() + extent) {
                    visit(bounds);
                }
            }
        }
    }

    fn prepare_depth_prepass(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let view = board.attachments();
        self.prepare_blades(view, gpu, board, false, None)?;
        self.depth_draws.insert(view.view.id, self.draws.clone());
        Ok(())
    }

    fn depth_prepass(
        &mut self,
        pass: &mut wgpu::RenderPass<'_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.draw(pass, board)
    }

    fn shadow_stability(
        &self,
        cascade: &RenderFeature3dShadowCasterView<'_>,
    ) -> nara_render_3d::ShadowStability {
        let Some(mask) = self.views.get(&cascade.camera.view.id) else {
            return nara_render_3d::ShadowStability::Inactive;
        };
        let reflection = self.reflections.contains(&cascade.camera.view.id);
        let active = self.fields.iter().any(|field| {
            mask.sees(field.surface.entity, field.layers)
                && effective_distance(
                    &field.surface.component.settings,
                    reflection,
                    Some(cascade.cascade_index as u32),
                )
                .is_some()
        });
        if active {
            nara_render_3d::ShadowStability::Dynamic
        } else {
            nara_render_3d::ShadowStability::Inactive
        }
    }

    fn prepare_shadow_cascade(
        &mut self,
        cascade: &RenderFeature3dShadowCasterView<'_>,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.prepare_blades(
            &shadow_view(cascade),
            gpu,
            board,
            false,
            Some(cascade.cascade_index as u32),
        )
    }

    fn shadow_cascade(
        &mut self,
        _cascade: &RenderFeature3dShadowCasterView<'_>,
        pass: &mut wgpu::RenderPass<'_>,
        _board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        if !self.draws.is_empty() {
            self.record_blades(pass);
        }
        Ok(())
    }

    fn prepare(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let view = board.attachments();
        let Some(draws) = self.depth_draws.remove(&view.view.id) else {
            return self.prepare_blades(view, gpu, board, true, None);
        };
        if !draws.is_empty()
            && let Some(state) = &self.gpu
        {
            let mask = board.get::<nara_render_3d::ProjectedLightMask>().copied();
            state.refresh_view(gpu, draws.clone(), view, mask)?;
        }
        self.draws = draws;
        self.prepare_pipeline(view, gpu, board, true, false)
    }

    fn draw(
        &mut self,
        pass: &mut wgpu::RenderPass<'_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let view = board.attachments();
        if let Some(group) = view.scene_lighting_group {
            pass.set_bind_group(3, group, &[]);
        }
        self.record_blades(pass);
        Ok(())
    }

    fn prepare_surface_output(
        &mut self,
        output: nara_render_3d::FeatureSurfaceOutputs,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        view: &RenderFeature3dView<'_>,
    ) -> Result<(), WgpuRenderError> {
        if output != nara_render_3d::FeatureSurfaceOutputs::Velocity || view.temporal.reset_geometry
        {
            return Ok(());
        }
        if let Some(draws) = self.velocity_draws.get(&view.view.id)
            && let Some(state) = &mut self.gpu
        {
            state.admit_draw(gpu.gpu_context(), view, BladePass::Velocity)?;
            self.pipeline = Some(state.pipeline(gpu.device(), view, BladePass::Velocity));
            gpu.record_draw_calls(draws.len());
        }
        Ok(())
    }

    fn draw_surface_output(
        &mut self,
        output: nara_render_3d::FeatureSurfaceOutputs,
        pass: &mut wgpu::RenderPass<'_>,
        view: &RenderFeature3dView<'_>,
    ) -> Result<(), WgpuRenderError> {
        if output == nara_render_3d::FeatureSurfaceOutputs::Velocity
            && !view.temporal.reset_geometry
            && let Some(draws) = self.velocity_draws.get(&view.view.id).cloned()
            && let Some(state) = &self.gpu
        {
            state.draw(pass, draws, true, self.pipeline.as_ref(), None);
        }
        Ok(())
    }

    fn clear_caches(&mut self) {
        self.heightfield_buffers.clear();
        self.recording_stamp = None;
        self.next_slot = 0;
        self.draws = 0..0;
        self.depth_draws.clear();
        self.velocity_draws.clear();
        self.field_trails.clear();
        self.pending_trails.clear();
        self.pipeline = None;
        self.coverage_pipeline = None;
        if let Some(gpu) = self.gpu.take() {
            self.previous_budget.park(gpu.epoch, gpu.budget);
        }
        self.lighting = None;
        if let Some(mut trail) = self.owned_trail() {
            trail.clear_caches();
        }
    }
}

impl FoliageFeature3d {
    pub(crate) fn with_heightfield_buffers(heightfield_buffers: SharedHeightfieldBuffers) -> Self {
        Self {
            heightfield_buffers,
            ..Self::default()
        }
    }

    /// Registers both the private submission-level `PreVisibility` trail producer and this
    /// foliage renderer on `pass`, ensuring CSM Shadow, Depth Prepass, and Color all sample
    /// the exact same trail generation.
    pub fn register(mut self, pass: &mut Gpu3dPass) {
        pass.register_feature(self.delegate_trail());
        pass.register_feature(self);
    }

    fn delegate_trail(&mut self) -> FoliageTrailPreVisibility {
        self.trail_producer_registered = true;
        FoliageTrailPreVisibility::new(Arc::clone(&self.trail))
    }

    // Count each submission once, including when there are no fields or 3D views.
    // Planning snapshots do not have a submission ID.
    fn begin_recording_submission(&mut self) {
        let same_submission = match self.stamp.and_then(|stamp| stamp.submission_id) {
            Some(id) => self.recording_stamp.and_then(|stamp| stamp.submission_id) == Some(id),
            None => self.recording_stamp == self.stamp,
        };
        if !same_submission {
            self.recording_stamp = self.stamp;
            self.next_slot = 0;
            self.clock.begin();
        }
    }

    fn prepare_blades(
        &mut self,
        view: &RenderFeature3dView<'_>,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &nara_render_3d::ViewBlackboard<'_, '_>,
        color: bool,
        cascade: Option<u32>,
    ) -> Result<(), WgpuRenderError> {
        let shadow = cascade.is_some();
        let reflection = self.reflections.contains(&view.view.id);
        self.begin_recording_submission();
        self.pipeline = None;
        self.coverage_pipeline = None;
        self.lighting = None;
        self.draws = self.next_slot..self.next_slot;

        // If the dedicated PreVisibility producer wasn't separately installed on this pass,
        // execute pending trail updates once per submission before CSM/Depth/Color so all
        // passes still sample the exact same generation.
        let Some(mask) = self.views.get(&view.view.id) else {
            return Ok(());
        };
        {
            let mut trail = self.trail.checkout();
            if !self.trail_producer_registered {
                trail.record_pending(gpu, Some(view.view.id))?;
            }
            let supports_gpu_trail = trail.supports_gpu_trail()
                && gpu
                    .gpu_context()
                    .capabilities()
                    .supports_compute_storage_textures();
            let entries = &mut self.field_trails;
            entries.clear();
            for (index, field) in self.fields.iter().enumerate() {
                if !mask.sees(field.surface.entity, field.layers) {
                    continue;
                }
                let Some(distance) =
                    effective_distance(&field.surface.component.settings, reflection, cascade)
                else {
                    continue;
                };
                let binding =
                    trail.sample_binding_for_field(gpu, view.view.id, field.resolve(mask))?;
                let use_live_only =
                    field.surface.component.settings.trail_enabled && supports_gpu_trail;
                entries.push((index, distance, use_live_only, binding));
            }
        }

        self.uniforms.clear();
        self.pending.clear();
        let pending_trails = &mut self.pending_trails;
        pending_trails.clear();
        let device_capacity = FoliageGpu::blade_limit(gpu.device());
        let wind = crate::gpu::required_wind(board.get::<nara_render_3d::WindField3d>())?;
        let light_mask = board.get::<nara_render_3d::ProjectedLightMask>().copied();
        for (index, distance, use_live_only, trail_binding) in self.field_trails.drain(..) {
            let field = self.fields[index].resolve(mask);
            if let Some(uniform) = FoliageUniform::new(
                field.surface,
                field.terrain,
                view,
                distance,
                self.elapsed,
                (device_capacity, wind, light_mask, &trail_binding),
            ) {
                self.uniforms.push(uniform);
                self.pending.push(index);
                pending_trails.push((use_live_only, trail_binding));
            }
        }
        if self.uniforms.is_empty() {
            return Ok(());
        }
        let shadow_proj =
            shadow.then_some((view.raster_relative_world_to_clip, view.raster_origin()));
        // Deduplicate interactor selection per frame on CPU, while keying persistent GPU
        // interactor buffers by dense per-view slot index so continuous margin/height
        // animation (e.g. seasonal growth) never allocates new GPU buffers or bind groups.
        let selections = &mut self.selections;
        selections.clear();
        let selection_ranges = &mut self.selection_ranges;
        selection_ranges.clear();
        let offsets = &mut self.offsets;
        offsets.clear();
        let uniform_len = std::mem::size_of_val(self.uniforms.as_slice());
        self.upload_bytes.clear();
        self.upload_bytes.resize(uniform_len, 0);
        for ((uniform, &index), (live, _)) in self
            .uniforms
            .iter_mut()
            .zip(&self.pending)
            .zip(pending_trails.iter())
        {
            let layers = interaction_layers(mask.layers(), self.fields[index].layers);
            let field = self.fields[index].resolve(mask);
            let settings = &field.surface.component.settings;
            let margin = foliage_envelope(settings).reach(settings, 0.97);
            let key = (*live, layers, margin.to_bits(), field.surface.entity);
            let (slot_index, count) = *selections.entry(key).or_insert_with(|| {
                let selection = self.footprints.select_mode(
                    view.view,
                    layers,
                    shadow_proj,
                    margin,
                    !*live,
                    field.bounds(),
                );
                let start = self.upload_bytes.len() as u64;
                for mut row in selection.rows().iter().copied() {
                    for (value, origin) in row
                        .position_radius
                        .iter_mut()
                        .zip(view.raster_origin().to_array())
                    {
                        *value -= origin;
                    }
                    self.upload_bytes
                        .extend_from_slice(bytemuck::bytes_of(&row));
                }
                let slot_index = selection_ranges.len();
                selection_ranges.push(start..self.upload_bytes.len() as u64);
                (slot_index, selection.rows().len() as u32)
            });
            uniform.set_interactor_count(count);
            offsets.push(slot_index);
        }
        let uniforms = bytemuck::cast_slice(&self.uniforms);
        self.upload_bytes[..uniform_len].copy_from_slice(uniforms);
        let min_pad = uniforms.len() + MAX_WORLD_INTERACTORS * size_of::<GpuWorldInteractor3d>();
        if self.upload_bytes.len() < min_pad {
            self.upload_bytes.resize(min_pad, 0);
        }
        let upload = gpu.upload_buffer(
            "nara_foliage3d_uniforms",
            wgpu::BufferUsages::COPY_SRC,
            &self.upload_bytes,
        )?;
        if self
            .gpu
            .as_ref()
            .is_none_or(|state| state.epoch != gpu.gpu_context().epoch())
        {
            let state = FoliageGpu::new(
                gpu.gpu_context(),
                self.heightfield_buffers.clone(),
                &mut self.previous_budget,
                self.blade_budget,
            )?;
            self.gpu = Some(state);
        }
        let state = self.gpu.as_mut().expect("initialized foliage");
        state.budget.set_limit(self.blade_budget);
        for (slot_index, range) in selection_ranges.drain(..).enumerate() {
            state.prepare_motion_buffers(
                gpu,
                (view.view.id, shadow, slot_index),
                &upload,
                range,
            )?;
        }
        for (ordinal, ((&index, uniform), (_, trail_binding))) in self
            .pending
            .iter()
            .zip(&self.uniforms)
            .zip(pending_trails.drain(..))
            .enumerate()
        {
            let field = self.fields[index].resolve(mask);
            let splats = &field.surface.component.heightfield;
            let clipmap = field.terrain;
            let heights = clipmap.map_or(splats, |terrain| &terrain.heightfield);
            let terrain_material = clipmap.map(|terrain| terrain.material.as_ref());
            let needs_coverage = uniform.has_non_grass_species();
            let motion = state.prepare_motion_binding(
                gpu,
                (view.view.id, shadow, offsets[ordinal]),
                wind,
                &trail_binding,
            );
            state.prepare_draw(
                gpu,
                self.next_slot,
                [heights, splats],
                terrain_material,
                needs_coverage,
                motion,
                uniform,
                (&upload, (ordinal * size_of::<FoliageUniform>()) as u64),
            )?;
            self.next_slot += 1;
        }
        self.draws.end = self.next_slot;
        self.prepare_pipeline(view, gpu, board, color, shadow)
    }

    fn prepare_pipeline(
        &mut self,
        view: &RenderFeature3dView<'_>,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &nara_render_3d::ViewBlackboard<'_, '_>,
        color: bool,
        shadow: bool,
    ) -> Result<(), WgpuRenderError> {
        self.pipeline = None;
        self.coverage_pipeline = None;
        self.lighting = None;
        if self.draws.is_empty() {
            return Ok(());
        }
        let state = self
            .gpu
            .as_mut()
            .expect("prepared foliage has resident blades");
        let plain = if color {
            self.draws.len()
        } else {
            state.plain_count(self.draws.clone())
        };
        let count = if shadow { self.draws.len() } else { plain };
        if count == 0 {
            return Ok(());
        }
        if plain > 0 {
            let pass = if color {
                BladePass::Color(gpu.scene_lighting_layout().ok_or(
                    WgpuRenderError::InvalidTarget(
                        "FoliageFeature3d requires the scene lighting layout",
                    ),
                )?)
            } else if shadow {
                BladePass::Shadow { coverage: false }
            } else {
                BladePass::Depth
            };
            state.admit_draw(gpu.gpu_context(), view, pass)?;
            self.pipeline = Some(state.pipeline(gpu.device(), view, pass));
        }
        if shadow && plain < self.draws.len() {
            let pass = BladePass::Shadow { coverage: true };
            state.admit_draw(gpu.gpu_context(), view, pass)?;
            self.coverage_pipeline = Some(state.pipeline(gpu.device(), view, pass));
        }
        if color {
            self.lighting = Some(state.lighting.prepare(gpu, view, board)?);
            self.velocity_draws.insert(view.view.id, self.draws.clone());
        }
        gpu.record_draw_calls(count);
        Ok(())
    }

    fn record_blades(&self, pass: &mut wgpu::RenderPass<'_>) {
        let Some(state) = &self.gpu else {
            return;
        };
        if self.pipeline.is_none() && self.coverage_pipeline.is_none() {
            return;
        }
        if let Some(lighting) = &self.lighting {
            pass.set_bind_group(1, lighting, &[]);
        }
        state.draw(
            pass,
            self.draws.clone(),
            self.lighting.is_some(),
            self.pipeline.as_ref(),
            self.coverage_pipeline.as_ref(),
        );
    }
}

fn effective_distance(
    settings: &FoliageSettings3d,
    reflection: bool,
    cascade: Option<u32>,
) -> Option<f32> {
    let mut distance = view_distance(settings);
    if reflection {
        let scale = finite(settings.reflection_distance_scale, 0.45);
        if scale <= 0.0 {
            return None;
        }
        distance = (distance * scale).clamp(0.1, 100_000.0);
    }
    if let Some(index) = cascade {
        if !settings.cast_shadows || index > settings.shadow_max_cascade {
            return None;
        }
        distance = finite(settings.shadow_distance.unwrap_or(24.0), 24.0)
            .clamp(0.1, distance.min(view_distance(settings)));
    }
    Some(distance)
}

fn blade_reach(settings: &FoliageSettings3d) -> f32 {
    let env = foliage_envelope(settings);
    env.reach(settings, 1.5)
}

#[test]
fn paired_foliage_delegates_trail_lifecycle_to_pre_visibility() {
    let mut renderer = FoliageFeature3d::default();
    assert!(renderer.owned_trail().is_some());
    let mut producer = renderer.delegate_trail();
    assert!(renderer.owned_trail().is_none());
    // Use a capability change as an observable write to the shared trail state.
    let restricted = nara_render_core::gpu::GpuCapabilitiesSummary {
        tier: nara_render_core::gpu::GpuFeatureTier::FullCompute,
        compute_shaders: true,
        storage_buffers: true,
        storage_textures: false,
        max_storage_textures_per_shader_stage: 0,
        msaa_4x: false,
        timestamp_queries: false,
        material_submission: Default::default(),
    };
    assert!(renderer.trail.checkout().supports_gpu_trail());
    renderer.prepare_device(restricted, wgpu::Backend::Metal);
    assert!(renderer.trail.checkout().supports_gpu_trail());
    producer.prepare_device(restricted, wgpu::Backend::Metal);
    assert!(!renderer.trail.checkout().supports_gpu_trail());
}
