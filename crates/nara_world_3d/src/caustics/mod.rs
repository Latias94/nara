//! Wave-coupled 4-depth `atomic<u32>` underwater caustics (`WaterCausticsFeature3d`).
//!
//! Runs `cs_splat` + `cs_resolve` to produce [`WorldFieldShared::WATER_CAUSTICS`] (`Rgba16Float`
//! `D2` with 4 logarithmic depth slices `[0.75, 2.25, 6.75, 20.25] m` anchored to a fixed
//! water-origin periodic tile), then projects `fs_project` / `fs_project_msaa` additively onto
//! opaque seabed color right BEFORE `3d.scene_color_copy` so `WaterFeature3d` automatically
//! refracts, Beer-Lambert attenuates, Fresnel-masks, and foam/ice-masks caustics with zero
//! double-stacking and zero edits to `water.wesl`.

mod params;
mod pipelines;

use std::collections::HashMap;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use nara_core::{Affine3A, Mat4, Vec3};
use nara_ecs::{Entity, World, bevy_ecs::query::QueryState};
use nara_render_3d::{
    ActiveWaterCausticSource3d, EffectPsoContext3d, EffectPsoOwnerId, EffectPsoPassKind,
    EffectPsoRecipeKey3d, EffectPsoView3d, FeatureDescriptor, FeatureFlags, FeatureHook,
    FeatureTextureRead, FeatureTextureWrite, PsoPrewarmOutcome, RenderFeature3d,
    RenderFeature3dPrepare, RenderFeature3dStage, ViewMetadata, WaterCausticsMetadata3d,
    WorldFieldBounds3d, WorldFieldShared,
};
use nara_render_core::{
    ExtractedView, RenderFramePacket, RenderViewId,
    gpu::{
        GpuAllocationId, PooledTextureDescriptor, RenderBudgetPreset, ResidencyBindGroupCache,
        ResolvedRenderConfig, WgpuRenderError,
    },
};
use nara_render_data_3d::{
    OceanSpectrumConfig, Water3d, WaterWaveModel,
    world3d::{Gerstner, ocean_time, wave_speed},
};
use nara_scene::{
    WorldOriginOffset3d,
    spatial::{is_origin_exempt, wind3d::EnvironmentSnapshot3d},
};

use crate::{
    gpu::{
        PipelineKey, Surface, SurfaceExtraction, finite, sampler_entry, texture_entry,
        uniform_buffer,
    },
    hydrology::{ExclusionQuery, Exclusions, MAX_WATER_EXCLUSIONS, exclusion_distance_sq},
    shader::builtin::{
        WATER_CAUSTICS, WATER_CAUSTICS_CS_RESOLVE_WORKGROUP_SIZE,
        WATER_CAUSTICS_CS_SPLAT_WORKGROUP_SIZE, dispatch,
    },
};

pub use params::{CAUSTIC_SLICE_DEPTHS, CAUSTIC_TILE_SIZE_M, exact_bilinear_weights};
use params::{CausticsComputeUniform, CausticsProjectUniform};
use pipelines::{
    CausticsPipelines, PROJECT_VARIANT, RESOLVE_VARIANT, SPLAT_VARIANT, admit_caustics,
};

const OWNER: EffectPsoOwnerId = EffectPsoOwnerId("nara.world.water_caustics");
const COMPACT_RES: u32 = 128;
const DESKTOP_RES: u32 = 256;

/// Optional world resource counting bind groups created by `WaterCausticsFeature3d`.
#[derive(nara_ecs::Resource, Default, Clone)]
pub struct CausticsBindingStats(Arc<AtomicU64>);

impl CausticsBindingStats {
    #[must_use]
    pub fn created(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

struct CausticViewPlan {
    surface_index: usize,
    resolution: u32,
    dispersion_scale: f32,
    camera_origin_exempt: bool,
}

struct CausticsBuffers {
    device: wgpu::Device,
    compute_uniform: wgpu::Buffer,
    project_uniform: wgpu::Buffer,
    accum_res: u32,
    accum_buffer: wgpu::Buffer,
    flat_ocean: wgpu::TextureView,
    white: wgpu::TextureView,
    compute_groups: ResidencyBindGroupCache<[wgpu::TextureView; 3]>,
    project_groups: ResidencyBindGroupCache<[wgpu::TextureView; 3]>,
    project_groups_msaa: ResidencyBindGroupCache<[wgpu::TextureView; 3]>,
    active_project: Option<(PipelineKey, bool, wgpu::BindGroup)>,
}

impl CausticsBuffers {
    fn new(gpu: &mut RenderFeature3dPrepare<'_, '_>, res: u32) -> Result<Self, WgpuRenderError> {
        let device = gpu.device().clone();
        let compute_uniform = uniform_buffer::<CausticsComputeUniform>(gpu, "water_caustics_comp");
        let project_uniform = uniform_buffer::<CausticsProjectUniform>(gpu, "water_caustics_proj");
        let accum_buffer = create_accum_buffer(gpu, res);
        let [_, flat_ocean] =
            crate::gpu::fallback_views(gpu.gpu_context().adapter().get_info().backend, |desc| {
                gpu.create_texture(desc)
            });
        let white = gpu.white_image()?;
        Ok(Self {
            device,
            compute_uniform,
            project_uniform,
            accum_res: res,
            accum_buffer,
            flat_ocean,
            white,
            compute_groups: ResidencyBindGroupCache::new(8, 4),
            project_groups: ResidencyBindGroupCache::new(8, 4),
            project_groups_msaa: ResidencyBindGroupCache::new(8, 4),
            active_project: None,
        })
    }

    fn ensure_accum_res(&mut self, gpu: &mut RenderFeature3dPrepare<'_, '_>, res: u32) {
        if self.accum_res != res {
            self.accum_buffer = create_accum_buffer(gpu, res);
            self.accum_res = res;
            self.compute_groups.clear();
        }
    }
}

fn create_accum_buffer(gpu: &mut RenderFeature3dPrepare<'_, '_>, res: u32) -> wgpu::Buffer {
    gpu.create_buffer(&wgpu::BufferDescriptor {
        label: Some("nara_water_caustics_atomic_accum"),
        size: u64::from(res) * u64::from(res) * 4 * 4,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

fn caustics_descriptor(res: u32) -> PooledTextureDescriptor {
    PooledTextureDescriptor {
        size: wgpu::Extent3d {
            width: res,
            height: res,
            depth_or_array_layers: 1,
        },
        format: wgpu::TextureFormat::Rgba16Float,
        usage: wgpu::TextureUsages::STORAGE_BINDING
            | wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_SRC,
        dimension: wgpu::TextureDimension::D2,
        view_dimension: Some(wgpu::TextureViewDimension::D2),
        view_aspect: wgpu::TextureAspect::All,
        sample_count: 1,
        mip_level_count: 1,
    }
}

/// Computes wave-coupled 4-depth `atomic<u32>` underwater caustics and projects them onto
/// opaque seabed geometry before `3d.scene_color_copy`.
#[derive(Default)]
pub struct WaterCausticsFeature3d {
    compute_unavailable: bool,
    extraction: SurfaceExtraction<Water3d>,
    exclusion_query: Option<QueryState<ExclusionQuery<'static>>>,
    exclusions: Exclusions,
    exclusion_exempt: Vec<bool>,
    exclusion_scratch: Vec<(f64, Entity, usize)>,
    global_offset: [f64; 3],
    environment: EnvironmentSnapshot3d,
    elapsed: f64,
    world_id: Option<nara_ecs::bevy_ecs::world::WorldId>,
    views: HashMap<RenderViewId, CausticViewPlan>,
    binding_stats: Option<CausticsBindingStats>,
    /// Device-only pipelines, decoupled from recording buffers so cold-start `prewarm_pso`
    /// actually compiles and returns `Resident` on the first dispatch.
    pipelines: Option<(wgpu::Device, CausticsPipelines)>,
    buffers: Option<CausticsBuffers>,
}

impl WaterCausticsFeature3d {
    fn resolution_and_dispersion(world: &World) -> (u32, f32) {
        let config = ResolvedRenderConfig::for_world(world);
        if config.memory.preset == RenderBudgetPreset::CompactTbdr {
            (COMPACT_RES, 0.0)
        } else {
            (DESKTOP_RES, 1.0)
        }
    }

    fn ensure_pipelines(&mut self, device: &wgpu::Device) -> &mut CausticsPipelines {
        if self
            .pipelines
            .as_ref()
            .is_some_and(|(cached, _)| cached != device)
        {
            self.pipelines = None;
            self.buffers = None;
        }
        let (_, pipelines) = self
            .pipelines
            .get_or_insert_with(|| (device.clone(), CausticsPipelines::new(device)));
        pipelines
    }
}

fn refracted_light_dir(sun_toward_local: Vec3) -> Vec3 {
    // Snell refraction from air (n=1.0) into water (n=1.333, eta=0.75) against water-local +Y.
    let incident = -sun_toward_local.normalize_or(Vec3::Y);
    let eta = 0.75f32;
    let cos_i = (-incident.y).clamp(0.0, 1.0);
    let k = 1.0 - eta * eta * (1.0 - cos_i * cos_i);
    if k <= 0.0 {
        return Vec3::NEG_Y;
    }
    let dir = Vec3::new(incident.x * eta, -(k.sqrt()), incident.z * eta);
    dir.normalize_or(Vec3::NEG_Y)
}

fn refract_strength_for_water(_water: &Water3d, spectrum: Option<OceanSpectrumConfig>) -> f32 {
    let base = spectrum.map_or(0.65, |cfg| finite(cfg.caustic_strength, 0.65));
    base.clamp(0.0, 4.0)
}

/// Computes the fixed periodic tile size in water-local meters for zero camera-snap drift.
/// For FFT water, matches the primary cascade patch (or an exact integer divisor <= 64 m)
/// anchored strictly at the water origin so moving cameras or multi-camera rigs sample identical
/// world-space caustics.
fn periodic_tile_size_m(spectrum: Option<OceanSpectrumConfig>) -> f32 {
    let Some(cfg) = spectrum else {
        return CAUSTIC_TILE_SIZE_M;
    };
    let patch = finite(cfg.bands()[0][0], CAUSTIC_TILE_SIZE_M).max(4.0);
    let divs = (patch / 64.0).ceil().max(1.0);
    (patch / divs).clamp(4.0, 64.0)
}

/// Builds a 3×4 row-major matrix mapping camera-relative world coordinates into entity-local
/// coordinates while respecting mixed `OriginExempt` + `WorldOriginOffset3d` frames in `f64`.
fn relative_to_local_rows_f64(
    entity_local_from_scene: Affine3A,
    entity_origin_exempt: bool,
    cam_scene_origin: Vec3,
    cam_origin_exempt: bool,
    global_offset: [f64; 3],
) -> [[f32; 4]; 3] {
    let inv = Mat4::from(entity_local_from_scene).as_dmat4();
    let mut cam_offset = Vec3::ZERO.as_dvec3();
    if !cam_origin_exempt {
        cam_offset.x = global_offset[0];
        cam_offset.y = global_offset[1];
        cam_offset.z = global_offset[2];
    }
    let mut entity_offset = Vec3::ZERO.as_dvec3();
    if !entity_origin_exempt {
        entity_offset.x = global_offset[0];
        entity_offset.y = global_offset[1];
        entity_offset.z = global_offset[2];
    }
    // p_entity_scene = p_rel + cam_scene_origin + (cam_offset - entity_offset)
    let origin_in_entity_scene = cam_scene_origin.as_dvec3() + (cam_offset - entity_offset);
    let mut relative = inv;
    relative.w_axis = inv * origin_in_entity_scene.extend(1.0);
    let cols = relative.as_mat4().transpose().to_cols_array_2d();
    [cols[0], cols[1], cols[2]]
}

impl RenderFeature3d for WaterCausticsFeature3d {
    fn name(&self) -> &'static str {
        "world.water_caustics"
    }

    fn collect_pso_recipes(&self, view: &EffectPsoView3d, out: &mut Vec<EffectPsoRecipeKey3d>) {
        if self.compute_unavailable || self.views.is_empty() {
            return;
        }
        let fixed = EffectPsoView3d {
            color_format: wgpu::TextureFormat::Rgba16Float,
            depth_format: None,
            sample_count: 1,
        };
        for (variant, pass, target) in [
            (SPLAT_VARIANT, EffectPsoPassKind::Compute, fixed),
            (RESOLVE_VARIANT, EffectPsoPassKind::Compute, fixed),
            (PROJECT_VARIANT, EffectPsoPassKind::OpaqueComposite, *view),
        ] {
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

    fn prewarm_pso(
        &mut self,
        ctx: &EffectPsoContext3d<'_>,
        key: &EffectPsoRecipeKey3d,
    ) -> PsoPrewarmOutcome {
        if key.owner != OWNER {
            return PsoPrewarmOutcome::Unsupported;
        }
        let pipeline_key = PipelineKey::effect(key.view);
        let msaa_depth =
            key.variant == PROJECT_VARIANT && key.view.sample_count > 1 && ctx.per_sample_shading;
        if self
            .pipelines
            .as_ref()
            .is_some_and(|(device, _)| device != ctx.device)
        {
            self.pipelines = None;
            self.buffers = None;
        }
        if self
            .pipelines
            .as_ref()
            .is_some_and(|(_, p)| p.resident(key.variant, pipeline_key, msaa_depth))
        {
            return PsoPrewarmOutcome::Resident { cache_hit: true };
        }
        if !ctx.allow_dispatch {
            return PsoPrewarmOutcome::Pending;
        }
        if key.variant == PROJECT_VARIANT && ctx.scene_lighting_layout.is_none() {
            return PsoPrewarmOutcome::Unsupported;
        }
        if admit_caustics(ctx.device.into(), key.variant, pipeline_key, msaa_depth).is_err() {
            return PsoPrewarmOutcome::Unsupported;
        }
        let pipelines = self.ensure_pipelines(ctx.device);
        pipelines.ensure(ctx, key.variant, pipeline_key, msaa_depth);
        PsoPrewarmOutcome::Resident { cache_hit: false }
    }

    fn pso_shader_fingerprint(&self) -> [u8; 32] {
        OWNER.shader_fingerprint(&[WATER_CAUSTICS()])
    }

    fn prepare_device(
        &mut self,
        capabilities: nara_render_core::gpu::GpuCapabilitiesSummary,
        _backend: wgpu::Backend,
    ) {
        self.compute_unavailable = !capabilities.supports_compute_storage_textures();
    }

    fn descriptor(&self) -> FeatureDescriptor {
        FeatureDescriptor {
            stage: RenderFeature3dStage::AfterOpaque,
            flags: FeatureFlags::OPAQUE_DEPTH
                | FeatureFlags::LATE_DRAW
                | FeatureFlags::SCENE_LIGHTING
                | FeatureFlags::SHADOW_CASCADES,
            shared_reads: &[FeatureTextureRead {
                key: crate::CLOUD_LIGHT_MASK,
                hook: FeatureHook::Prepare,
                optional: true,
            }],
            shared_writes: &[FeatureTextureWrite {
                key: WorldFieldShared::WATER_CAUSTICS,
                hook: FeatureHook::Prepare,
            }],
        }
    }

    fn is_active_for_view(&self, view: &ExtractedView) -> bool {
        self.views.contains_key(&view.id)
    }

    fn texture_descriptor(
        &self,
        view: &ExtractedView,
        key: nara_render_core::gpu::GraphResourceKey,
    ) -> Option<PooledTextureDescriptor> {
        if key != WorldFieldShared::WATER_CAUSTICS {
            return None;
        }
        let plan = self.views.get(&view.id)?;
        Some(caustics_descriptor(plan.resolution))
    }

    fn begin_frame_extraction(
        &mut self,
        _world: &World,
        _frames: &[&RenderFramePacket],
        _complete: bool,
    ) {
        if let Some(buffers) = &mut self.buffers {
            buffers.compute_groups.begin_frame();
            buffers.project_groups.begin_frame();
            buffers.project_groups_msaa.begin_frame();
            buffers.active_project = None;
        }
    }

    fn finish_frame_extraction(&mut self, _submitted: bool) {
        if let Some(buffers) = &mut self.buffers {
            buffers.active_project = None;
        }
    }

    fn inspect_demand(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.views.clear();
        if self.compute_unavailable {
            return;
        }
        self.extraction.capture(world, frames);
        if self.extraction.surfaces.is_empty() {
            return;
        }
        self.binding_stats = world.get_resource::<CausticsBindingStats>().cloned();
        self.environment = EnvironmentSnapshot3d::capture(world);
        self.elapsed = nara_render_core::water_elapsed_from_time(
            world,
            frames.first().and_then(|frame| frame.captured_time()),
        );
        self.global_offset = world
            .get_resource::<WorldOriginOffset3d>()
            .map_or([0.0; 3], |o| o.accumulated_offset);
        if self.world_id != Some(world.id()) {
            self.exclusion_query = None;
            self.world_id = Some(world.id());
        }
        self.exclusions.active.clear();
        self.exclusion_exempt.clear();
        if self.exclusion_query.is_none() {
            self.exclusion_query = QueryState::try_new(world);
        }
        if let Some(ex_query) = &mut self.exclusion_query {
            ex_query.update_archetypes(world);
            self.exclusions.capture_all(
                ex_query.iter_manual(world),
                world.get_resource::<nara_render_data::CameraPresentationPoses>(),
            );
            for &(entity, _, _, _) in &self.exclusions.active {
                self.exclusion_exempt.push(is_origin_exempt(world, entity));
            }
        }

        let (resolution, dispersion_scale) = Self::resolution_and_dispersion(world);
        for view in frames.iter().flat_map(|frame| frame.views()) {
            if crate::gpu::is_debug_view(world, view) {
                continue;
            }
            if world
                .get::<nara_render_data_3d::PlanarReflectionGuard>(view.camera_entity)
                .is_some()
            {
                continue;
            }
            let Some(visibility) = self.extraction.view_layers.get(&view.id) else {
                continue;
            };
            let eye = view
                .mapping_3d()
                .and_then(|m| m.camera_world_position())
                .unwrap_or(Vec3::ZERO);
            // Select the closest visible water surface with non-zero caustic strength.
            let chosen = self
                .extraction
                .surfaces
                .iter()
                .enumerate()
                .filter(|(_, surface)| {
                    surface.component.has_surface()
                        && visibility.sees(surface.entity, surface.component.render_layers)
                        && match surface.component.wave_model {
                            WaterWaveModel::FftSpectrum(cfg) => {
                                finite(cfg.caustic_strength, 0.0) > 0.0
                            }
                            WaterWaveModel::Gerstner => true,
                        }
                })
                .min_by(|(_, a), (_, b)| {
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
                    dist(a)
                        .total_cmp(&dist(b))
                        .then_with(|| a.entity.cmp(&b.entity))
                })
                .map(|(index, _)| index);
            if let Some(surface_index) = chosen {
                self.views.insert(
                    view.id,
                    CausticViewPlan {
                        surface_index,
                        resolution,
                        dispersion_scale,
                        camera_origin_exempt: is_origin_exempt(world, view.camera_entity),
                    },
                );
            }
        }
    }

    fn extract(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.inspect_demand(world, frames);
        self.extract_inspected(world, frames);
    }

    fn extract_inspected(&mut self, _world: &World, _frames: &[&RenderFramePacket]) {}

    fn prepare(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let view = board.attachments();
        let Some(plan) = self.views.get(&view.view.id) else {
            return Ok(());
        };
        let (Some(opaque_depth), Some(lighting_layout), (caustics_out, caustics_out_residency)) = (
            view.opaque_depth,
            gpu.scene_lighting_layout().cloned(),
            board.write(WorldFieldShared::WATER_CAUSTICS)?,
        ) else {
            return Err(WgpuRenderError::InvalidTarget(
                "WaterCausticsFeature3d requires opaque depth, scene lighting layout, and WATER_CAUSTICS target",
            ));
        };

        let resolution = plan.resolution;
        let dispersion_scale = plan.dispersion_scale;
        let camera_origin_exempt = plan.camera_origin_exempt;
        let surface_index = plan.surface_index;

        // P1-1: Prefer WaterFeature3d's frustum-culled active source when available so both
        // features share one exact per-view water selection.
        let (
            water_entity,
            water,
            world_from_local,
            local_from_world,
            water_origin_exempt,
            elapsed,
            spectrum,
            disp_view,
            norm_view,
            ocean_residency,
        ) = if let Some(src) = board.get::<ActiveWaterCausticSource3d>().cloned() {
            (
                src.entity,
                src.water,
                src.world_from_local,
                src.local_from_world,
                src.origin_exempt,
                src.elapsed,
                src.spectrum,
                src.displacement,
                src.normal,
                src.ocean_allocation_id,
            )
        } else {
            let extracted = &self.extraction.surfaces[surface_index];
            let (e, wind) = extracted
                .component
                .environment_inputs(self.environment, self.elapsed);
            let spec = extracted
                .component
                .effective_spectrum(extracted.world_from_local, wind);
            (
                extracted.entity,
                extracted.component,
                extracted.world_from_local,
                extracted.local_from_world,
                extracted.origin_exempt,
                e,
                spec,
                None,
                None,
                None,
            )
        };

        // P2-3: If this water expects FFT but FFT maps were not admitted/allocated, do not
        // project mismatched Gerstner caustics over it (keep WaterFeature3d's fallback intact).
        let use_fft = spectrum.is_some() && disp_view.is_some() && norm_view.is_some();
        if spectrum.is_some() && !use_fft {
            if let Some(buffers) = &mut self.buffers {
                buffers.active_project = None;
            }
            return Ok(());
        }

        // P2-5: Reject below-horizon sun cleanly relative to the water's local surface normal.
        let sun_light_dir = view.lighting.sun_direction.normalize_or(Vec3::NEG_Y);
        let sun_toward_world = -sun_light_dir;
        let sun_toward_local = local_from_world
            .transform_vector3(sun_toward_world)
            .normalize_or(Vec3::ZERO);
        if sun_toward_local.y <= 0.0 || !sun_toward_local.is_finite() {
            if let Some(buffers) = &mut self.buffers {
                buffers.active_project = None;
            }
            return Ok(());
        }

        let target_key = PipelineKey::from(view);
        let per_sample = gpu
            .gpu_context()
            .adapter()
            .get_downlevel_capabilities()
            .flags
            .contains(wgpu::DownlevelFlags::MULTISAMPLED_SHADING);
        let msaa_depth = view.sample_count > 1 && per_sample && view.raster_depth.is_some();
        let device = gpu.device().clone();
        if self.buffers.as_ref().is_some_and(|b| b.device != device) {
            self.buffers = None;
        }
        for variant in [SPLAT_VARIANT, RESOLVE_VARIANT, PROJECT_VARIANT] {
            let v_msaa = variant == PROJECT_VARIANT && msaa_depth;
            if self
                .pipelines
                .as_ref()
                .is_none_or(|(d, p)| d != &device || !p.resident(variant, Some(target_key), v_msaa))
            {
                admit_caustics(gpu.gpu_context().into(), variant, Some(target_key), v_msaa)?;
            }
        }
        let pipelines = self.ensure_pipelines(&device);
        let ctx = EffectPsoContext3d {
            per_sample_shading: per_sample,
            device: &device,
            scene_lighting_layout: Some(&lighting_layout),
            pipeline_cache: gpu.pipeline_cache(),
            allow_dispatch: true,
        };
        for variant in [SPLAT_VARIANT, RESOLVE_VARIANT, PROJECT_VARIANT] {
            let v_msaa = variant == PROJECT_VARIANT && msaa_depth;
            pipelines.ensure(&ctx, variant, Some(target_key), v_msaa);
        }
        let buffers = match &mut self.buffers {
            Some(b) => b,
            None => self.buffers.insert(CausticsBuffers::new(gpu, resolution)?),
        };
        buffers.ensure_accum_res(gpu, resolution);

        let origin = view.raster_origin();
        let water_offset = if water_origin_exempt {
            [0.0; 3]
        } else {
            self.global_offset
        };
        let water_origin_world = [
            f64::from(world_from_local.translation.x) + water_offset[0],
            f64::from(world_from_local.translation.y) + water_offset[1],
            f64::from(world_from_local.translation.z) + water_offset[2],
        ];

        // P1-3: Fixed water-origin periodic tile -> zero phase snap when camera crosses grid
        // boundaries and identical world-space caustics across multiple cameras.
        let tile_size_m = periodic_tile_size_m(spectrum);
        let tile_bounds = WorldFieldBounds3d {
            min_xz: [water_origin_world[0], water_origin_world[2]],
            extent_xz: [tile_size_m, tile_size_m],
            height_origin_y: water_origin_world[1],
        };

        let refr_local = refracted_light_dir(sun_toward_local);
        let refr_world = world_from_local
            .transform_vector3(refr_local)
            .normalize_or(Vec3::NEG_Y);

        let (ocean_resolution, patches) = if use_fft && let Some(cfg) = spectrum {
            let b = cfg.bands();
            let o_res = cfg.resolution.max(1);
            (
                o_res,
                [
                    b[0][0].recip(),
                    b[1][0].recip(),
                    b[2][0].recip(),
                    0.5 / o_res as f32,
                ],
            )
        } else {
            (0, [0.0; 4])
        };

        let gerstner = Gerstner::new(&water, elapsed);
        let _time = ocean_time(wave_speed(&water), elapsed);
        let tau = std::f64::consts::TAU;
        let gerstner_phase = [
            (f64::from(gerstner.phase[0]).rem_euclid(tau)) as f32,
            (f64::from(gerstner.phase[1]).rem_euclid(tau)) as f32,
            (f64::from(gerstner.phase[2]).rem_euclid(tau)) as f32,
            0.0,
        ];

        let compute_uniform = CausticsComputeUniform {
            config: [resolution, u32::from(use_fft), ocean_resolution, 0],
            tile_gerstner: [
                tile_size_m,
                tile_size_m.recip(),
                gerstner.amplitude,
                gerstner.frequency,
            ],
            slice_depths: CAUSTIC_SLICE_DEPTHS,
            sun_dir: [
                sun_toward_local.x,
                sun_toward_local.y,
                sun_toward_local.z,
                0.008,
            ],
            patches,
            band_phase: [[0.0; 4]; 3],
            gerstner_phase,
            tile_origin: [0.0; 4],
        };

        let clip_to_relative = view.raster_relative_world_to_clip.inverse();
        let (cloud_bounds, cloud_direction) = board
            .get::<nara_render_3d::ProjectedLightMask>()
            .copied()
            .map_or(([0.0; 4], [0.0; 4]), |cloud| {
                (
                    cloud.relative_to(origin).uniform(),
                    cloud.light_direction.extend(0.0).to_array(),
                )
            });

        let strength = refract_strength_for_water(&water, spectrum);
        let exposure = finite(view.fog_uniform[4][3], 1.0).max(0.0);
        let absorption = water.absorption.map(|v| finite(v, 0.0).clamp(0.0, 64.0));
        let half = water.size * 0.5;

        // P1-4: Full 3x4 affine camera-relative -> water-local transform in f64.
        let water_local_from_rel = relative_to_local_rows_f64(
            local_from_world,
            water_origin_exempt,
            origin,
            camera_origin_exempt,
            self.global_offset,
        );

        let mut exclusions = [[[0.0; 4]; 6]; MAX_WATER_EXCLUSIONS];
        let mut ex_count = 0usize;
        self.exclusion_scratch.clear();
        let mut cam_offset_d = Vec3::ZERO.as_dvec3();
        if !camera_origin_exempt {
            cam_offset_d.x = self.global_offset[0];
            cam_offset_d.y = self.global_offset[1];
            cam_offset_d.z = self.global_offset[2];
        }
        for (idx, &(entity, volume, inverse, world_from_local_ex)) in
            self.exclusions.active.iter().enumerate()
        {
            if !volume.render_layers.intersects(water.render_layers) {
                continue;
            }
            let ex_exempt = self.exclusion_exempt.get(idx).copied().unwrap_or(false);
            let mut ex_offset_d = Vec3::ZERO.as_dvec3();
            if !ex_exempt {
                ex_offset_d.x = self.global_offset[0];
                ex_offset_d.y = self.global_offset[1];
                ex_offset_d.z = self.global_offset[2];
            }
            let cam_in_ex_scene = (origin.as_dvec3() + (cam_offset_d - ex_offset_d)).as_vec3();
            let dist_sq =
                exclusion_distance_sq(&volume, inverse, world_from_local_ex, cam_in_ex_scene);
            self.exclusion_scratch.push((dist_sq, entity, idx));
        }
        if self.exclusion_scratch.len() > MAX_WATER_EXCLUSIONS {
            let cmp = |a: &(f64, Entity, usize), b: &(f64, Entity, usize)| {
                a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1))
            };
            self.exclusion_scratch
                .select_nth_unstable_by(MAX_WATER_EXCLUSIONS, cmp);
            self.exclusion_scratch.truncate(MAX_WATER_EXCLUSIONS);
        }
        for &(_, _, idx) in &self.exclusion_scratch {
            let (_, volume, inverse, _) = self.exclusions.active[idx];
            let Some(half_extents) = volume.half_extents() else {
                continue;
            };
            let ex_exempt = self.exclusion_exempt.get(idx).copied().unwrap_or(false);
            let ex_rows = relative_to_local_rows_f64(
                inverse,
                ex_exempt,
                origin,
                camera_origin_exempt,
                self.global_offset,
            );
            let (shape_flag, hull_a, hull_b) = match volume.shape {
                nara_render_data_3d::WaterExclusionShape3d::Box { .. } => (0.0, [0.0; 4], [0.0; 4]),
                nara_render_data_3d::WaterExclusionShape3d::Cylinder { .. } => {
                    (1.0, [0.0; 4], [0.0; 4])
                }
                nara_render_data_3d::WaterExclusionShape3d::Hull {
                    half_length,
                    half_beam,
                    keel_y,
                    deck_y,
                    bow_power,
                    stern_power,
                    transom_ratio,
                    wall_inset,
                } => (
                    2.0,
                    [half_length, half_beam, keel_y, deck_y],
                    [bow_power, stern_power, transom_ratio, wall_inset],
                ),
            };
            exclusions[ex_count] = [
                ex_rows[0],
                ex_rows[1],
                ex_rows[2],
                [half_extents.x, half_extents.y, half_extents.z, shape_flag],
                hull_a,
                hull_b,
            ];
            ex_count += 1;
        }

        let project_uniform = CausticsProjectUniform {
            clip_to_relative: clip_to_relative.to_cols_array_2d(),
            region: view.render_region(),
            caustics_bounds: [0.0, 0.0, tile_size_m.recip(), tile_size_m.recip()],
            slice_depths: CAUSTIC_SLICE_DEPTHS,
            water_params: [strength, dispersion_scale, exposure, 26.0],
            absorption: [absorption.x, absorption.y, absorption.z, ex_count as f32],
            sun_toward: [
                sun_toward_world.x,
                sun_toward_world.y,
                sun_toward_world.z,
                if water.infinite_ocean { 0.0 } else { 1.0 },
            ],
            refracted_light_local: [refr_local.x, refr_local.y, refr_local.z, 0.0],
            refracted_light_world: [refr_world.x, refr_world.y, refr_world.z, 0.0],
            light_direction: [sun_light_dir.x, sun_light_dir.y, sun_light_dir.z, 0.0],
            cloud_bounds,
            cloud_direction,
            water_half_extents: [half.x, half.y, 0.0, 0.0],
            water_local_from_rel,
            exclusions,
        };

        let comp_upload = gpu.upload_buffer(
            "water_caustics_comp_upload",
            wgpu::BufferUsages::COPY_SRC,
            bytemuck::bytes_of(&compute_uniform),
        )?;
        let proj_upload = gpu.upload_buffer(
            "water_caustics_proj_upload",
            wgpu::BufferUsages::COPY_SRC,
            bytemuck::bytes_of(&project_uniform),
        )?;
        gpu.encoder().copy_buffer_to_buffer(
            &comp_upload,
            0,
            &buffers.compute_uniform,
            0,
            size_of::<CausticsComputeUniform>() as u64,
        );
        gpu.encoder().copy_buffer_to_buffer(
            &proj_upload,
            0,
            &buffers.project_uniform,
            0,
            size_of::<CausticsProjectUniform>() as u64,
        );

        let pipelines = &self.pipelines.as_ref().expect("ensured pipelines").1;
        let disp_tex = disp_view.unwrap_or_else(|| buffers.flat_ocean.clone());
        let norm_tex = norm_view.unwrap_or_else(|| buffers.flat_ocean.clone());
        let out_tex = caustics_out.clone();
        let stats = self.binding_stats.as_ref();
        let compute_group = buffers.compute_groups.optional(
            [disp_tex.clone(), norm_tex.clone(), out_tex.clone()],
            [
                ocean_residency,
                ocean_residency,
                Some(caustics_out_residency),
            ],
            || {
                if let Some(s) = stats {
                    s.0.fetch_add(1, Ordering::Relaxed);
                }
                nara_render_core::gpu::GpuContext::create_bind_group(
                    &device,
                    &wgpu::BindGroupDescriptor {
                        label: Some("nara_water_caustics_compute_bg"),
                        layout: &pipelines.compute_layout,
                        entries: &[
                            wgpu::BindGroupEntry {
                                binding: 0,
                                resource: buffers.compute_uniform.as_entire_binding(),
                            },
                            texture_entry(1, &disp_tex),
                            texture_entry(2, &norm_tex),
                            sampler_entry(3, &pipelines.linear_repeat),
                            wgpu::BindGroupEntry {
                                binding: 4,
                                resource: buffers.accum_buffer.as_entire_binding(),
                            },
                            texture_entry(5, &out_tex),
                        ],
                    },
                )
            },
        );

        // Dispatch cs_splat then ALWAYS matching-dimension cs_resolve (inline resets atomic buffer to 0).
        gpu.record_scope("world.water_caustics.compute", |gpu| {
            let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("nara_water_caustics_splat_resolve"),
                timestamp_writes: None,
            });
            let splat_wg = dispatch::dispatch_workgroups_2d(
                [resolution, resolution],
                WATER_CAUSTICS_CS_SPLAT_WORKGROUP_SIZE,
            );
            pass.set_pipeline(pipelines.splat.as_ref().unwrap());
            pass.set_bind_group(0, &compute_group, &[]);
            pass.dispatch_workgroups(splat_wg[0], splat_wg[1], splat_wg[2]);

            let resolve_wg = dispatch::dispatch_workgroups_2d(
                [resolution, resolution],
                WATER_CAUSTICS_CS_RESOLVE_WORKGROUP_SIZE,
            );
            pass.set_pipeline(pipelines.resolve.as_ref().unwrap());
            pass.set_bind_group(0, &compute_group, &[]);
            pass.dispatch_workgroups(resolve_wg[0], resolve_wg[1], resolve_wg[2]);
        });

        let cloud = board.optional_read(crate::CLOUD_LIGHT_MASK)?;
        let (cloud_tex, cloud_residency): (wgpu::TextureView, Option<GpuAllocationId>) = match cloud
        {
            Some((tex, id)) => (tex.clone(), Some(id)),
            None => (buffers.white.clone(), None),
        };
        let (depth_tex, depth_residency, proj_layout, proj_cache) = if msaa_depth {
            (
                view.raster_depth
                    .expect("checked msaa raster_depth")
                    .clone(),
                view.raster_depth_residency,
                &pipelines.project_layout_msaa,
                &mut buffers.project_groups_msaa,
            )
        } else {
            (
                opaque_depth.clone(),
                view.opaque_depth_residency,
                &pipelines.project_layout,
                &mut buffers.project_groups,
            )
        };
        let project_group = proj_cache.optional(
            [depth_tex.clone(), out_tex.clone(), cloud_tex.clone()],
            [
                depth_residency,
                Some(caustics_out_residency),
                cloud_residency,
            ],
            || {
                if let Some(s) = stats {
                    s.0.fetch_add(1, Ordering::Relaxed);
                }
                nara_render_core::gpu::GpuContext::create_bind_group(
                    &device,
                    &wgpu::BindGroupDescriptor {
                        label: Some("nara_water_caustics_project_bg"),
                        layout: proj_layout,
                        entries: &[
                            wgpu::BindGroupEntry {
                                binding: 0,
                                resource: buffers.project_uniform.as_entire_binding(),
                            },
                            texture_entry(1, &depth_tex),
                            texture_entry(2, &out_tex),
                            texture_entry(3, &cloud_tex),
                            sampler_entry(4, &pipelines.linear_repeat),
                            sampler_entry(5, &pipelines.linear_clamp),
                        ],
                    },
                )
            },
        );
        buffers.active_project = Some((target_key, msaa_depth, project_group));
        gpu.record_draw_calls(1);

        // Publish metadata with owning water_entity & light_direction so WaterFeature3d gates
        // off legacy Voronoi ONLY on this entity and VolumetricFogFeature3d validates entity & light.
        board.insert(WaterCausticsMetadata3d {
            water_entity,
            bounds: tile_bounds,
            slice_depths: CAUSTIC_SLICE_DEPTHS,
            strength,
            shaft_strength: (strength * 0.85).clamp(0.0, 2.0),
            dispersion_scale,
            refracted_light_dir: refr_world.to_array(),
            light_direction: sun_light_dir.to_array(),
            resolution,
        });
        Ok(())
    }

    fn draw(
        &mut self,
        pass: &mut wgpu::RenderPass<'_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let (Some((_, pipelines)), Some(buffers)) = (&self.pipelines, &mut self.buffers) else {
            return Ok(());
        };
        let Some((key, msaa_depth, group)) = buffers.active_project.take() else {
            return Ok(());
        };
        let Some(pipeline) = pipelines.project.get(&(key, msaa_depth)) else {
            return Ok(());
        };
        let Some(scene_lighting) = board.attachments().scene_lighting_group else {
            return Err(WgpuRenderError::InvalidTarget(
                "WaterCausticsFeature3d requires scene lighting bindings",
            ));
        };
        pass.insert_debug_marker("world.water_caustics.project");
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, scene_lighting, &[]);
        pass.set_bind_group(1, &group, &[]);
        pass.draw(0..3, 0..1);
        Ok(())
    }

    fn publish_view_metadata(&self, _view: &ExtractedView, _metadata: &mut ViewMetadata) {}

    fn clear_caches(&mut self) {
        self.pipelines = None;
        self.buffers = None;
    }
}
