mod gpu;
mod interactions;

use std::{collections::HashMap, ops::Range, sync::Arc};

use nara_app::VirtualTime;
use nara_core::{Aabb3d, Vec3};
use nara_ecs::{
    Entity, World,
    bevy_ecs::{query::QueryState, world::WorldId},
};
use nara_render_3d::{
    RenderFeature3d, RenderFeature3dPrepare, RenderFeature3dShadowCasterView, RenderFeature3dView,
};
use nara_render_core::{
    ExtractedView, RenderFramePacket, RenderPresentationStamp, RenderViewId, ViewDimension,
    gpu::WgpuRenderError,
};
use nara_render_data::RenderLayers;
use nara_render_data_3d::FoliageSettings3d;
use nara_scene::spatial::{GlobalTransform, InheritedVisibility};

use crate::{
    GpuWorldInteractor3d, Heightfield3dAsset, MAX_WORLD_INTERACTORS, Terrain3d,
    clipmap::{effective_ring_count, ring_resolution},
    gpu::{Surface, finite, shadow_view},
    heightfield::SharedHeightfieldBuffers,
};
use gpu::{FoliageGpu, FoliageUniform};
use interactions::FootprintTrail;

use super::{FoliageField3d, view_distance};

type FieldQuery = (
    Entity,
    &'static FoliageField3d,
    &'static GlobalTransform,
    &'static InheritedVisibility,
);
type TerrainQuery = (
    &'static Terrain3d,
    &'static GlobalTransform,
    &'static InheritedVisibility,
);

struct TerrainClipmap {
    heightfield: Arc<Heightfield3dAsset>,
    resolution: u32,
    rings: usize,
    layers: RenderLayers,
}

impl From<&Terrain3d> for TerrainClipmap {
    fn from(terrain: &Terrain3d) -> Self {
        let resolution = ring_resolution(terrain.settings.ring_grid_resolution);
        Self {
            heightfield: Arc::clone(&terrain.heightfield),
            resolution,
            rings: effective_ring_count(
                &terrain.heightfield,
                resolution,
                terrain.settings.lod_rings,
            ),
            layers: terrain.settings.render_layers,
        }
    }
}

struct ExtractedField {
    surface: Surface<FoliageField3d>,
    layers: RenderLayers,
    terrain: Option<TerrainClipmap>,
}

impl ExtractedField {
    fn clipmap(&self, mask: RenderLayers) -> Option<&TerrainClipmap> {
        self.terrain
            .as_ref()
            .filter(|terrain| mask.intersects(terrain.layers))
    }
}

/// Computes and draws visible grass in the stock 3D opaque pass.
#[derive(Default)]
pub struct FoliageFeature3d {
    compute_unavailable: bool,
    query: Option<(WorldId, QueryState<FieldQuery>)>,
    terrains: Option<(WorldId, QueryState<TerrainQuery>)>,
    heightfield_buffers: SharedHeightfieldBuffers,
    fields: Vec<ExtractedField>,
    uniforms: Vec<FoliageUniform>,
    upload_bytes: Vec<u8>,
    pending: Vec<usize>,
    views: HashMap<RenderViewId, nara_render_3d::ViewVisibility>,
    reflections: std::collections::HashSet<RenderViewId>,
    elapsed: f64,
    footprints: FootprintTrail,
    stamp: Option<RenderPresentationStamp>,
    recording_stamp: Option<RenderPresentationStamp>,
    next_slot: usize,
    draws: Range<usize>,
    depth_draws: HashMap<RenderViewId, Range<usize>>,
    pipeline: Option<wgpu::RenderPipeline>,
    lighting: Option<wgpu::BindGroup>,
    gpu: Option<FoliageGpu>,
}

impl RenderFeature3d for FoliageFeature3d {
    fn prepare_device(
        &mut self,
        capabilities: nara_render_core::gpu::GpuCapabilitiesSummary,
        _backend: wgpu::Backend,
    ) {
        self.compute_unavailable = !capabilities.supports_compute();
    }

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
                | nara_render_3d::FeatureFlags::CAST_SHADOWS,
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
                    let terrain = self.terrains.as_ref().and_then(|(_, query)| {
                        let (terrain, pose, visibility) = query
                            .get_manual(world, field.terrain.unwrap_or(entity))
                            .ok()?;
                        if !visibility.get() {
                            return None;
                        }
                        let pose = world
                            .get_resource::<nara_render_data::CameraPresentationPoses>()
                            .map_or_else(
                                || pose.affine(),
                                |poses| poses.resolve(field.terrain.unwrap_or(entity), pose),
                            );
                        let surface = Surface::new(entity, field.clone(), pose)?;
                        Some((surface, TerrainClipmap::from(terrain)))
                    });
                    let (surface, terrain) = match terrain {
                        Some((surface, terrain)) => (surface, Some(terrain)),
                        None => (
                            Surface::new(
                                entity,
                                field.clone(),
                                world
                                    .get_resource::<nara_render_data::CameraPresentationPoses>()
                                    .map_or_else(
                                        || transform.affine(),
                                        |poses| poses.resolve(entity, transform),
                                    ),
                            )?,
                            None,
                        ),
                    };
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
        self.stamp = frames.first().map(|frame| frame.presentation_stamp());
        self.draws = 0..0;
        self.depth_draws.clear();
        self.pipeline = None;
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
            self.footprints.extract(world, time);
        }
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
            let terrain = field
                .clipmap(mask.layers())
                .map_or(&field.surface.component.heightfield, |clipmap| {
                    &clipmap.heightfield
                });
            let half = terrain.size() * 0.5;
            let (low, high) = terrain.height_range();
            if let Some(bounds) = Aabb3d::new(
                Vec3::new(-half.x, low, -half.y),
                Vec3::new(half.x, high, half.y),
            )
            .and_then(|bounds| bounds.transformed(field.surface.world_from_local))
            {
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
        cascade: &RenderFeature3dShadowCasterView<'_>,
        pass: &mut wgpu::RenderPass<'_>,
        _board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        if !self.draws.is_empty() {
            self.record_blades(pass, cascade.camera.view.id, true);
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
        self.record_blades(pass, view.view.id, false);
        Ok(())
    }

    fn clear_caches(&mut self) {
        self.heightfield_buffers.clear();
        self.stamp = None;
        self.recording_stamp = None;
        self.next_slot = 0;
        self.draws = 0..0;
        self.depth_draws.clear();
        self.pipeline = None;
        self.gpu = None;
        self.lighting = None;
    }
}

impl FoliageFeature3d {
    pub(crate) fn with_heightfield_buffers(heightfield_buffers: SharedHeightfieldBuffers) -> Self {
        Self {
            heightfield_buffers,
            ..Self::default()
        }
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
            if let Some(state) = &mut self.gpu {
                state.begin_submission();
            }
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
        self.lighting = None;
        self.draws = self.next_slot..self.next_slot;
        let Some(mask) = self.views.get(&view.view.id) else {
            return Ok(());
        };
        self.uniforms.clear();
        self.pending.clear();
        let device_capacity = FoliageGpu::blade_limit(gpu.device());
        let wind = board
            .get::<nara_render_3d::WindField3d>()
            .expect("view wind field");
        let light_mask = board.get::<nara_render_3d::ProjectedLightMask>().copied();
        for (index, field) in self.fields.iter().enumerate() {
            if !mask.sees(field.surface.entity, field.layers) {
                continue;
            }
            let Some(distance) =
                effective_distance(&field.surface.component.settings, reflection, cascade)
            else {
                continue;
            };
            if let Some(uniform) = FoliageUniform::new(
                &field.surface,
                field.clipmap(mask.layers()),
                view,
                distance,
                self.elapsed,
                (device_capacity, wind, light_mask),
            ) {
                self.uniforms.push(uniform);
                self.pending.push(index);
            }
        }
        if self.uniforms.is_empty() {
            return Ok(());
        }
        let margin = self
            .uniforms
            .iter()
            .map(FoliageUniform::interactor_margin)
            .fold(0.0, f32::max);
        let selection = self.footprints.select(
            view.view,
            mask.layers(),
            shadow.then_some((view.raster_relative_world_to_clip, view.raster_origin())),
            margin,
        );
        for uniform in &mut self.uniforms {
            uniform.set_interactor_count(selection.rows().len() as u32);
        }
        let uniforms = bytemuck::cast_slice(&self.uniforms);
        let rows = bytemuck::cast_slice(selection.rows());
        let offset = uniforms.len();
        let end = offset + rows.len();
        let interactor_range = (!rows.is_empty()).then_some(offset as u64..end as u64);
        // Keep each slab's capacity stable as contacts move between frusta.
        self.upload_bytes.clear();
        self.upload_bytes.extend_from_slice(uniforms);
        self.upload_bytes.extend_from_slice(rows);
        self.upload_bytes.resize(
            offset + MAX_WORLD_INTERACTORS * size_of::<GpuWorldInteractor3d>(),
            0,
        );
        let upload = gpu.upload_buffer(
            "nara_foliage3d_uniforms",
            wgpu::BufferUsages::COPY_SRC,
            &self.upload_bytes,
        )?;
        let state = self.gpu.get_or_insert_with(|| {
            FoliageGpu::new(gpu.gpu_context(), self.heightfield_buffers.clone())
        });
        state.prepare_motion(
            gpu,
            view,
            shadow,
            wind,
            interactor_range.map(|range| (&upload, range)),
        );
        for (ordinal, (&index, uniform)) in self.pending.iter().zip(&self.uniforms).enumerate() {
            let field = &self.fields[index];
            let splats = &field.surface.component.heightfield;
            let heights = field
                .clipmap(mask.layers())
                .map_or(splats, |terrain| &terrain.heightfield);
            state.prepare_draw(
                gpu,
                self.next_slot,
                [heights, splats],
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
        self.lighting = None;
        if self.draws.is_empty() {
            return Ok(());
        }
        let state = self
            .gpu
            .as_mut()
            .expect("prepared foliage has resident blades");
        let scene_lighting = if color {
            Some(
                gpu.scene_lighting_layout()
                    .ok_or(WgpuRenderError::InvalidTarget(
                        "FoliageFeature3d requires the scene lighting layout",
                    ))?,
            )
        } else {
            None
        };
        self.pipeline = Some(state.pipeline(gpu.device(), view, scene_lighting, shadow));
        if color {
            self.lighting = Some(state.lighting.prepare(gpu, view, board)?);
        }
        gpu.record_draw_calls(self.draws.len());
        Ok(())
    }

    fn record_blades(&self, pass: &mut wgpu::RenderPass<'_>, view: RenderViewId, shadow: bool) {
        if let (Some(pipeline), Some(state)) = (&self.pipeline, &self.gpu) {
            pass.set_pipeline(pipeline);
            if let Some(lighting) = &self.lighting {
                pass.set_bind_group(1, lighting, &[]);
            }
            state.draw(pass, view, shadow, self.draws.clone());
        }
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
    let minimum = finite(settings.blade_height_min, 0.38).clamp(0.01, 64.0);
    let height = finite(settings.blade_height_max, 0.85).clamp(minimum, 64.0);
    let width = finite(settings.blade_width, 0.07).clamp(0.002, 16.0);
    let bend = finite(settings.wind_strength, 0.30).clamp(0.0, 1.5) + 0.31;
    height * (1.0 + bend.max(1.5)) + 1.27 * width
}
