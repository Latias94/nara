mod foam;
mod gpu;
mod ocean;
mod reflection;
mod river;
mod surface;
use crate::hydrology::{ExclusionQuery, Exclusions, MAX_WATER_EXCLUSIONS, exclusion_distance_sq};
use nara_render_data_3d::WorldBudgetCount3d;
pub use surface::{WaterSurfaceError, WaterSurfaceHook, WaterSurfaceParams3d};
#[cfg(test)]
mod sampling_tests;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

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
    gpu::{GridKey, WaterBindings, WaterGpu, WaterUploadLayout},
    reflection::{CachedReflectionOutput, PlanarReflection, ReflectionHistoryCache},
};

pub use crate::water_presets::{WaterPreset3d, WaterSurfaceSample3d, WaterSurfaceSampler3d};
use crate::{OceanSpectrumConfig, River3d, Water3d, WaterPhase3d};
pub(crate) use reflection::install_planar_reflection_extraction;
pub use reflection::{
    AlwaysRenderPlanarReflection, PlanarReflectionEnvironmentOverrides, PlanarReflectionError,
    PlanarReflectionGuard, PlanarReflectionRefreshPolicy, PlanarReflectionView3d,
    WaterPlanarReflection, WaterPlanarReflectionBundle, WaterPlanarReflectionRig3d,
    WaterPlanarReflections, plan_planar_reflection_view,
};

const CLIPMAP_RINGS: u32 = 10;
const CLIPMAP_DIAMETER: f32 = 16.0;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct PixelWater {
    density: f32,
    specular_steps: u32,
    grid_phase: [f32; 2],
}

impl PixelWater {
    fn new(water: Water3d, origin: [f64; 3]) -> Self {
        let density = finite(water.pixel_ripple_texels_per_meter, 0.0);
        let density = if density > 0.0 {
            density.clamp(1e-6, 1e6)
        } else {
            0.0
        };
        // Keep only the fractional texel at the raster origin, even after a world rebase.
        let grid_phase =
            [origin[0], origin[2]].map(|axis| (axis * f64::from(density)).rem_euclid(1.0) as f32);
        Self {
            density,
            specular_steps: water.specular_steps,
            grid_phase,
        }
    }
}

#[test]
fn pixel_pond_packs_world_grid_phase_and_specular_steps() {
    let pond = WaterPreset3d::PixelPond.water();
    let pixel = PixelWater::new(pond, [1.03125, 0.0, -0.03125]);
    assert_eq!(
        bytemuck::cast::<_, [u32; 4]>(pixel),
        [8.0_f32.to_bits(), 3, 0.25_f32.to_bits(), 0.75_f32.to_bits()]
    );
    for density in [0.0, -1.0, f32::NAN, f32::INFINITY] {
        let water = Water3d::default().with_pixel_ripple_texels_per_meter(density);
        assert_eq!(
            bytemuck::cast::<_, [u32; 4]>(PixelWater::new(water, [1.0; 3])),
            [0; 4]
        );
    }
}

#[repr(C, align(16))]
#[derive(Clone, Copy, Pod, Zeroable)]
struct WaterUniform {
    relative_from_local: [[f32; 4]; 4],
    normal_from_local: [[f32; 4]; 3],
    world_normal_to_view: [[f32; 4]; 3],
    viewport: [f32; 4],
    scene_bounds: [f32; 4],
    attachment: [f32; 4],
    geometry: [f32; 4],
    phase: [f32; 4],
    band_phase: [[f32; 4]; 3],
    ring_anchors: [[f32; 4]; CLIPMAP_RINGS as usize],
    shore_phase: [f32; 4],
    caustic_phase: [f32; 4],
    detail_phase: [f32; 4],
    shallow: [f32; 4],
    deep: [f32; 4],
    absorption: [f32; 4],
    foam: [f32; 4],
    optical: [f32; 4],
    subsurface: [f32; 4],
    ocean: [f32; 4],
    wave: [f32; 4],
    clipmap: [f32; 4],
    foam_region: [f32; 4],
    control: [u32; 4],
    reflection: [f32; 4],
    sky_horizon: [f32; 4],
    sky_zenith: [f32; 4],
    cloud_shadow_bounds: [f32; 4],
    cloud_shadow_direction: [f32; 4],
    hydrology: [f32; 4],
    origin_count: [f32; 4],
    custom_params: [f32; 4],
    pixel: PixelWater,
    exclusions: [[[f32; 4]; 4]; MAX_WATER_EXCLUSIONS],
}

const _: () = {
    use std::mem::offset_of;

    assert!(size_of::<PixelWater>() == 16);
    assert!(offset_of!(WaterUniform, pixel) == 800);
    assert!(offset_of!(WaterUniform, exclusions) == 816);
    assert!(size_of::<WaterUniform>() == 816 + 64 * MAX_WATER_EXCLUSIONS);
    assert!(size_of::<WaterUniform>() <= 16 * 1024);
    assert!(offset_of!(WaterUniform, relative_from_local) == 0);
    assert!(offset_of!(WaterUniform, normal_from_local) == 64);
    assert!(offset_of!(WaterUniform, world_normal_to_view) == 112);
    assert!(offset_of!(WaterUniform, viewport) == 160);
    assert!(offset_of!(WaterUniform, scene_bounds) == 176);
    assert!(offset_of!(WaterUniform, attachment) == 192);
    assert!(offset_of!(WaterUniform, geometry) == 208);
    assert!(offset_of!(WaterUniform, phase) == 224);
    assert!(offset_of!(WaterUniform, band_phase) == 240);
    assert!(offset_of!(WaterUniform, ring_anchors) == 288);
    assert!(offset_of!(WaterUniform, shore_phase) == 448);
    assert!(offset_of!(WaterUniform, caustic_phase) == 464);
    assert!(offset_of!(WaterUniform, detail_phase) == 480);
    assert!(offset_of!(WaterUniform, shallow) == 496);
    assert!(offset_of!(WaterUniform, deep) == 512);
    assert!(offset_of!(WaterUniform, absorption) == 528);
    assert!(offset_of!(WaterUniform, foam) == 544);
    assert!(offset_of!(WaterUniform, optical) == 560);
    assert!(offset_of!(WaterUniform, subsurface) == 576);
    assert!(offset_of!(WaterUniform, ocean) == 592);
    assert!(offset_of!(WaterUniform, wave) == 608);
    assert!(offset_of!(WaterUniform, clipmap) == 624);
    assert!(offset_of!(WaterUniform, foam_region) == 640);
    assert!(offset_of!(WaterUniform, control) == 656);
    assert!(offset_of!(WaterUniform, reflection) == 672);
    assert!(offset_of!(WaterUniform, sky_horizon) == 688);
    assert!(offset_of!(WaterUniform, sky_zenith) == 704);
    assert!(offset_of!(WaterUniform, cloud_shadow_bounds) == 720);
    assert!(offset_of!(WaterUniform, cloud_shadow_direction) == 736);
};

impl WaterUniform {
    fn pack_exclusions(
        &mut self,
        exclusions: &Exclusions,
        origin: Vec3,
        layers: nara_render_data::RenderLayers,
        scratch: &mut Vec<(f64, Entity, usize)>,
    ) -> WorldBudgetCount3d {
        scratch.clear();
        for (index, &(entity, volume, inverse, world_from_local)) in
            exclusions.active.iter().enumerate()
        {
            if !volume.render_layers.intersects(layers) {
                continue;
            }
            let dist_sq = exclusion_distance_sq(&volume, inverse, world_from_local, origin);
            scratch.push((dist_sq, entity, index));
        }
        let submitted = scratch.len();
        let cmp = |a: &(f64, Entity, usize), b: &(f64, Entity, usize)| {
            a.0.total_cmp(&b.0)
                .then_with(|| a.1.index().cmp(&b.1.index()))
        };
        if submitted > MAX_WATER_EXCLUSIONS {
            scratch.select_nth_unstable_by(MAX_WATER_EXCLUSIONS, cmp);
            scratch.truncate(MAX_WATER_EXCLUSIONS);
        }
        scratch.sort_unstable_by(cmp);
        let mut count = 0;
        for &(_, _, index) in scratch.iter() {
            let (_, volume, inverse, _) = exclusions.active[index];
            let mut relative = Mat4::from(inverse).as_dmat4();
            relative.w_axis = relative * origin.as_dvec3().extend(1.0);
            let mut rows = relative.as_mat4().transpose().to_cols_array_2d();
            let cylinder = matches!(volume.shape, crate::WaterExclusionShape3d::Cylinder { .. });
            rows[3] = volume
                .half_extents()
                .expect("active volume")
                .extend(u32::from(cylinder) as f32)
                .to_array();
            self.exclusions[count] = rows;
            count += 1;
        }
        self.origin_count[3] = count as f32;
        WorldBudgetCount3d::new(submitted, count)
    }
}

struct WaterDraw {
    pipeline: wgpu::RenderPipeline,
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
    prepared: Option<gpu::WaterPipelineCache>,
    recipe_hooks: Mutex<HashMap<u64, surface::Shader>>,
    backend: Option<wgpu::Backend>,
    extraction: SurfaceExtraction<Water3d>,
    surfaces: Vec<ExtractedWater>,
    foam_pose_path: FoamPosePath,
    foam_poses: Vec<FoamPose>,
    visible: HashMap<nara_render_core::RenderViewId, VisibleWater>,
    reflections: HashMap<Entity, (Handle<RenderImage2d>, PlanarReflection)>,
    reflection_history: Option<Arc<Mutex<ReflectionHistoryCache>>>,
    staged_reflections: Vec<StagedReflection>,
    elapsed: f64,
    phase: WaterPhase3d,
    river_query: Option<QueryState<(Entity, &'static River3d)>>,
    rivers: HashMap<Entity, river::RiverRibbon>,
    environment: EnvironmentSnapshot3d,
    interactors: Vec<WorldInteractorSample>,
    gpu: Option<WaterGpu>,
    world_id: Option<WorldId>,
    exclusion_query: Option<QueryState<ExclusionQuery<'static>>>,
    exclusions: Exclusions,
    exclusion_scratch: Vec<(f64, Entity, usize)>,
    exclusion_stats: WorldBudgetCount3d,
    hooks: HashMap<Entity, (surface::Shader, WaterSurfaceParams3d)>,
    lighting: Option<wgpu::BindGroup>,
    bytes: Vec<u8>,
    pending: Vec<PendingWater>,
    draws: Vec<WaterDraw>,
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
    fn recipes(
        &self,
        view: &EffectPsoView3d,
        out: &mut Vec<EffectPsoRecipeKey3d>,
        river: bool,
        fft: bool,
        hook: Option<&surface::Shader>,
    ) {
        if self.compute_unavailable || view.depth_format.is_none() {
            return;
        }
        // The low bit distinguishes the two vertex layouts. Zero digest denotes stock.
        let mut variant = u64::from(river);
        if let Some(shader) = hook {
            variant |= (u64::from_le_bytes(shader.digest[..8].try_into().unwrap()) << 2) | 2;
            self.recipe_hooks
                .lock()
                .unwrap()
                .insert(variant, shader.clone());
        }
        let key = EffectPsoRecipeKey3d {
            owner: OWNER,
            pass: EffectPsoPassKind::OpaqueComposite,
            view: *view,
            variant,
        };
        if !out.contains(&key) {
            out.push(key);
        }
        let fixed = EffectPsoView3d {
            color_format: wgpu::TextureFormat::Rgba16Float,
            depth_format: None,
            sample_count: 1,
        };
        let count = if fft && !self.fft_unavailable {
            ocean::OceanCompute::ENTRIES.len()
        } else {
            0
        };
        for variant in FOAM..=count as u64 {
            let key = EffectPsoRecipeKey3d {
                owner: OWNER,
                pass: EffectPsoPassKind::Compute,
                view: fixed,
                variant,
            };
            if !out.contains(&key) {
                out.push(key);
            }
        }
    }
    /// Current prepared FFT displacement and normal/Jacobian views for an entity.
    /// Layers are ordered swell, mid waves, capillary. XYZ is water-local displacement or
    /// an upward local normal. Alpha is instantaneous whitecap coverage or the Jacobian.
    pub fn ocean_maps(&self, entity: Entity) -> Option<(&wgpu::TextureView, &wgpu::TextureView)> {
        let maps = self.gpu.as_ref()?.oceans.get(&entity)?;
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
        self.draws
            .iter()
            .find(|draw| draw.entity == entity)
            .and_then(|draw| Some((&draw.foam, draw.foam_layer?)))
    }
}

impl RenderFeature3d for WaterFeature3d {
    fn collect_pso_recipes(&self, view: &EffectPsoView3d, out: &mut Vec<EffectPsoRecipeKey3d>) {
        for &index in self.visible.values().flat_map(|v| &v.surfaces) {
            let water = &self.surfaces[index];
            self.recipes(
                view,
                out,
                water.is_river,
                matches!(
                    water.surface.component.wave_model,
                    crate::WaterWaveModel::FftSpectrum(_)
                ),
                self.hooks.get(&water.surface.entity).map(|(s, _)| s),
            );
        }
    }
    fn collect_pso_recipes_for_world(
        &self,
        world: &World,
        view: &EffectPsoView3d,
        out: &mut Vec<EffectPsoRecipeKey3d>,
    ) {
        use nara_scene::spatial::{GlobalTransform, InheritedVisibility};
        if self.compute_unavailable {
            return;
        }
        // Optional query data still needs a registered component ID in a read-only
        // World. Look hooks up separately so stock-only scenes work before registration.
        if let Some(query) =
            QueryState::<(Entity, &Water3d, &GlobalTransform, &InheritedVisibility)>::try_new(world)
        {
            for (entity, water, transform, visible) in query.iter_manual(world) {
                if visible.get()
                    && water.has_surface()
                    && water.render_layers != nara_render_data::RenderLayers::NONE
                    && Surface::new(entity, (), transform.affine()).is_some()
                {
                    self.recipes(
                        view,
                        out,
                        false,
                        matches!(water.wave_model, crate::WaterWaveModel::FftSpectrum(_)),
                        world
                            .get::<WaterSurfaceHook>(entity)
                            .and_then(WaterSurfaceHook::shader),
                    );
                }
            }
        }
        if let Some(query) = QueryState::<(Entity, &River3d)>::try_new(world) {
            for (entity, river) in query.iter_manual(world) {
                if !river.hydrology_only
                    && river.render_layers != nara_render_data::RenderLayers::NONE
                    && river.local_stations().is_some()
                {
                    self.recipes(
                        view,
                        out,
                        true,
                        false,
                        world
                            .get::<WaterSurfaceHook>(entity)
                            .and_then(WaterSurfaceHook::shader),
                    );
                }
            }
        }
    }
    fn prewarm_pso(
        &mut self,
        ctx: &EffectPsoContext3d<'_>,
        key: &EffectPsoRecipeKey3d,
    ) -> PsoPrewarmOutcome {
        use PsoPrewarmOutcome::*;
        if key.owner != OWNER {
            return Unsupported;
        }
        let Some(layout) = ctx.scene_lighting_layout else {
            return Unsupported;
        };
        let river = key.variant & 1 != 0;
        let mut hook = None;
        let target = match key.pass {
            EffectPsoPassKind::OpaqueComposite => {
                let Some(target) = crate::gpu::PipelineKey::effect(key.view) else {
                    return Unsupported;
                };
                if key.variant > 1 {
                    hook = self.recipe_hooks.lock().unwrap().get(&key.variant).cloned();
                    if hook.is_none() {
                        return Unsupported;
                    }
                }
                Some(target)
            }
            EffectPsoPassKind::Compute
                if key.variant <= ocean::OceanCompute::ENTRIES.len() as u64 =>
            {
                None
            }
            _ => return Unsupported,
        };
        let live = self.gpu.is_some();
        let current = self
            .gpu
            .as_ref()
            .map(|gpu| &gpu.cache)
            .or(self.prepared.as_ref());
        if let Some(cache) = current {
            if cache.device != *ctx.device {
                self.gpu = None;
                self.prepared = None;
            } else if match target {
                Some(target) => cache.resident(target, river, hook.as_ref()),
                None if key.variant == FOAM => live || cache.foam.is_some(),
                None => cache
                    .ocean_compute
                    .as_ref()
                    .is_some_and(|o| o.resident((key.variant - FFT_START) as usize)),
            } {
                return Resident { cache_hit: true };
            }
        }
        if !ctx.allow_dispatch {
            return Pending;
        }
        let cache = match &mut self.gpu {
            Some(gpu) => &mut gpu.cache,
            None => self.prepared.get_or_insert_with(|| {
                gpu::WaterPipelineCache::new(ctx.device, ctx.pipeline_cache, layout)
            }),
        };
        match target {
            Some(_) => {
                cache.pipeline(ctx.device, key.view, river, hook.as_ref());
            }
            None if key.variant == FOAM => {
                cache.foam = Some(foam::FoamCompute::new(ctx.device, ctx.pipeline_cache))
            }
            None => cache
                .ocean_compute
                .get_or_insert_with(|| ocean::OceanCompute::new(ctx.device))
                .ensure(
                    ctx.device,
                    ctx.pipeline_cache,
                    (key.variant - FFT_START) as usize,
                ),
        }
        Resident { cache_hit: false }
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
            flags: nara_render_3d::FeatureFlags::SCENE_COLOR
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
        if let Some(gpu) = &mut self.gpu {
            gpu.finish_target(frame, submitted);
        }
        let target = (frame.target().logical_id(), frame.presentation_stamp());
        let mut index = 0;
        while index < self.staged_reflections.len() {
            if self.staged_reflections[index].target == target {
                let staged = self.staged_reflections.swap_remove(index);
                if submitted && let Some(history) = &self.reflection_history {
                    history
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .store_gpu(staged.image, staged.output);
                }
            } else {
                index += 1;
            }
        }
    }

    fn finish_frame_extraction(&mut self, submitted: bool) {
        self.draws.clear();
        self.lighting = None;
        if !submitted {
            self.staged_reflections.clear();
        }
        if let Some(gpu) = &mut self.gpu {
            gpu.finish_frame(submitted);
        }
    }

    fn inspect_demand(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        if self.compute_unavailable {
            self.visible.clear();
            self.surfaces.clear();
            return;
        }
        self.extraction.capture(world, frames);
        self.surfaces.clear();
        self.surfaces.extend(
            self.extraction
                .surfaces
                .drain(..)
                .map(|surface| ExtractedWater {
                    surface,
                    is_river: false,
                }),
        );
        let origin = world
            .get_resource::<WorldOriginOffset3d>()
            .copied()
            .unwrap_or_default();
        if self.world_id != Some(world.id()) {
            self.exclusion_query = None;
            self.river_query = None;
            self.rivers.clear();
        }
        if self.river_query.is_none() {
            self.river_query = QueryState::try_new(world);
        }
        if let Some(query) = &mut self.river_query {
            query.update_archetypes(world);
            self.rivers
                .retain(|entity, _| query.get_manual(world, *entity).is_ok());
            for (entity, river) in query.iter_manual(world) {
                if river.hydrology_only {
                    self.rivers.remove(&entity);
                    continue;
                }
                if self
                    .rivers
                    .get(&entity)
                    .is_none_or(|entry| entry.authored != *river)
                {
                    self.rivers.remove(&entity);
                    if let Some(ribbon) = river::RiverRibbon::new(river) {
                        self.rivers.insert(entity, ribbon);
                    }
                }
            }
            self.surfaces
                .extend(query.iter_manual(world).filter_map(|(entity, _)| {
                    let ribbon = self.rivers.get(&entity)?;
                    let anchor = origin.world_f64_to_local(ribbon.anchor);
                    Surface::new(
                        entity,
                        ribbon.material(),
                        Affine3A::from_translation(anchor),
                    )
                    .map(|surface| ExtractedWater {
                        surface,
                        is_river: true,
                    })
                }));
        }
        self.hooks.clear();
        self.exclusions.active.clear();
        self.exclusions.stats = WorldBudgetCount3d::default();
        self.exclusion_stats = WorldBudgetCount3d::default();
        if !self.surfaces.is_empty() {
            if self.exclusion_query.is_none() {
                self.exclusion_query = QueryState::try_new(world);
            }
            if let Some(query) = &mut self.exclusion_query {
                query.update_archetypes(world);
                self.exclusions.capture_all(
                    query.iter_manual(world),
                    world.get_resource::<nara_render_data::CameraPresentationPoses>(),
                );
            }
            for ExtractedWater { surface, .. } in &self.surfaces {
                let entity = surface.entity;
                if let Some(shader) = world
                    .get::<WaterSurfaceHook>(entity)
                    .and_then(WaterSurfaceHook::shader)
                {
                    let params = world
                        .get::<WaterSurfaceParams3d>(entity)
                        .copied()
                        .unwrap_or_default();
                    self.hooks.insert(entity, (shader.clone(), params));
                }
            }
        }
        // Keep queued custom recipes available across device resets, but release
        // shader sources when their last surface disappears or changes hooks.
        self.recipe_hooks.get_mut().unwrap().retain(|_, shader| {
            self.hooks
                .values()
                .any(|(live, _)| live.digest == shader.digest)
        });
        self.interactors.clear();
        if !self.surfaces.is_empty() {
            self.interactors.extend(world_interactor_samples(world));
        }
        self.environment = EnvironmentSnapshot3d::capture(world);
        self.visible.clear();
        let wakes = wake_count(self.interactors.iter().copied());
        for view in frames.iter().flat_map(|frame| frame.views()) {
            let Some(mask) = self.extraction.view_layers.get(&view.id) else {
                continue;
            };

            let frustum = SurfaceFrustum::new(view);
            let mut surfaces = self
                .surfaces
                .iter()
                .enumerate()
                .filter(|(_, ExtractedWater { surface, is_river })| {
                    mask.sees(surface.entity, surface.component.render_layers)
                        && surface.component.has_surface()
                        && frustum.as_ref().is_none_or(|frustum| {
                            if *is_river {
                                let ribbon = &self.rivers[&surface.entity];
                                return frustum.intersects(
                                    ribbon.bounds,
                                    surface.world_from_local,
                                    0.0,
                                );
                            }
                            water_visible(frustum, surface, self.environment, wakes)
                        })
                })
                .collect::<Vec<_>>();
            // Nearer surfaces get history first. Entity ID breaks equal-distance ties.
            let eye = view
                .mapping_3d()
                .and_then(|map| map.camera_world_position())
                .unwrap_or(Vec3::ZERO);
            surfaces.sort_unstable_by(|(_, a), (_, b)| {
                let distance = |surface: &Surface<Water3d>| {
                    if surface.component.infinite_ocean {
                        return 0.0;
                    }
                    Vec3::from(surface.world_from_local.translation)
                        .as_dvec3()
                        .distance_squared(eye.as_dvec3())
                };
                a.is_river.cmp(&b.is_river).then_with(|| {
                    distance(&a.surface)
                        .total_cmp(&distance(&b.surface))
                        .then_with(|| a.surface.entity.cmp(&b.surface.entity))
                })
            });
            if !surfaces.is_empty() {
                let needs_history = wakes != 0
                    || surfaces.iter().any(|(_, entry)| {
                        matches!(
                            entry.surface.component.wave_model,
                            crate::WaterWaveModel::FftSpectrum(_)
                        )
                    })
                    || self
                        .gpu
                        .as_ref()
                        .is_some_and(|gpu| gpu.has_wake_history(view.id));
                let foam_layers = if needs_history {
                    surfaces
                        .iter()
                        .take_while(|(_, surface)| !surface.is_river)
                        .count()
                        .min(gpu::FOAM_LAYERS_PER_VIEW as usize) as u32
                } else {
                    0
                };
                self.visible.insert(
                    view.id,
                    VisibleWater {
                        surfaces: surfaces.into_iter().map(|(index, _)| index).collect(),
                        foam_layers,
                    },
                );
            }
        }
    }
    fn extract(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.inspect_demand(world, frames);
        self.extract_inspected(world, frames);
    }
    fn extract_inspected(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        // Allocate the shared history budget only to submitted views, in dependency order.
        let mut remaining = gpu::FOAM_LAYERS_PER_SUBMISSION;
        for view in frames.iter().flat_map(|frame| frame.views()) {
            if let Some(water) = self.visible.get_mut(&view.id) {
                water.foam_layers = water.foam_layers.min(remaining);
                remaining -= water.foam_layers;
            }
        }
        let origin = world
            .get_resource::<WorldOriginOffset3d>()
            .copied()
            .unwrap_or_default();
        self.foam_poses.clear();
        self.foam_poses.extend(
            self.surfaces
                .iter()
                .map(|entry| self.foam_pose_path.capture(world, &entry.surface, origin)),
        );
        let elapsed = water_elapsed_from_time(
            world,
            frames.first().and_then(|frame| frame.captured_time()),
        );
        self.draws.clear();
        if self.world_id != Some(world.id()) {
            self.phase = WaterPhase3d::default();
            self.elapsed = 0.0;
            self.staged_reflections.clear();
        }
        if let Some(phase) = world.get_resource::<WaterPhase3d>() {
            self.phase = *phase;
        } else {
            self.phase
                .advance_environment(elapsed - self.elapsed, self.environment.current(elapsed));
        }
        self.elapsed = elapsed;
        if let Some(gpu) = &mut self.gpu {
            if self.world_id == Some(world.id()) {
                gpu.begin_frame(world);
            } else {
                gpu.bindings.clear();
                gpu.oceans.clear();
                gpu.foam_frames.clear();
            }
        }
        self.world_id = Some(world.id());
        self.reflections.clear();
        self.reflection_history = world
            .get_resource::<WaterPlanarReflections>()
            .map(WaterPlanarReflections::history_handle);
        if let Some(reflections) = world.get_resource::<WaterPlanarReflections>() {
            for ExtractedWater { surface, .. } in &self.surfaces {
                if let Some(&WaterPlanarReflection(handle)) =
                    world.get::<WaterPlanarReflection>(surface.entity)
                    && let Some(reflection) = reflections.0.get(&handle)
                {
                    self.reflections
                        .entry(surface.entity)
                        .or_insert_with(|| (handle, reflection.clone()));
                }
            }
        }
    }

    fn prepare(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let view = board.attachments();
        self.draws.clear();
        self.lighting = None;
        self.pending.clear();
        let Some(mask) = self
            .extraction
            .view_layers
            .get(&view.view.id)
            .map(|v| v.layers())
        else {
            return Ok(());
        };
        let origin = view.raster_origin();
        let field = board.submission_field(WorldFieldShared::HYDROLOGY)?;
        let absolute_origin = crate::gpu::effective_temporal(view)
            .world_position_f64(origin)
            .to_array();
        let (hydrology, hydrology_height) = field
            .as_ref()
            .and_then(|_| board.get::<WorldHydrologyFieldMetadata>())
            .map_or(([0.0; 4], 0.0), |metadata| {
                (
                    metadata.bounds.camera_relative_uv_params(absolute_origin),
                    metadata
                        .bounds
                        .camera_relative_height_offset(absolute_origin),
                )
            });
        let frost = nara_render_data_3d::freeze_potential(self.environment.current(self.elapsed));
        let world_normal_to_view = padded_mat3(view_normal_matrix(view));
        let (cloud_shadow_bounds, cloud_shadow_direction) = board
            .get::<nara_render_3d::ProjectedLightMask>()
            .copied()
            .map_or(([0.0; 4], [0.0; 4]), |mut cloud| {
                cloud.origin_xz -= Vec2::new(origin.x, origin.z);
                (
                    cloud.uniform(),
                    (-cloud.light_direction).extend(0.0).to_array(),
                )
            });
        let vp = view.viewport;
        let viewport = [
            vp.physical_x as f32,
            vp.physical_y as f32,
            vp.physical_width as f32,
            vp.physical_height as f32,
        ];
        let width = view.attachment_extent.width as f32;
        let height = view.attachment_extent.height as f32;
        let seconds = (view.temporal.time_seconds % 2048.0) as f32;
        let delta = view.temporal.delta_seconds.clamp(0.0, 3_600.0);
        let packet = gpu.frame_packet();
        let target_key = (packet.target().logical_id(), packet.presentation_stamp());
        let Some(visible) = self.visible.get(&view.view.id) else {
            return Ok(());
        };
        for &index in &visible.surfaces {
            let ExtractedWater { surface, is_river } = &self.surfaces[index];
            let is_river = *is_river;
            let foam_pose = self.foam_poses[index];
            let water = surface.component;
            let mut retain_reflection = None;
            let mut stage_reflection = None;
            let reflection = self
                .reflections
                .get(&surface.entity)
                .filter(|(handle, _)| {
                    let source = RenderTarget::Image(*handle);
                    source != packet.logical_target() && source != packet.target().logical_id()
                })
                .and_then(|(handle, reflection)| {
                    let (output, exposure) =
                        reflection.sample(packet, *handle, view.view.id, gpu.device())?;
                    if reflection.retains_published_output() {
                        retain_reflection = Some(output.clone());
                    }
                    if reflection.caches_history() {
                        stage_reflection = Some((
                            *handle,
                            CachedReflectionOutput::new(
                                view.view.id,
                                gpu.device().clone(),
                                output.clone(),
                                exposure,
                            ),
                        ));
                    }
                    Some((
                        output.native_view()?.clone(),
                        exposure,
                        output.allocation_id(),
                    ))
                });
            if let Some(output) = retain_reflection {
                gpu.retain_for_submission(output);
            }
            if let Some((handle, cached)) = stage_reflection
                && !self
                    .staged_reflections
                    .iter()
                    .any(|staged| staged.target == target_key && staged.image == handle)
            {
                self.staged_reflections.push(StagedReflection {
                    target: target_key,
                    image: handle,
                    output: cached,
                });
            }
            let grid = GridKey::new(water);
            let (elapsed, wind) = water.environment_inputs(self.environment, self.elapsed);
            let time = ocean_time(wave_speed(&water), elapsed);
            let waves = Gerstner::new(&water, elapsed);
            let reflection_mode = if reflection.is_some() {
                if water.planar_reflection_flip_x {
                    -1.0
                } else {
                    1.0
                }
            } else {
                0.0
            };
            let spectrum = water.effective_spectrum(surface.world_from_local, wind);
            let patches = spectrum.map_or(Vec3::ZERO, |config| {
                Vec3::from_array(config.bands().map(|[patch, _, _, _]| patch.recip()))
            });
            let drift = if let Some(config) = spectrum {
                config.wind_direction * config.wind_speed
            } else if let Some(wind) = wind {
                let wind =
                    OceanSpectrumConfig::default().with_world_wind(wind, surface.local_from_world);
                wind.wind_direction * wind.wind_speed
            } else {
                Vec2::ZERO
            } * 0.035;
            // The authored water surface is the phase anchor in absolute world space.
            // Keep its eye-relative lattice in f64 until each periodic GPU phase is reduced.
            let [x, _, z] = surface.local_eye(origin);
            let eye = [x, z].map(|axis| if axis.is_finite() { axis } else { 0.0 });
            let anchor = if grid.clipmap { eye } else { [0.0; 2] };
            let [x, z] = anchor;
            let phase_at = |a: f32, b: f32| x * f64::from(a) + z * f64::from(b);
            let mut band_phase = patches.to_array().map(|inverse| {
                let cycle = |axis: f64| (axis * f64::from(inverse)).rem_euclid(1.0) as f32;
                [cycle(x), cycle(z), 0.0, 0.0]
            });
            // Anchor the periodic caustic lattice when the ocean clipmap recenters.
            band_phase[0][2] = (x * 2.9).rem_euclid(256.0) as f32;
            band_phase[0][3] = (z * 2.9).rem_euclid(256.0) as f32;
            let step = CLIPMAP_DIAMETER / grid.resolution as f32;
            let reach = CLIPMAP_DIAMETER * 0.5 * (1 << (CLIPMAP_RINGS - 1)) as f32;
            let mut anchored = Mat4::from(surface.world_from_local).as_dmat4();
            anchored.w_axis -= origin.as_dvec3().extend(0.0);
            anchored.w_axis += anchored.x_axis * x + anchored.z_axis * z;
            let relative_from_local = anchored.as_mat4().to_cols_array_2d();
            let normal_from_local = Mat3::from(surface.local_from_world.matrix3).transpose();
            let up = normal_from_local.y_axis.normalize_or(Vec3::Y);
            let wakes = select_layered_interactors(
                view.view,
                mask,
                &self.interactors,
                None,
                WAKE_MARGIN,
                |row| wake_affects_surface(row, surface, up),
            )
            .relative_to(origin);
            let interactor_count = wakes.rows().len() as u32;
            let absolute_foam_region = foam_region(water, eye);
            let region = relative_region(absolute_foam_region, anchor);
            let threshold = spectrum.map_or(0.0, |config| config.foam_threshold);
            let fft = u32::from(spectrum.is_some());
            let layer = self.pending.len() as u32;
            let size = if grid.clipmap {
                Vec2::splat(CLIPMAP_DIAMETER)
            } else {
                water.size
            };
            let hook = self.hooks.get(&surface.entity);
            let mut uniform = WaterUniform {
                relative_from_local,
                normal_from_local: padded_mat3(normal_from_local),
                world_normal_to_view,
                viewport,
                scene_bounds: view.scene_color_bounds.to_array(),
                attachment: [width, height, width.recip(), height.recip()],
                geometry: [size.x, size.y, grid.resolution as f32, waves.amplitude],
                phase: [
                    periodic_phase(
                        f64::from(waves.phase[0]) - f64::from(waves.frequency) * phase_at(0.8, 0.6),
                    ),
                    periodic_phase(
                        f64::from(waves.phase[1])
                            - f64::from(waves.frequency * 1.91) * phase_at(-0.6, 0.8),
                    ),
                    periodic_phase(
                        f64::from(waves.phase[2])
                            - f64::from(waves.frequency * 3.23) * phase_at(0.28, -0.96),
                    ),
                    waves.frequency,
                ],
                band_phase,
                ring_anchors: std::array::from_fn(|ring| {
                    let step = f64::from(step) * f64::from(1_u32 << ring);
                    let [fx, fz] = eye.map(|axis| (axis / step).floor());
                    [
                        (fx * step - x) as f32,
                        (fz * step - z) as f32,
                        fx.rem_euclid(2.0) as f32,
                        fz.rem_euclid(2.0) as f32,
                    ]
                }),
                shore_phase: [
                    phase_at(0.72, 0.51),
                    phase_at(8.1, 5.3),
                    phase_at(0.0, 6.7),
                    phase_at(13.4, -9.7),
                ]
                .map(periodic_phase),
                caustic_phase: [
                    periodic_phase(self.phase.flow),
                    periodic_phase(self.phase.ripple),
                    frost,
                    if is_river { 1.0 } else { 0.0 },
                ],
                detail_phase: [
                    periodic_phase(phase_at(4.6, 0.0)),
                    periodic_phase(4.0 * phase_at(0.62, -0.74)),
                    waves.phase[0],
                    0.0,
                ],
                shallow: rgb(water.shallow_color)
                    .min(Vec3::ONE)
                    .extend(0.0)
                    .to_array(),
                deep: rgb(water.deep_color).min(Vec3::ONE).extend(0.0).to_array(),
                absorption: water
                    .absorption
                    .map(|value| finite(value, 0.0).max(0.0))
                    .extend(0.0)
                    .to_array(),
                foam: rgb(water.foam_color)
                    .min(Vec3::ONE)
                    .extend(finite(water.foam_depth, 0.35).max(0.0))
                    .to_array(),
                optical: [
                    finite(water.refraction_strength, 0.025).clamp(0.0, 1.0),
                    finite(water.fresnel_f0, 0.02).clamp(0.0, 1.0),
                    finite(water.roughness, 0.16).clamp(0.045, 1.0),
                    reflection_mode,
                ],
                subsurface: rgb(water.subsurface_color).extend(0.0).to_array(),
                ocean: patches
                    .extend(spectrum.map_or(0.0, |config| config.foam_strength))
                    .to_array(),
                wave: [
                    threshold,
                    seconds,
                    spectrum.map_or(0.65, |config| config.caustic_strength),
                    spectrum.map_or(0.0, |config| config.resolution as f32),
                ],
                clipmap: [(eye[0] - x) as f32, (eye[1] - z) as f32, step, reach],
                foam_region: region,
                control: [
                    fft,
                    layer,
                    interactor_count,
                    if grid.clipmap { CLIPMAP_RINGS } else { 0 },
                ],
                reflection: [
                    finite(water.ssr_strength, Water3d::default().ssr_strength).clamp(0.0, 1.0),
                    reflection
                        .as_ref()
                        .map_or(1.0, |(_, exposure, _)| *exposure),
                    hydrology_height,
                    0.0,
                ],
                sky_horizon: view.lighting.sky_horizon.to_vec3().extend(0.0).to_array(),
                sky_zenith: view.lighting.sky_zenith.to_vec3().extend(0.0).to_array(),
                cloud_shadow_bounds,
                cloud_shadow_direction,
                hydrology,
                origin_count: [
                    absolute_origin[0] as f32,
                    absolute_origin[1] as f32,
                    absolute_origin[2] as f32,
                    0.0,
                ],
                custom_params: hook.map_or([0.0; 4], |(_, params)| {
                    params.custom_params.to_array().map(|v| finite(v, 0.0))
                }),
                pixel: PixelWater::new(water, absolute_origin),
                exclusions: Default::default(),
            };
            let exclusion_stats = uniform.pack_exclusions(
                &self.exclusions,
                origin,
                water.render_layers,
                &mut self.exclusion_scratch,
            );
            self.exclusion_stats
                .record(exclusion_stats.submitted, exclusion_stats.applied);
            let foam = FoamUniform {
                relative_from_local,
                up: up.extend(threshold).to_array(),
                region,
                previous_region: [0.0; 4],
                patch_inv: patches
                    .extend(finite(water.foam_decay_rate, 0.85).clamp(0.0, 32.0))
                    .to_array(),
                band_phase,
                drift_time: [drift.x, drift.y, delta, seconds],
                layers: [layer, 0, fft, interactor_count],
            };
            self.pending.push(PendingWater {
                entity: surface.entity,
                is_river,
                grid,
                uniform,
                foam,
                wake_lifetime: foam::wake_lifetime(&foam, 0.0),
                anchor,
                absolute_foam_region,
                foam_pose,
                wakes,
                reflection: reflection.map(|(view, _, residency)| (view, residency)),
                spectrum,
                time,
            });
        }
        if self.pending.is_empty() {
            return Ok(());
        }
        let (Some(color), Some(depth)) = (view.opaque_scene_color, view.opaque_depth) else {
            return Err(WgpuRenderError::InvalidTarget(
                "Water3d requires opaque color and depth snapshots",
            ));
        };
        let scene_lighting =
            gpu.scene_lighting_layout()
                .cloned()
                .ok_or(WgpuRenderError::InvalidTarget(
                    "Water3d requires the scene lighting layout",
                ))?;
        let state = self.gpu.get_or_insert_with(|| {
            WaterGpu::new(
                gpu,
                self.prepared.take().unwrap_or_else(|| {
                    gpu::WaterPipelineCache::new(
                        gpu.device(),
                        gpu.pipeline_cache(),
                        &scene_lighting,
                    )
                }),
            )
        });
        for draw in &mut self.pending {
            if let Some(config) = draw.spectrum
                && !state.admit_ocean(gpu, draw.entity, config)
            {
                // Preserve geometry and shading with the configured Gerstner waves.
                draw.spectrum = None;
                draw.uniform.control[0] = 0;
                draw.foam.layers[2] = 0;
            }
        }
        let targets = state.foam_targets(
            gpu,
            (view.view.id, mask, visible.foam_layers),
            &mut self.pending,
            view.temporal.reset_geometry,
        )?;
        let limits = gpu.device().limits();
        let layout = WaterUploadLayout::new(&limits);
        let size = layout
            .stride
            .checked_mul(self.pending.len())
            .filter(|&bytes| bytes <= u32::MAX as usize && bytes as u64 <= limits.max_buffer_size)
            .ok_or(WgpuRenderError::Capacity("water parameters"))?;
        self.bytes.clear();
        self.bytes
            .try_reserve(size)
            .map_err(|_| WgpuRenderError::Capacity("water parameters"))?;
        self.bytes.resize(size, 0);
        for (draw, bytes) in self
            .pending
            .iter()
            .zip(self.bytes.chunks_exact_mut(layout.stride))
        {
            layout.pack(draw, bytes);
        }
        let (source, parameters) = state.upload_parameters(gpu, &self.bytes)?;
        self.lighting = Some(state.cache.lighting.prepare(gpu, view, board)?);
        state.bindings.retain(|entry| {
            entry
                .residency
                .iter()
                .flatten()
                .all(|token| token.is_live())
        });
        for (ordinal, draw) in self.pending.drain(..).enumerate() {
            let offset = ordinal * layout.stride;
            let (index, count, ring_start, vertices) = if draw.is_river {
                let buffers = self.rivers.get_mut(&draw.entity).unwrap().buffers(gpu)?;
                (buffers.indices, buffers.count, 0, Some(buffers.vertices))
            } else {
                let grid = state.grid(gpu, draw.grid)?;
                (grid.indices.clone(), grid.count, grid.ring_start, None)
            };
            let hook = self.hooks.get(&draw.entity).map(|(shader, _)| shader);
            let pipeline = state.cache.pipeline(
                gpu.device(),
                EffectPsoView3d {
                    color_format: view.color_format,
                    depth_format: Some(view.depth_format),
                    sample_count: view.sample_count,
                },
                draw.is_river,
                hook,
            );
            let (displacement, normal) = if let Some(config) = draw.spectrum {
                let maps = state.ocean(
                    gpu,
                    draw.entity,
                    ocean::OceanUniform::new(config, draw.time),
                    (&source, (offset + layout.ocean) as u64),
                );
                (maps.displacement.clone(), maps.normal.clone())
            } else {
                (state.flat_ocean.clone(), state.flat_ocean.clone())
            };
            let use_foam = targets.writable
                && (draw.spectrum.is_some() || draw.wake_lifetime > 0.0)
                && draw.foam.layers[0] < visible.foam_layers;
            let foam = if use_foam {
                &targets.current
            } else {
                &state.flat_ocean
            };
            let (reflection, reflection_residency) = draw
                .reflection
                .map_or_else(|| (color.clone(), None), |(view, id)| (view, Some(id)));
            let textures = [
                color.clone(),
                depth.clone(),
                reflection,
                displacement,
                normal,
                foam.clone(),
                targets.previous.clone(),
                field.as_ref().map_or_else(
                    || state.flat_hydrology.clone(),
                    |field| field.texture.target.view.clone(),
                ),
            ];
            let residency = [
                view.opaque_scene_color_residency,
                view.opaque_depth_residency,
                reflection_residency,
                use_foam.then_some(targets.current_residency),
                targets.previous_residency,
                field.as_ref().and_then(|field| field.texture.allocation_id),
            ];
            let binding = state
                .bindings
                .iter()
                .position(|entry| entry.matches(&textures, &residency))
                .and_then(|index| state.bindings.remove(index))
                .unwrap_or_else(|| {
                    WaterBindings::new(gpu.device(), state, &parameters, textures, residency)
                });
            let wake_offset = (offset + layout.wakes) as u32;
            if use_foam {
                state.foam.update(
                    gpu,
                    &binding.foam,
                    [(offset + layout.foam) as u32, wake_offset],
                );
            }
            let bindings = binding.group.clone();
            if state.bindings.len() == 256 {
                state.bindings.pop_front();
            }
            state.bindings.push_back(binding);
            self.draws.push(WaterDraw {
                pipeline,
                entity: draw.entity,
                foam: foam.clone(),
                foam_layer: use_foam.then_some(draw.uniform.control[1]),
                bindings,
                index,
                vertices,
                count,
                ring_start,
                ring_count: draw.uniform.control[3],
                offsets: [offset as u32, wake_offset],
            });
        }
        if targets.writable {
            gpu.mark_history_written(view.view.id, foam::FOAM_LABEL);
        }
        Ok(())
    }

    fn draw(
        &mut self,
        pass: &mut wgpu::RenderPass<'_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let view = board.attachments();
        if !self.draws.is_empty() {
            pass.insert_debug_marker("world.water.draw");
            let grid_defaults = &self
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
            if let Some(lighting) = &self.lighting {
                pass.set_bind_group(1, lighting, &[]);
            }
            for draw in &self.draws {
                pass.set_pipeline(&draw.pipeline);
                pass.set_vertex_buffer(
                    0,
                    draw.vertices.as_ref().unwrap_or(grid_defaults).slice(..),
                );
                pass.set_bind_group(0, &draw.bindings, &draw.offsets);
                pass.set_index_buffer(draw.index.slice(..), wgpu::IndexFormat::Uint32);
                pass.draw_indexed(0..draw.count, 0, 0..1);
                if draw.ring_count > 1 {
                    pass.draw_indexed(draw.ring_start..draw.count, 0, 1..draw.ring_count);
                }
            }
        }
        Ok(())
    }

    fn clear_caches(&mut self) {
        self.rivers.clear();
        self.draws.clear();
        self.pending.clear();
        self.reflections.clear();
        self.staged_reflections.clear();
        if let Some(history) = &self.reflection_history {
            history
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clear();
        }
        self.gpu = None;
        self.prepared = None;
        self.lighting = None;
    }
}

/// Returns the fixed-step interpolated clock so rendered water waves remain phase-locked with
/// fixed-step buoyancy even when `DiscardExcess` drops catch-up steps during frame hitches.
/// Falls back to virtual time only when the fixed clock has not been driven (headless render tests).
fn water_elapsed_from_time(
    world: &World,
    captured: Option<nara_render_core::CapturedRenderTime>,
) -> f64 {
    if let Some(render) = captured
        .map(|time| time.render())
        .or_else(|| world.get_resource::<nara_app::RenderTime>().copied())
    {
        let fixed = render.fixed().elapsed();
        let remainder = render.remainder();
        if !fixed.is_zero() || !remainder.is_zero() {
            return fixed.as_secs_f64() + remainder.as_secs_f64();
        }
    } else if let Some(fixed) = world.get_resource::<nara_app::FixedTime>()
        && !fixed.elapsed().is_zero()
    {
        return fixed.elapsed().as_secs_f64();
    }
    captured
        .map(|time| time.virtual_time())
        .or_else(|| world.get_resource::<VirtualTime>().copied())
        .map_or(0.0, |time| time.elapsed_seconds())
}

fn periodic_phase(radians: f64) -> f32 {
    radians.rem_euclid(std::f64::consts::TAU) as f32
}

fn view_normal_matrix(view: &RenderFeature3dView<'_>) -> Mat3 {
    if let Some(matrix) = view
        .view
        .mapping_3d()
        .and_then(|mapping| mapping.world_to_view_normal_matrix())
    {
        return matrix;
    }
    let clip_to_relative = view.raster_relative_world_to_clip.inverse();
    let near = clip_to_relative.project_point3(Vec3::Z);
    let right = (clip_to_relative.project_point3(Vec3::X + Vec3::Z) - near).normalize_or(Vec3::X);
    let up = (clip_to_relative.project_point3(Vec3::Y + Vec3::Z) - near).normalize_or(Vec3::Y);
    Mat3::from_cols(right, up, right.cross(up)).transpose()
}

fn wake_count(samples: impl Iterator<Item = WorldInteractorSample>) -> usize {
    samples
        .filter(|sample| sample.row.params[1] > 0.0)
        .take(crate::interactors::MAX_WORLD_INTERACTORS)
        .count()
}

fn water_visible(
    frustum: &SurfaceFrustum,
    surface: &Surface<Water3d>,
    environment: EnvironmentSnapshot3d,
    wakes: usize,
) -> bool {
    let water = &surface.component;
    if water.infinite_ocean {
        return true;
    }
    let amplitude = Gerstner::new(water, 0.0).amplitude;
    let fft = water
        .effective_spectrum(surface.world_from_local, environment.authored_wind())
        .map_or(0.0, |config| {
            // Leave room for outward rounding when the displacement is stored in RGBA16F.
            ocean::displacement_limit(config).mul_add(1.001, 0.000_001)
                * nara_render_data_3d::world3d::CASCADE_COUNT as f32
        });
    let half = Vec3::new(water.size.x * 0.5, 0.0, water.size.y * 0.5)
        + Vec3::new(
            (amplitude * 0.5).max(fft),
            amplitude.max(fft),
            (amplitude * 0.5).max(fft),
        );
    // Kelvin wake amplitude is bounded by 0.3 * 4 per interactor in world units.
    let wake_margin = 1.2 * wakes as f32;
    Aabb3d::new(-half, half)
        .is_none_or(|bounds| frustum.intersects(bounds, surface.world_from_local, wake_margin))
}

#[cfg(test)]
mod culling_tests {
    use nara_core::{Affine3A, Color};
    use nara_render_3d::CameraProjection;
    use nara_render_core::{RenderViewId, ViewLoadOp, ViewportRect};

    use super::*;

    #[test]
    fn directed_water_exclusions_move_only_in_render_capture() {
        use nara_render_data::CameraPresentationPoses;
        use nara_scene::spatial::{GlobalTransform, InheritedVisibility, Transform};

        let mut world = World::new();
        let camera = world.spawn_empty().id();
        world.spawn((
            Water3d::default(),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ));
        let volume = world
            .spawn((
                crate::WaterExclusion3d::default(),
                GlobalTransform::from_transform(Transform::from_xyz(100.0, 0.0, 0.0)),
                InheritedVisibility::VISIBLE,
            ))
            .id();
        let mut poses = CameraPresentationPoses::default();
        poses.insert_pose(volume, Affine3A::from_translation(Vec3::X * 20.0));
        world.insert_resource(poses);
        let frame = crate::gpu::test_frame(
            &world,
            [(
                camera,
                nara_core::ViewMapping3d::new(Mat4::IDENTITY).unwrap(),
            )],
        );
        let mut feature = WaterFeature3d::default();
        for expected in [20.0, 100.0] {
            feature.extract(&world, &[&frame]);
            assert_eq!(feature.exclusions.active.len(), 1);
            assert_eq!(feature.exclusions.active[0].2.translation.x, -expected);
            let mut canonical = Exclusions::default();
            let mut query = world.query::<ExclusionQuery>();
            canonical.capture(query.iter(&world), None);
            assert_eq!(canonical.active[0].2.translation.x, -100.0);
            assert_eq!(
                world
                    .get::<GlobalTransform>(volume)
                    .unwrap()
                    .translation()
                    .x,
                100.0
            );
            world
                .resource_mut::<CameraPresentationPoses>()
                .clear_poses();
        }
    }

    #[test]
    fn finite_water_culling_includes_wave_displacement_and_keeps_infinite_oceans() {
        let viewport = ViewportRect::new(0, 0, 64, 64).unwrap();
        let view = ExtractedView {
            view_layers: nara_render_core::RenderLayerMask::DEFAULT,
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity: Entity::PLACEHOLDER,
            target: RenderTarget::PrimaryWindow,
            viewport,
            mapping: CameraProjection::Orthographic {
                zoom: 1.0,
                height: 2.0,
                near: 0.1,
                far: 40.0,
            }
            .view_mapping(Mat4::IDENTITY, viewport)
            .unwrap()
            .into(),
            order: 0,
            load: ViewLoadOp::Clear(Color::BLACK),
        };
        let frustum = SurfaceFrustum::new(&view).unwrap();
        let transform = Affine3A::from_translation(Vec3::new(2.2, 0.0, -5.0));
        let mut surface = Surface {
            entity: Entity::PLACEHOLDER,
            component: Water3d {
                size: Vec2::splat(2.0),
                wave_amplitude: 0.0,
                ..Default::default()
            },
            world_from_local: transform,
            local_from_world: transform.inverse(),
        };
        let environment = EnvironmentSnapshot3d::default();
        assert!(!water_visible(&frustum, &surface, environment, 0));
        surface.component.wave_amplitude = 1.0;
        assert!(water_visible(&frustum, &surface, environment, 0));
        surface.world_from_local = Affine3A::from_translation(Vec3::X * 1_000.0);
        assert!(!water_visible(&frustum, &surface, environment, 0));
        surface.component.infinite_ocean = true;
        assert!(water_visible(&frustum, &surface, environment, 0));

        use nara_scene::{EnvironmentFrame3d, EnvironmentHistory3d, WindPhase3d, WorldWind3d};
        surface.component.infinite_ocean = false;
        surface.component.wave_amplitude = 0.0;
        surface.component.wave_model =
            crate::WaterWaveModel::FftSpectrum(OceanSpectrumConfig::default());
        surface.world_from_local = transform;
        let wind = WorldWind3d {
            speed: 8.0,
            ..Default::default()
        };
        let mut world = World::new();
        world.spawn(wind);
        world.insert_resource(WindPhase3d::at_time(&wind, 3.0));
        assert!(water_visible(
            &frustum,
            &surface,
            EnvironmentSnapshot3d::capture(&world),
            0
        ));
        world.insert_resource(EnvironmentHistory3d::new(EnvironmentFrame3d {
            wind: WorldWind3d { speed: 0.0, ..wind },
            ..Default::default()
        }));
        assert!(!water_visible(
            &frustum,
            &surface,
            EnvironmentSnapshot3d::capture(&world),
            0
        ));
    }

    #[test]
    fn late_river_is_extracted_and_keeps_its_own_surface_kind() {
        let mut world = World::new();
        let camera = world.spawn_empty().id();
        let viewport = ViewportRect::new(0, 0, 32, 32).unwrap();
        let mapping = CameraProjection::Orthographic {
            zoom: 1.0,
            height: 24.0,
            near: 0.1,
            far: 50.0,
        }
        .view_mapping(
            Mat4::from_translation(Vec3::Y * 15.0)
                * Mat4::from_rotation_x(-std::f32::consts::FRAC_PI_2),
            viewport,
        )
        .unwrap();
        let frame = crate::gpu::test_frame(&world, [(camera, mapping)]);
        let entity = world
            .spawn((
                Water3d::default(),
                nara_scene::spatial::GlobalTransform::IDENTITY,
                nara_scene::spatial::InheritedVisibility::VISIBLE,
            ))
            .id();
        let mut feature = WaterFeature3d::default();
        feature.extract(&world, &[&frame]);
        assert_eq!(feature.surfaces.len(), 1);
        assert!(feature.river_query.is_none());
        world.entity_mut(entity).insert(River3d::default());
        feature.extract(&world, &[&frame]);
        let entries: Vec<_> = feature.visible[&frame.views()[0].id]
            .surfaces
            .iter()
            .map(|&index| {
                let entry = &feature.surfaces[index];
                (entry.surface.entity, entry.is_river)
            })
            .collect();
        assert_eq!(entries, [(entity, false), (entity, true)]);
    }

    #[test]
    fn water_uniform_pack_exclusions_prioritizes_nearest_and_tracks_overflow() {
        use nara_scene::spatial::Transform;

        let mut world = World::new();
        for i in 0..MAX_WATER_EXCLUSIONS {
            world.spawn((
                crate::WaterExclusion3d::default(),
                nara_scene::spatial::GlobalTransform::from(Transform::from_xyz(
                    200.0 + i as f32 * 4.0,
                    0.0,
                    0.0,
                )),
                nara_scene::spatial::InheritedVisibility::VISIBLE,
                nara_scene::spatial::Visibility::Visible,
            ));
        }
        // Higher-index volume right at the camera origin should take slot 0 despite spawning last.
        world.spawn((
            crate::WaterExclusion3d::default(),
            nara_scene::spatial::GlobalTransform::from(Transform::from_xyz(2.0, 0.0, 0.0)),
            nara_scene::spatial::InheritedVisibility::VISIBLE,
            nara_scene::spatial::Visibility::Visible,
        ));
        let mut exclusions = Exclusions::default();
        let mut query = world.query::<ExclusionQuery>();
        exclusions.capture_all(query.iter(&world), None);

        let mut uniform: WaterUniform = bytemuck::Zeroable::zeroed();
        let mut scratch = Vec::new();
        let stats = uniform.pack_exclusions(
            &exclusions,
            Vec3::ZERO,
            nara_render_data::RenderLayers::ALL,
            &mut scratch,
        );
        assert_eq!(
            stats,
            WorldBudgetCount3d::new(MAX_WATER_EXCLUSIONS + 1, MAX_WATER_EXCLUSIONS)
        );
        assert_eq!(stats.dropped(), 1);
        assert_eq!(uniform.origin_count[3], MAX_WATER_EXCLUSIONS as f32);
        // Closest exclusion (at x = +2.0) maps camera origin (0,0,0) to local (-2.0, 0, 0).
        assert!((uniform.exclusions[0][0][3] + 2.0).abs() < 1.0e-5);
    }
}
