use crate::gpu::volume_noise::WorldVolumeNoise;
use nara_render_3d::{
    EffectPsoContext3d, EffectPsoOwnerId, EffectPsoPassKind, EffectPsoRecipeKey3d, EffectPsoView3d,
    PsoPrewarmOutcome,
};
use nara_render_core::gpu::GpuAllocationId;
use std::collections::HashMap;

use crate::shader::builtin::{
    CLOUDS_3D, CLOUDS_3D_PROJECT_SHADOW_WORKGROUP_SIZE,
    CLOUDS_NOISE_3D_GENERATE_WEATHER_WORKGROUP_SIZE, dispatch,
};
use bytemuck::{Pod, Zeroable};
use nara_core::{Vec2, Vec3};
use nara_ecs::{EntityRef, QueryState, World, bevy_ecs::world::WorldId};
use nara_render_3d::{
    DirectionalLight, ProjectedLightMask, RenderFeature3d, RenderFeature3dPrepare,
    RenderFeature3dView, WindField3d,
};
use nara_render_core::{
    Extent2d, ExtractedView, RenderFramePacket, RenderPresentationStamp, RenderTarget,
    RenderViewId,
    gpu::{PooledTextureDescriptor, ViewHistory, WgpuRenderError},
};
use nara_render_data::RenderLayers;
use nara_render_data_3d::DayNightSample;
use nara_scene::spatial::{GlobalTransform, InheritedVisibility, WorldOriginOffset3d};
use nara_scene::{WindPhase3d, WorldWind3d};

use crate::gpu::{
    ComponentQuery, GpuInitialization, VolumeAtmospheres, VolumeInputs, VolumePass,
    VolumePipelines, VolumeStage, VolumeView, VolumeWind, bounded_celestial_radiance,
    camera_position, copy_uniform, repeat_linear_sampler, rgb, sampler_entry, sampler_layout,
    shader_module, single_group_compute, texture_entry, texture_layout, uniform_entry,
    virtual_elapsed, volume_extent, volume_texture, volume_wind,
};
mod authored;
#[cfg(test)]
#[path = "../../tests/unit/clouds.rs"]
mod tests;
use authored::{AuthoredClouds, CloudIdentity, HeroUniform, MAX_HEROES, Weather};

/// A world-wide cloud layer. The enabled layer with the lowest entity index is used.
pub use nara_render_data_3d::VolumetricClouds3d;

mod gpu;
mod shadows;
mod uniform;
#[cfg(test)]
pub(crate) use gpu::raymarch_inputs;
use gpu::{CloudGpu, CloudPipelines, admit_cloud, admit_cloud_pass};
use shadows::CloudShadowProjections;
use uniform::CloudUniform;
#[cfg(test)]
use uniform::hero_tiles;
const CLOUD_LABEL: &str = "nara_volumetric_clouds";
const CLOUD_HISTORY: [&str; 2] = [
    "nara.world3d.clouds.history",
    "nara.world3d.clouds.geometry",
];
const NOISE_LABEL: &str = "nara_clouds_noise";
const WEATHER_SIZE: u32 = 128;
const SHADOW_SIZE: u32 = 256;
const SHADOW_EXTENT: Extent2d = Extent2d {
    width: SHADOW_SIZE,
    height: SHADOW_SIZE,
};

const OWNER: EffectPsoOwnerId = EffectPsoOwnerId("nara.world.clouds");
pub(crate) const REFLECTION_OWNER: EffectPsoOwnerId =
    EffectPsoOwnerId("nara.world.clouds.reflection");
const SHADOW: u64 = 0;
const RAYMARCH: u64 = 1;
const RESOLVE: u64 = 2;
const COMPOSITE: u64 = 3;

/// Per-view optical coefficients published by the selected fog volume.
#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Pod, Zeroable)]
pub(crate) struct AerialMedium {
    extinction: [f32; 4],
    horizon: [f32; 4],
}

struct CloudSample {
    aerial: AerialMedium,
    identity: CloudIdentity,
    advection: [f64; 2],
}

impl CloudSample {
    fn displacement_since(&self, previous: &Self) -> Option<Vec2> {
        let offset = Vec2::new(
            (self.advection[0] - previous.advection[0]) as f32,
            (self.advection[1] - previous.advection[1]) as f32,
        );
        (self.aerial == previous.aerial && self.identity == previous.identity && offset.is_finite())
            .then_some(offset)
    }
}

/// Raymarches and composites [`VolumetricClouds3d`] after transparent draws.
#[derive(Default)]
pub struct VolumetricCloudsFeature3d {
    shadow_only: bool,
    compute_unavailable: bool,
    query: ComponentQuery<VolumetricClouds3d>,
    config: Option<VolumetricClouds3d>,
    authored: AuthoredClouds,
    atmospheres: VolumeAtmospheres,
    shadows: CloudShadowProjections,
    history: ViewHistory<CloudSample>,
    versions: nara_render_3d::ProducerHistory3d<CloudSample>,
    // The retirement callback distinguishes replaced presentations of the same image.
    presentations: HashMap<RenderViewId, (RenderTarget, RenderPresentationStamp)>,
    reflections: std::collections::HashSet<RenderViewId>,
    world: Option<WorldId>,
    origin: WorldOriginOffset3d,
    elapsed: f64,
    shared: WorldVolumeNoise,
    gpu: Option<CloudGpu>,
    pipelines: Option<CloudPipelines>,
}

impl VolumetricCloudsFeature3d {
    fn owner(&self) -> EffectPsoOwnerId {
        if self.shadow_only {
            REFLECTION_OWNER
        } else {
            OWNER
        }
    }
    pub(crate) fn reflection_projector(shared: WorldVolumeNoise) -> Self {
        Self {
            shadow_only: true,
            ..Self::with_noise(shared)
        }
    }
    pub(crate) fn clear_reflection_views(&mut self) {
        self.reflections.clear();
        self.shadows.views.clear();
        self.config = None;
    }
    fn recipes(&self, view: &EffectPsoView3d, out: &mut Vec<EffectPsoRecipeKey3d>, shadow: bool) {
        if self.compute_unavailable {
            return;
        }
        self.shared.collect(out, true);
        let fixed = EffectPsoView3d {
            color_format: wgpu::TextureFormat::Rgba16Float,
            depth_format: None,
            sample_count: 1,
        };
        for variant in [SHADOW, RAYMARCH, RESOLVE, COMPOSITE] {
            if (self.shadow_only && variant != SHADOW)
                || (variant == SHADOW && !shadow)
                || (variant == COMPOSITE && view.depth_format.is_none())
            {
                continue;
            }
            let (pass, view) = if variant == COMPOSITE {
                (EffectPsoPassKind::AfterTransparent, *view)
            } else {
                (EffectPsoPassKind::Compute, fixed)
            };
            let key = EffectPsoRecipeKey3d {
                owner: self.owner(),
                pass,
                variant,
                view,
            };
            if !out.contains(&key) {
                out.push(key);
            }
        }
    }
    fn config_for(
        world: &World,
        query: &mut ComponentQuery<VolumetricClouds3d>,
        authored: &AuthoredClouds,
    ) -> Option<VolumetricClouds3d> {
        query
            .first_enabled(world, |_, clouds| clouds.enabled)
            .map(|(_, settings)| settings.sanitized())
            .map(|mut clouds| {
                if clouds.coverage == 0.0 && authored.weather.is_none() {
                    clouds.density = 0.0;
                }
                clouds
            })
            .or_else(|| {
                authored.has_candidates().then(|| VolumetricClouds3d {
                    coverage: 0.0,
                    density: 0.0,
                    ..Default::default()
                })
            })
    }
    pub(crate) fn with_noise(shared: WorldVolumeNoise) -> Self {
        Self {
            shared,
            ..Default::default()
        }
    }

    /// Returns the number of eligible hero clouds omitted from the view's eight GPU slots.
    #[must_use]
    pub fn hero_cloud_overflow(&self, view: RenderViewId) -> usize {
        self.authored.overflow(view)
    }
}

impl RenderFeature3d for VolumetricCloudsFeature3d {
    fn name(&self) -> &'static str {
        "world.clouds"
    }

    fn history_hook(&mut self) -> Option<&mut dyn nara_render_core::gpu::HistoryHook> {
        Some(&mut self.versions)
    }
    fn collect_pso_recipes(&self, view: &EffectPsoView3d, out: &mut Vec<EffectPsoRecipeKey3d>) {
        if self.config.is_some() && (!self.shadow_only || !self.shadows.views.is_empty()) {
            self.recipes(view, out, !self.shadows.views.is_empty());
        }
    }
    fn prewarm_pso(
        &mut self,
        ctx: &EffectPsoContext3d<'_>,
        key: &EffectPsoRecipeKey3d,
    ) -> PsoPrewarmOutcome {
        use PsoPrewarmOutcome::*;
        if key.owner != self.owner() {
            return self.shared.prewarm(ctx, key);
        }
        if self.shadow_only && key.variant != SHADOW {
            return Unsupported;
        }
        let stage = match (key.pass, key.variant) {
            (EffectPsoPassKind::Compute, SHADOW) => None,
            (EffectPsoPassKind::Compute, RAYMARCH) => Some(VolumeStage::Raymarch),
            (EffectPsoPassKind::Compute, RESOLVE) => Some(VolumeStage::Resolve),
            (EffectPsoPassKind::AfterTransparent, COMPOSITE) => {
                let Some(target) = crate::gpu::PipelineKey::effect(key.view) else {
                    return Unsupported;
                };
                Some(VolumeStage::Composite(target))
            }
            _ => return Unsupported,
        };
        if self
            .pipelines
            .as_ref()
            .is_some_and(|p| p.device != *ctx.device)
        {
            self.clear_caches();
        }
        let resident = match &stage {
            None => self.pipelines.as_ref().is_some_and(|p| p.shadow.is_some()),
            Some(stage) => {
                if let Some(pass) = self.gpu.as_mut().and_then(|gpu| gpu.pass.as_mut()) {
                    match stage {
                        VolumeStage::Composite(k) => pass.composite().resident(*k),
                        _ => true,
                    }
                } else {
                    self.pipelines
                        .as_ref()
                        .and_then(|p| p.volume.as_ref())
                        .is_some_and(|p| p.resident(stage))
                }
            }
        };
        if resident {
            return Resident { cache_hit: true };
        }
        if !ctx.allow_dispatch {
            return Pending;
        }
        if admit_cloud(ctx.device.into(), stage).is_err() {
            return Unsupported;
        }
        let pipelines = self
            .pipelines
            .get_or_insert_with(|| CloudPipelines::new(ctx.device));
        match stage {
            None => {
                pipelines.shadow(ctx.pipeline_cache);
            }
            Some(VolumeStage::Composite(k)) if self.gpu.is_some() => {
                let Some(pass) = self.gpu.as_mut().and_then(|state| state.pass.as_mut()) else {
                    return Unsupported;
                };
                pass.composite().pipeline(ctx.device, CLOUD_LABEL, k);
            }
            Some(stage) => {
                pipelines
                    .volume(ctx.pipeline_cache)
                    .ensure(ctx.device, ctx.pipeline_cache, stage)
            }
        }
        Resident { cache_hit: false }
    }
    fn pso_shader_fingerprint(&self) -> [u8; 32] {
        self.owner()
            .shader_fingerprint(&[CLOUDS_3D(), crate::shader::builtin::CLOUDS_NOISE_3D()])
    }

    fn prepare_device(
        &mut self,
        capabilities: nara_render_core::gpu::GpuCapabilitiesSummary,
        _backend: wgpu::Backend,
    ) {
        self.compute_unavailable = if self.shadow_only {
            !capabilities.supports_compute_storage_textures_count(1)
        } else {
            !VolumePass::supported(capabilities)
        };
    }

    fn descriptor(&self) -> nara_render_3d::FeatureDescriptor {
        nara_render_3d::FeatureDescriptor {
            flags: nara_render_3d::FeatureFlags::OPAQUE_DEPTH
                | nara_render_3d::FeatureFlags::WRITE_REACTIVE_MASK,
            shared_writes: &[nara_render_3d::FeatureTextureWrite {
                key: crate::CLOUD_LIGHT_MASK,
                hook: nara_render_3d::FeatureHook::Compute,
            }],
            ..nara_render_3d::FeatureDescriptor::new(
                nara_render_3d::RenderFeature3dStage::AfterTransparent,
            )
        }
    }

    fn begin_frame_extraction(
        &mut self,
        world: &World,
        frames: &[&RenderFramePacket],
        complete: bool,
    ) {
        if self.world.replace(world.id()) != Some(world.id()) {
            self.history = ViewHistory::default();
            self.versions = Default::default();
            self.presentations.clear();
        }
        let retained = |target| {
            world
                .get_resource::<nara_render_core::RenderImageTargets>()
                .is_some_and(|targets| targets.is_retained_target(target))
        };
        self.history.stage_retirements_retaining(
            |camera| world.get_entity(camera).is_ok(),
            frames,
            complete,
            retained,
        );
    }

    fn finish_frame_extraction(&mut self, submitted: bool) {
        if submitted {
            self.history.finish_retirements(true);
            self.presentations
                .retain(|id, _| self.history.submitted(*id).is_some());
        } else {
            self.history.abort();
        }
    }

    fn finish_target(&mut self, frame: &RenderFramePacket, submitted: bool) {
        if submitted
            && frame
                .image_registration()
                .is_some_and(|image| !image.is_live())
        {
            self.history.retire_target(frame.temporal_target(), None);
        } else {
            self.history.finish(frame, submitted);
        }
        if submitted {
            let target = frame.temporal_target();
            self.presentations
                .retain(|_, (previous, _)| *previous != target);
            for view in frame.views() {
                if self.history.submitted(view.id).is_some() {
                    self.presentations
                        .insert(view.id, (target, frame.presentation_stamp()));
                }
            }
        }
    }

    fn retire_targets(&mut self, retired: &dyn Fn(RenderTarget, RenderPresentationStamp) -> bool) {
        let targets: std::collections::HashSet<_> = self
            .presentations
            .values()
            .filter_map(|&(target, stamp)| retired(target, stamp).then_some(target))
            .collect();
        self.history
            .retire_matching(|target| targets.contains(&target));
        self.presentations
            .retain(|_, (target, _)| !targets.contains(target));
    }

    fn is_active_for_view(&self, view: &ExtractedView) -> bool {
        !self.reflections.contains(&view.id)
            && self.config.is_some_and(|clouds| {
                clouds.density > 0.0 || self.authored.has_view_heroes(view.id)
            })
    }

    fn scratch_texture(
        &self,
        view: &ExtractedView,
    ) -> Option<nara_render_core::gpu::PooledTextureDescriptor> {
        if !self.is_active_for_view(view) {
            return None;
        }
        let compact =
            crate::gpu::compact_extent(volume_extent(view, self.config?.resolution_scale));
        // Stack fresh color and geometry in a single graph-owned scratch lease.
        Some(crate::gpu::volume_descriptor(Extent2d {
            height: compact.height * 2,
            ..compact
        }))
    }

    fn declare_history(
        &self,
        view: &ExtractedView,
        graph: &mut nara_render_core::gpu::ViewGraph<'_>,
    ) {
        if let Some(config) = self.config.filter(|_| self.is_active_for_view(view)) {
            let descriptor = volume_texture(view, config.resolution_scale);
            graph.history_textures(CLOUD_HISTORY.map(|slot| (slot, descriptor)), true);
        }
    }

    fn texture_descriptor(
        &self,
        view: &ExtractedView,
        _: nara_render_core::gpu::GraphResourceKey,
    ) -> Option<PooledTextureDescriptor> {
        if self.is_active_for_view(view)
            && self
                .config
                .is_some_and(|clouds| clouds.shadow_strength > 0.0)
        {
            Some(PooledTextureDescriptor {
                usage: wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::TEXTURE_BINDING,
                ..PooledTextureDescriptor::target(SHADOW_EXTENT, wgpu::TextureFormat::Rgba16Float)
            })
        } else {
            None
        }
    }

    fn publish_view_metadata(
        &self,
        view: &ExtractedView,
        metadata: &mut nara_render_3d::ViewMetadata,
    ) {
        if self.is_active_for_view(view)
            && let Some(&projection) = self.shadows.views.get(&view.id)
        {
            metadata.insert(projection);
        }
    }

    fn compute(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let view = board.attachments();
        let wind_field = crate::gpu::required_wind(board.get::<WindField3d>())?;
        let light_mask = board.get::<ProjectedLightMask>().copied();
        if let Some(clouds) = self.config.filter(|_| light_mask.is_some()) {
            let (image, residency) = board.write(crate::CLOUD_LIGHT_MASK)?;
            let mut uniform = CloudUniform::new(
                clouds,
                self.elapsed,
                view,
                None,
                (volume_wind(wind_field), light_mask),
                &self.authored,
            );
            if let Some(projection) = board.get::<nara_render_3d::ProjectedLightMask>().copied() {
                // The raymarch travels from the receiver toward the selected emitter.
                uniform.sun_direction = (-projection.light_direction).extend(0.0).to_array();
            }
            let pipelines = self
                .pipelines
                .get_or_insert_with(|| CloudPipelines::new(gpu.device()));
            if self.gpu.is_none() {
                admit_cloud_pass(gpu, self.shadow_only)?;
            }
            if pipelines.shadow.is_none() {
                admit_cloud(gpu.gpu_context().into(), None)?;
            }
            let noise = self.shared.read(gpu)?;
            if self.gpu.is_none() {
                self.gpu = Some(CloudGpu::new(
                    gpu,
                    &self.shared,
                    noise,
                    (!self.shadow_only).then_some(&mut *pipelines),
                )?);
            }
            let state = self.gpu.as_mut().unwrap();
            state.select_weather(gpu, self.authored.weather.as_ref())?;
            state.project_shadow(
                gpu,
                pipelines.shadow(gpu.pipeline_cache()),
                image,
                residency,
                wind_field,
                &uniform,
            )?;
        }
        Ok(())
    }

    fn extract(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        if self.compute_unavailable {
            self.config = None;
            self.shadows.views.clear();
            return;
        }
        self.reflections.clear();
        self.reflections.extend(
            frames
                .iter()
                .flat_map(|frame| frame.views())
                .filter_map(|view| {
                    world
                        .get::<crate::PlanarReflectionGuard>(view.camera_entity)
                        .filter(|_| !self.shadow_only || !crate::gpu::is_debug_view(world, view))
                        .map(|_| view.id)
                }),
        );
        self.authored.extract(world);
        self.origin = world
            .get_resource::<WorldOriginOffset3d>()
            .copied()
            .unwrap_or_default();
        self.config = Self::config_for(world, &mut self.query, &self.authored);
        self.shadows
            .capture(world, frames, self.origin, self.config);
        self.authored
            .select_views(world, frames, self.origin, &self.shadows.views);
        self.config = self
            .config
            .filter(|clouds| clouds.density > 0.0 || self.authored.has_heroes());
        if self.shadow_only {
            self.shadows
                .views
                .retain(|id, _| self.reflections.contains(id));
        } else {
            self.atmospheres
                .capture(world, frames, |_| self.config.is_some());
        }
        if self.config.is_some() {
            self.elapsed = virtual_elapsed(world, frames);
        }
        if let Some(state) = &mut self.gpu {
            state.prune_bindings(self.config);
        }
    }

    fn prepare(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let view = board.attachments();
        let wind_field = crate::gpu::required_wind(board.get::<WindField3d>())?;
        let light_mask = board.get::<ProjectedLightMask>().copied();
        if let Some(pass) = self.gpu.as_mut().and_then(|state| state.pass.as_mut()) {
            pass.clear_draw();
        }
        let (Some(clouds), Some(depth)) = (self.config, view.opaque_depth) else {
            return Ok(());
        };
        let frame = gpu.frame_packet();
        let mut advection = clouds.wind_velocity.as_dvec2() * self.elapsed;
        if clouds.use_world_wind {
            advection += volume_wind(wind_field).1.advection();
        }
        let sample = CloudSample {
            aerial: board.get::<AerialMedium>().copied().unwrap_or_default(),
            identity: self.authored.identity(
                view.view.id,
                WorldOriginOffset3d {
                    accumulated_offset: crate::gpu::effective_temporal(view).world_origin_offset,
                    ..self.origin
                },
            ),
            advection: advection.to_array(),
        };
        let offset = match view.plan.transaction {
            Some(_) if view.temporal.reset_lighting || view.temporal.reset_geometry => None,
            Some(tx) => self.versions.previous(tx),
            None => self.history.previous(frame, view.view, view.temporal),
        }
        .and_then(|previous| sample.displacement_since(previous));
        let extent = volume_extent(view.view, clouds.resolution_scale);
        let mut uniform = CloudUniform::new(
            clouds,
            self.elapsed,
            view,
            self.atmospheres.get(view),
            (volume_wind(wind_field), light_mask),
            &self.authored,
        );
        uniform.aerial = sample.aerial;
        let pipelines = self
            .pipelines
            .get_or_insert_with(|| CloudPipelines::new(gpu.device()));
        if self.gpu.is_none() {
            admit_cloud_pass(gpu, self.shadow_only)?;
        }
        let noise = self.shared.read(gpu)?;
        if self.gpu.is_none() {
            self.gpu = Some(CloudGpu::new(
                gpu,
                &self.shared,
                noise,
                (!self.shadow_only).then_some(&mut *pipelines),
            )?);
        }
        let state = self.gpu.as_mut().unwrap();
        state.select_weather(gpu, self.authored.weather.as_ref())?;
        state.generate_weather(gpu);
        let pass = state
            .pass
            .as_mut()
            .ok_or(WgpuRenderError::InvalidTarget("missing cloud volume pass"))?;
        pass.prepare(
            view,
            gpu,
            VolumeInputs {
                raymarch_scope: "world.clouds.raymarch",
                resolve_scope: "world.clouds.resolve",
                extent,
                scale: clouds.resolution_scale,
                depth,
                source: (&state.noise, None),
                sampler: &state.sampler,
                weather: Some(authored::weather_bindings(
                    state.weather_override.as_ref().map(|v| &v.0),
                    &state.weather,
                )),
                wind_sampler: None,
                wind_field,
            },
            offset.is_some() && clouds.temporal_blend > 0.0,
            |valid, writable, grid| {
                uniform.view = uniform.view.with_history(valid, writable).with_extent(grid);
                uniform.hero_noise_phase[2..]
                    .copy_from_slice(&offset.unwrap_or_default().to_array());
                uniform
            },
        )?;
        if pass.history_written() {
            if let Some(tx) = view.plan.transaction {
                self.versions.stage(tx, sample)?;
            } else {
                self.history.stage(frame, view.view, view.temporal, sample);
            }
        }
        Ok(())
    }

    fn draw(
        &mut self,
        pass: &mut wgpu::RenderPass<'_>,
        _board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        if let Some(volume) = self.gpu.as_ref().and_then(|state| state.pass.as_ref()) {
            volume.record(pass);
        }
        Ok(())
    }

    fn prepare_surface_output(
        &mut self,
        output: nara_render_3d::FeatureSurfaceOutputs,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        view: &RenderFeature3dView<'_>,
    ) -> Result<(), WgpuRenderError> {
        if output == nara_render_3d::FeatureSurfaceOutputs::ReactiveMask
            && let Some(volume) = self.gpu.as_mut().and_then(|s| s.pass.as_mut())
        {
            volume.prepare_mask(gpu, view);
        }
        Ok(())
    }
    fn draw_surface_output(
        &mut self,
        output: nara_render_3d::FeatureSurfaceOutputs,
        pass: &mut wgpu::RenderPass<'_>,
        _: &RenderFeature3dView<'_>,
    ) -> Result<(), WgpuRenderError> {
        if output == nara_render_3d::FeatureSurfaceOutputs::ReactiveMask
            && let Some(volume) = self.gpu.as_ref().and_then(|s| s.pass.as_ref())
        {
            volume.record_mask(pass);
        }
        Ok(())
    }
    fn clear_caches(&mut self) {
        self.shared.clear();
        self.pipelines = None;
        self.gpu = None;
        self.history = ViewHistory::default();
        self.versions = Default::default();
        self.presentations.clear();
    }
}

const WORKGROUPS: [[u32; 3]; 2] = [
    crate::shader::builtin::CLOUDS_3D_RAYMARCH_WORKGROUP_SIZE,
    crate::shader::builtin::CLOUDS_3D_RESOLVE_HISTORY_WORKGROUP_SIZE,
];
