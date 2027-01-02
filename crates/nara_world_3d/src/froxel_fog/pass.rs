#[path = "params.rs"]
mod params;
#[path = "pipelines.rs"]
mod pipelines;
#[path = "targets.rs"]
mod targets;
use super::tiles::{TileMask, build_masks, tile_count};
use crate::gpu::{repeat_linear_sampler, volume_noise::WorldVolumeNoise};
use nara_render_3d::{
    EffectPsoContext3d, EffectPsoOwnerId, EffectPsoPassKind, EffectPsoRecipeKey3d, EffectPsoView3d,
    PsoPrewarmOutcome,
};
use nara_render_core::gpu::GpuAllocationId;
use nara_render_core::gpu::ResidencyBindGroupCache;
use nara_render_core::gpu::{ViewResourceMap, ViewTarget};
use params::{FogParameters, HistorySample};
use pipelines::{FogPipelines, admit_fog};
use std::collections::HashMap;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use targets::*;

use bytemuck::{Pod, Zeroable};
use nara_core::Vec4;
use nara_ecs::{Entity, World, bevy_ecs::world::WorldId};
use nara_render_3d::{AtmosphereLut, RenderFeature3d, RenderFeature3dPrepare, RenderFeature3dView};
use nara_render_core::{
    Extent2d, ExtractedView, RenderFramePacket, RenderPresentationStamp, RenderTarget,
    RenderViewId,
    gpu::{PooledTextureDescriptor, WgpuRenderError},
};
use nara_render_data::RenderLayers;

use super::{
    MAX_FOG_VOLUMES, VolumetricFog3d,
    extraction::{FogExtraction, FogView, GpuFogVolume, GpuNoise},
};
use crate::{
    gpu::{
        PipelineKey, VolumeView, buffer_layout, compute_pipeline, finite,
        rebase_previous_raster_clip, sampler_entry, sampler_layout, shader_module,
        storage_image_layout, texture_entry, texture_layout, uniform_buffer,
    },
    shader::builtin::{FROXEL_APPLY, FROXEL_INJECT, FROXEL_LIGHT, FROXEL_TEMPORAL_INTEGRATE},
};

/// Optional world resource counting bind groups created by the four froxel passes.
/// Read the difference between submissions to isolate fog from other feature work.
#[derive(nara_ecs::Resource, Default, Clone)]
pub struct FroxelBindingStats(Arc<AtomicU64>);
impl FroxelBindingStats {
    #[must_use]
    pub fn created(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
const COMPUTE: wgpu::ShaderStages = wgpu::ShaderStages::COMPUTE;
const FRAGMENT: wgpu::ShaderStages = wgpu::ShaderStages::FRAGMENT;
const FILTERABLE: wgpu::TextureSampleType = wgpu::TextureSampleType::Float { filterable: true };
type ViewKey = (RenderTarget, RenderViewId);

/// Height fog and local media lit through the stock 3D view's lights and shadows.
#[derive(Default)]
pub struct VolumetricFogFeature3d {
    shared: WorldVolumeNoise,
    reflection_shadows: Option<Box<crate::VolumetricCloudsFeature3d>>,
    compute_unavailable: bool,
    extraction: FogExtraction,
    binding_stats: Option<FroxelBindingStats>,
    gpu: Option<FogGpu>,
    budget: crate::gpu::retention::EpochBudget,
    limit: u64,
    world: Option<WorldId>,
}

const OWNER: EffectPsoOwnerId = EffectPsoOwnerId("nara.world.froxel_fog");
const INJECT: u64 = 0;
const LIGHT: u64 = 1;
const INTEGRATE: u64 = 2;
const COMPOSITE: u64 = 3;

impl VolumetricFogFeature3d {
    fn projector(&mut self) -> &mut crate::VolumetricCloudsFeature3d {
        self.reflection_shadows.get_or_insert_with(|| {
            Box::new(crate::VolumetricCloudsFeature3d::reflection_projector(
                self.shared.clone(),
            ))
        })
    }
    fn recipes(&self, view: &EffectPsoView3d, out: &mut Vec<EffectPsoRecipeKey3d>) {
        if self.compute_unavailable {
            return;
        }
        self.shared.collect(out, false);
        let fixed = EffectPsoView3d {
            color_format: FORMAT,
            depth_format: None,
            sample_count: 1,
        };
        for (variant, pass, target) in [
            (INJECT, EffectPsoPassKind::Compute, fixed),
            (LIGHT, EffectPsoPassKind::OpaqueComposite, fixed),
            (INTEGRATE, EffectPsoPassKind::Compute, fixed),
            (COMPOSITE, EffectPsoPassKind::OpaqueComposite, *view),
        ] {
            if variant == COMPOSITE && target.depth_format.is_none() {
                continue;
            }
            let key = EffectPsoRecipeKey3d {
                owner: OWNER,
                pass,
                view: target,
                variant,
            };
            if !out.contains(&key) {
                out.push(key);
            }
        }
    }

    pub(crate) fn with_noise(shared: WorldVolumeNoise) -> Self {
        Self {
            shared,
            ..Default::default()
        }
    }

    /// Submitted vs applied local fog volumes across views captured in the latest frame.
    #[must_use]
    pub const fn volume_stats(&self) -> nara_render_data_3d::WorldBudgetCount3d {
        self.extraction.volume_stats
    }
}

impl RenderFeature3d for VolumetricFogFeature3d {
    fn name(&self) -> &'static str {
        "world.froxel_fog"
    }

    fn collect_pso_recipes(&self, view: &EffectPsoView3d, out: &mut Vec<EffectPsoRecipeKey3d>) {
        if !self.extraction.views.is_empty() {
            self.recipes(view, out);
        }
        if let Some(clouds) = &self.reflection_shadows {
            clouds.collect_pso_recipes(view, out);
        }
    }
    fn prewarm_pso(
        &mut self,
        ctx: &EffectPsoContext3d<'_>,
        key: &EffectPsoRecipeKey3d,
    ) -> PsoPrewarmOutcome {
        if key.owner == crate::clouds::REFLECTION_OWNER {
            return self.projector().prewarm_pso(ctx, key);
        }
        if key.owner != OWNER {
            return self.shared.prewarm(ctx, key);
        }
        let variant = key.variant;
        let composite = PipelineKey::effect(key.view);
        match (key.pass, variant) {
            (EffectPsoPassKind::Compute, INJECT | INTEGRATE)
            | (EffectPsoPassKind::OpaqueComposite, LIGHT) => {}
            (EffectPsoPassKind::OpaqueComposite, COMPOSITE) if composite.is_some() => {}
            _ => return PsoPrewarmOutcome::Unsupported,
        }
        if self
            .gpu
            .as_ref()
            .is_some_and(|gpu| gpu.device != *ctx.device)
        {
            self.gpu = None;
        }
        if self
            .gpu
            .as_ref()
            .is_some_and(|gpu| gpu.pipelines.resident(variant, composite))
        {
            return PsoPrewarmOutcome::Resident { cache_hit: true };
        }
        if !ctx.allow_dispatch {
            return PsoPrewarmOutcome::Pending;
        }
        if variant == LIGHT && ctx.scene_lighting_layout.is_none() {
            return PsoPrewarmOutcome::Unsupported;
        }
        // Both compute layouts are built even when prewarming a raster variant.
        let supported =
            |v| admit_fog(ctx.device.into(), v, composite, key.view.sample_count).is_ok();
        if !supported(variant)
            || (self.gpu.is_none() && ![INJECT, INTEGRATE].into_iter().all(supported))
        {
            return PsoPrewarmOutcome::Unsupported;
        }
        let gpu = self.gpu.get_or_insert_with(|| FogGpu::new(ctx.device));
        gpu.pipelines
            .ensure(ctx, variant, composite, key.view.sample_count);
        PsoPrewarmOutcome::Resident { cache_hit: false }
    }
    fn pso_shader_fingerprint(&self) -> [u8; 32] {
        OWNER.shader_fingerprint(&[
            FROXEL_INJECT(),
            FROXEL_LIGHT(),
            FROXEL_TEMPORAL_INTEGRATE(),
            FROXEL_APPLY(),
            crate::shader::builtin::CLOUDS_NOISE_3D(),
            crate::shader::builtin::CLOUDS_3D(),
        ])
    }

    fn prepare_device(
        &mut self,
        capabilities: nara_render_core::gpu::GpuCapabilitiesSummary,
        backend: wgpu::Backend,
    ) {
        self.compute_unavailable = !capabilities.supports_compute_storage_textures_count(2);
        self.projector().prepare_device(capabilities, backend);
    }

    fn descriptor(&self) -> nara_render_3d::FeatureDescriptor {
        nara_render_3d::FeatureDescriptor {
            flags: nara_render_3d::FeatureFlags::SCENE_LIGHTING
                | nara_render_3d::FeatureFlags::SHADOW_CASCADES,
            shared_reads: &[
                nara_render_3d::FeatureTextureRead {
                    key: crate::CLOUD_LIGHT_MASK,
                    hook: nara_render_3d::FeatureHook::Prepare,
                    optional: true,
                },
                // Water-2A (P1-2): Optional 4-depth wave-coupled caustics for underwater godrays.
                nara_render_3d::FeatureTextureRead {
                    key: nara_render_3d::WorldFieldShared::WATER_CAUSTICS,
                    hook: nara_render_3d::FeatureHook::Prepare,
                    optional: true,
                },
            ],
            shared_writes: &[
                nara_render_3d::FeatureTextureWrite {
                    key: crate::CLOUD_LIGHT_MASK,
                    hook: nara_render_3d::FeatureHook::Compute,
                },
                nara_render_3d::FeatureTextureWrite {
                    key: AtmosphereLut::TEXTURE,
                    hook: nara_render_3d::FeatureHook::Prepare,
                },
            ],
            ..nara_render_3d::FeatureDescriptor::new(
                nara_render_3d::RenderFeature3dStage::OpaqueComposite,
            )
        }
    }

    fn begin_frame_extraction(
        &mut self,
        world: &World,
        frames: &[&RenderFramePacket],
        complete: bool,
    ) {
        if let Some(gpu) = &mut self.gpu {
            let retained = |target| {
                world
                    .get_resource::<nara_render_core::RenderImageTargets>()
                    .is_some_and(|targets| targets.is_retained_target(target))
            };
            gpu.views.begin_retaining(
                ViewTarget::Temporal,
                frames,
                complete,
                |v| {
                    v.inject.begin_frame();
                    v.light.begin_frame();
                    v.integrate.begin_frame();
                    v.apply.begin_frame();
                    v.world == world.id() && world.get_entity(v.camera).is_ok()
                },
                retained,
            );
        }
    }
    fn finish_frame_extraction(&mut self, submitted: bool) {
        if let Some(gpu) = &mut self.gpu {
            gpu.views.finish_retirements(submitted);
            if !submitted {
                for view in gpu.views.values_mut() {
                    view.finish(None);
                }
            }
        }
    }
    fn finish_target(&mut self, frame: &RenderFramePacket, submitted: bool) {
        if let Some(gpu) = &mut self.gpu {
            let stamp = gpu
                .views
                .finish_target(ViewTarget::Temporal, frame, submitted)
                .then(|| frame.presentation_stamp());
            gpu.views.retain(|&(target, _), view| {
                target != frame.temporal_target() || view.finish(stamp)
            });
        }
    }
    fn retire_targets(&mut self, retired: &dyn Fn(RenderTarget, RenderPresentationStamp) -> bool) {
        if let Some(gpu) = &mut self.gpu {
            gpu.views.retain(|&(target, _), view| {
                view.last_sample
                    .is_none_or(|(stamp, _)| !retired(target, stamp))
            });
        }
    }
    fn inspect_demand(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        if self.compute_unavailable {
            self.extraction.views.clear();
            if let Some(clouds) = &mut self.reflection_shadows {
                clouds.clear_reflection_views();
            }
            return;
        }
        self.limit = nara_render_core::gpu::RenderMemoryPressure::budget(world)
            .max_active_texture_bytes
            .unwrap_or(u64::MAX);
        self.binding_stats = world.get_resource::<FroxelBindingStats>().cloned();
        if frames.iter().flat_map(|frame| frame.views()).any(|view| {
            world
                .get::<crate::PlanarReflectionGuard>(view.camera_entity)
                .is_some()
        }) {
            self.projector().extract(world, frames);
        } else if let Some(clouds) = &mut self.reflection_shadows {
            clouds.clear_reflection_views();
        }
        self.extraction.capture(world, frames);
        debug_assert!(self.extraction.views.is_empty() || self.extraction.has_demand(world));
        self.world = Some(world.id());
    }
    fn extract(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.inspect_demand(world, frames);
        self.extract_inspected(world, frames);
    }
    fn extract_inspected(&mut self, _world: &World, _frames: &[&RenderFramePacket]) {}

    fn is_active_for_view(&self, view: &ExtractedView) -> bool {
        self.extraction.views.contains_key(&view.id)
            || self
                .reflection_shadows
                .as_ref()
                .is_some_and(|clouds| clouds.reflection_projection(view).is_some())
    }

    fn texture_descriptor(
        &self,
        view: &ExtractedView,
        key: nara_render_core::gpu::GraphResourceKey,
    ) -> Option<PooledTextureDescriptor> {
        if key == crate::CLOUD_LIGHT_MASK {
            return self.reflection_shadows.as_ref()?.reflection_mask(view);
        }
        let fog = self.extraction.views.get(&view.id)?;
        let [width, height, slices] = fog.settings.grid_dimensions.0;
        let medium = fog.medium;
        Some(volume_descriptor(
            width,
            height,
            slices + medium.horizon[3] as u32,
        ))
    }

    fn publish_view_metadata(
        &self,
        view: &ExtractedView,
        metadata: &mut nara_render_3d::ViewMetadata,
    ) {
        if let Some(mask) = self
            .reflection_shadows
            .as_ref()
            .and_then(|clouds| clouds.reflection_projection(view))
        {
            metadata.insert(mask);
        }
        if let Some(fog) = self.extraction.views.get(&view.id) {
            if fog.settings.aerial_perspective.enabled {
                metadata.insert(crate::clouds::AerialMedium::from(fog.medium));
            }
            metadata.insert(fog.medium);
        }
    }

    fn scratch_texture(&self, view: &ExtractedView) -> Option<PooledTextureDescriptor> {
        let fog = self.extraction.views.get(&view.id)?;
        let [width, height, slices] = fog.settings.grid_dimensions.0;
        let columns = atlas_columns(width, slices);
        // Water-2A (P1-1): Gate the extra water_equilibrium() atlas row on submersion_mode != Dry.
        let rows = height * slices.div_ceil(columns) + u32::from(fog.waterline.state.is_wet());
        let extent = Extent2d::new(width * columns, rows)?;
        Some(PooledTextureDescriptor::target(extent, FORMAT))
    }

    fn compute(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        if let Some(clouds) = self.reflection_shadows.as_mut()
            && clouds
                .reflection_projection(board.attachments().view)
                .is_some()
        {
            clouds.compute(gpu, board)?;
        }
        Ok(())
    }

    fn prepare(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let view = board.attachments();
        let Some(fog) = self.extraction.views.get(&view.view.id) else {
            return Ok(());
        };
        let (
            Some(depth),
            Some(lights),
            Some(atlas),
            Some(lighting_layout),
            (integrated, residency),
            Some(world),
        ) = (
            view.raster_depth,
            view.scene_lighting_group,
            gpu.scratch_texture(),
            gpu.scene_lighting_layout().cloned(),
            board.write(AtmosphereLut::TEXTURE)?,
            self.world,
        )
        else {
            return Err(WgpuRenderError::InvalidTarget(
                "missing froxel fog attachments",
            ));
        };
        let device = gpu.device();
        if self
            .gpu
            .as_ref()
            .is_some_and(|state| state.device != *device)
        {
            self.gpu = None;
        }
        for variant in [INJECT, LIGHT, INTEGRATE, COMPOSITE] {
            if self
                .gpu
                .as_ref()
                .is_none_or(|state| !state.pipelines.resident(variant, Some(view.into())))
            {
                admit_fog(
                    gpu.gpu_context().into(),
                    variant,
                    Some(view.into()),
                    view.sample_count,
                )?;
            }
        }
        let noise = fog
            .noise_revision
            .map(|_| self.shared.read(gpu))
            .transpose()?;
        let state = self.gpu.get_or_insert_with(|| FogGpu::new(device));
        let FogGpu {
            pipelines,
            views,
            upload,
            white,
            ..
        } = state;
        let ctx = EffectPsoContext3d {
            per_sample_shading: gpu
                .gpu_context()
                .adapter()
                .get_downlevel_capabilities()
                .flags
                .contains(wgpu::DownlevelFlags::MULTISAMPLED_SHADING),
            device,
            scene_lighting_layout: Some(&lighting_layout),
            pipeline_cache: gpu.pipeline_cache(),
            allow_dispatch: true,
        };
        for variant in [INJECT, LIGHT, INTEGRATE, COMPOSITE] {
            pipelines.ensure(&ctx, variant, Some(view.into()), view.sample_count);
        }
        let key = (view.temporal.target, view.view.id);
        let [width, height, slices] = fog.settings.grid_dimensions.0;
        let epoch = gpu.gpu_context().epoch();
        views.bind_epoch(epoch);
        let budget = self.budget.get(epoch, self.limit);
        let resources = views.try_prepare(
            key,
            gpu.frame_packet().presentation_stamp(),
            |r| {
                r.world == world
                    && r.camera == view.view.camera_entity
                    && r.dimensions == fog.settings.grid_dimensions.0
            },
            || FogTargets::new(gpu, fog, view, world, budget),
        )?;
        gpu.retain_for_submission(resources.charge.clone());
        let cloud = board.optional_read(crate::CLOUD_LIGHT_MASK)?;
        let water_caustics =
            board.optional_read(nara_render_3d::WorldFieldShared::WATER_CAUSTICS)?;
        let atlas = TextureBinding::new(atlas, gpu.scratch_residency());
        let integrated = TextureBinding::new(integrated, Some(residency));
        let current_optics_bits = params::water_optics_bits(fog.waterline.optics);
        let previous = resources
            .last_sample
            .map(|(_, sample)| sample)
            .filter(|sample| {
                !view.temporal.reset_lighting
                    && fog.waterline.state != nara_render_data_3d::SubmersionState3d::Straddling
                    && sample.sequence.checked_add(1) == Some(view.temporal.target_sequence)
                    && sample.submersion_mode == fog.waterline.state
                    && sample.water_entity == fog.waterline.water_entity
                    && sample.water_optics_bits == current_optics_bits
                    && sample.settings == fog.settings
                    && sample.layers == fog.layers
                    && sample.noise_revision == fog.noise_revision
            });
        let previous_texture =
            TextureBinding::new(&resources.history[1 - resources.history_write], None);
        let current_texture =
            TextureBinding::new(&resources.history[resources.history_write], None);
        let caustics_meta = board
            .get::<nara_render_3d::WaterCausticsMetadata3d>()
            .copied()
            .filter(|_| water_caustics.is_some());
        let caustics_frame = board
            .get::<crate::caustics::WaterCausticsFrame3d>()
            .copied()
            .filter(|_| water_caustics.is_some());
        let parameters = FogParameters::new(
            view,
            fog,
            previous,
            board
                .get::<nara_render_3d::ProjectedLightMask>()
                .copied()
                .filter(|_| cloud.is_some()),
            caustics_meta,
        )?;
        let caustics_basis =
            params::FroxelCausticsBasis::new(view, fog, caustics_meta, caustics_frame);
        resources.upload(gpu, upload, &parameters, &caustics_basis, fog, view)?;
        // An inactive noise slot needs a valid D3 binding but is never sampled.
        let source = noise.as_ref().unwrap_or(&resources.history[0]);
        let inject = cached_group(
            &mut resources.inject,
            [TextureBinding::new(source, None)],
            |[noise]| {
                make_group(
                    self.binding_stats.as_ref(),
                    device,
                    "froxel injection",
                    &pipelines.inject_layout,
                    &[
                        bound_buffer(0, &resources.uniform),
                        bound_buffer(1, &resources.volumes),
                        texture_entry(2, &resources.medium),
                        bound_buffer(3, &resources.tile_buffer),
                        bound_buffer(4, &resources.noise),
                        texture_entry(5, &noise.view),
                        sampler_entry(6, &pipelines.periodic),
                    ],
                )
            },
        );

        let cloud = match cloud {
            Some((texture, token)) => TextureBinding::new(texture, Some(token)),
            None => {
                if white.is_none() {
                    *white = Some(gpu.white_image()?);
                }
                TextureBinding::new(white.as_ref().unwrap(), None)
            }
        };
        let caustics_tex = match water_caustics {
            Some((texture, token)) => TextureBinding::new(texture, Some(token)),
            None => {
                if white.is_none() {
                    *white = Some(gpu.white_image()?);
                }
                TextureBinding::new(white.as_ref().unwrap(), None)
            }
        };
        let light = cached_group(
            &mut resources.light,
            [cloud, caustics_tex],
            |[cloud, caustics_tex]| {
                make_group(
                    self.binding_stats.as_ref(),
                    device,
                    "froxel lighting",
                    &pipelines.light_layout,
                    &[
                        bound_buffer(0, &resources.uniform),
                        texture_entry(1, &resources.medium),
                        texture_entry(2, &cloud.view),
                        sampler_entry(3, &pipelines.linear),
                        texture_entry(4, &caustics_tex.view),
                        sampler_entry(5, &pipelines.periodic),
                        bound_buffer(6, &resources.caustics_basis),
                    ],
                )
            },
        );
        let integrate = cached_group(
            &mut resources.integrate,
            [
                atlas.clone(),
                previous_texture,
                current_texture,
                integrated.clone(),
            ],
            |[atlas, previous, current, integrated]| {
                make_group(
                    self.binding_stats.as_ref(),
                    device,
                    "froxel integration",
                    &pipelines.integrate_layout,
                    &[
                        bound_buffer(0, &resources.uniform),
                        texture_entry(1, &atlas.view),
                        texture_entry(2, &previous.view),
                        sampler_entry(3, &pipelines.linear),
                        texture_entry(4, &current.view),
                        texture_entry(5, &integrated.view),
                    ],
                )
            },
        );
        let variant = usize::from(view.sample_count > 1);
        let (apply_layout, _) = &pipelines.apply[variant];
        let depth = TextureBinding::new(depth, view.raster_depth_residency);
        resources.composite = Some(cached_group(
            &mut resources.apply,
            [depth, integrated],
            |[depth, integrated]| {
                make_group(
                    self.binding_stats.as_ref(),
                    device,
                    "froxel composite",
                    apply_layout,
                    &[
                        bound_buffer(0, &resources.uniform),
                        texture_entry(1, &depth.view),
                        texture_entry(2, &integrated.view),
                        sampler_entry(3, &pipelines.linear),
                    ],
                )
            },
        ));

        gpu.record_scope("world.froxel_fog.inject", |gpu| {
            dispatch(
                gpu,
                "nara_froxel_injection",
                pipelines.inject.as_ref().unwrap(),
                &inject,
                crate::shader::builtin::dispatch::dispatch_workgroups_3d(
                    [width, height, slices],
                    crate::shader::builtin::FROXEL_INJECT_CS_MAIN_WORKGROUP_SIZE,
                ),
            );
        });
        gpu.record_scope("world.froxel_fog.lighting", |gpu| {
            // The stock PBR lighting layout exposes its cluster and shadow resources to
            // fragment shaders. Shade each froxel once in a viewport-independent atlas.
            let mut pass = gpu.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("froxel lighting"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &atlas.view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            pass.set_pipeline(pipelines.light.as_ref().unwrap());
            pass.set_bind_group(0, lights, &[]);
            pass.set_bind_group(1, &light, &[]);
            pass.draw(0..3, 0..1);
        });
        gpu.record_scope("world.froxel_fog.integrate", |gpu| {
            dispatch(
                gpu,
                "nara_froxel_integration",
                pipelines.integrate.as_ref().unwrap(),
                &integrate,
                crate::shader::builtin::dispatch::dispatch_workgroups_2d(
                    [width, height],
                    crate::shader::builtin::FROXEL_TEMPORAL_INTEGRATE_CS_MAIN_WORKGROUP_SIZE,
                ),
            );
        });
        gpu.record_draw_calls(
            if fog.medium.horizon[3] > 0.0 || fog.waterline.state.is_wet() {
                3
            } else {
                2
            },
        );
        resources.pending_sample = Some(HistorySample {
            submersion_mode: fog.waterline.state,
            water_entity: fog.waterline.water_entity,
            water_optics_bits: current_optics_bits,
            settings: fog.settings,
            noise_revision: fog.noise_revision,
            layers: fog.layers,
            sequence: view.temporal.target_sequence,
            jitter: parameters.temporal[0],
        });
        Ok(())
    }

    fn draw(
        &mut self,
        pass: &mut wgpu::RenderPass<'_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let view = board.attachments();
        let Some(fog) = self.extraction.views.get(&view.view.id) else {
            return Ok(());
        };
        let key = (view.temporal.target, view.view.id);
        let (pipeline, group) = self
            .gpu
            .as_mut()
            .and_then(|gpu| {
                Some((
                    gpu.pipelines.composites.get(&view.into())?,
                    gpu.views.get_mut(&key)?.composite.take()?,
                ))
            })
            .ok_or(WgpuRenderError::InvalidTarget(
                "froxel fog was not prepared",
            ))?;
        let spectral = fog.medium.horizon[3] > 0. || fog.waterline.state.is_wet();
        pass.set_bind_group(0, &group, &[]);
        if spectral {
            // The flat instance index selects RGB transmittance for the multiply pass.
            pass.set_pipeline(&pipeline[1]);
            pass.draw(0..3, 1..2);
        }
        pass.set_pipeline(&pipeline[if spectral { 2 } else { 0 }]);
        pass.draw(0..3, 0..1);
        Ok(())
    }

    fn clear_caches(&mut self) {
        self.reflection_shadows = None;
        self.shared.clear();
        self.gpu = None;
    }
}

fn dispatch(
    gpu: &mut RenderFeature3dPrepare<'_, '_>,
    label: &'static str,
    pipeline: &wgpu::ComputePipeline,
    group: &wgpu::BindGroup,
    count: [u32; 3],
) {
    let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
        label: Some(label),
        timestamp_writes: None,
    });
    pass.set_pipeline(pipeline);
    pass.set_bind_group(0, group, &[]);
    pass.dispatch_workgroups(count[0], count[1], count[2]);
}
