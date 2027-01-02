mod gpu;

use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Arc, Once,
        atomic::{AtomicU64, Ordering},
    },
};

use nara_app::{VirtualTime, diagnostics::emit_diagnostic_to_tracing};
use nara_core::{Aabb3d, Diagnostic, DiagnosticSeverity, Mat3, Mat4, Vec3};
use nara_ecs::{Entity, World, bevy_ecs::world::WorldId};
use nara_render_3d::{
    FeatureDescriptor, FeatureFlags, Gpu3dPass, RenderFeature3d, RenderFeature3dStage,
    ViewMetadata, ViewVisibility, WorldAccumulationFieldMetadata, WorldFieldBounds3d,
    WorldFieldScope, WorldFieldShared, WorldTerrainHeightFieldMetadata,
};
use nara_render_core::{
    Extent2d, ExtractedView, RenderFramePacket, RenderViewId,
    gpu::{
        GpuAllocationId, GpuEpoch, PooledTextureDescriptor, SubmissionPassContext,
        SubmissionPassPlan, WgpuRenderError,
    },
};
use nara_render_data::{CameraPresentationPoses, RenderLayers};
use nara_scene::{
    EnvironmentFrame3d, WorldOriginOffset3d,
    spatial::{GlobalTransform, is_origin_exempt, local_affine, wind3d::EnvironmentSnapshot3d},
};

use crate::{
    SurfaceAccumulation3d, SurfaceAccumulationShelter3d, SurfaceAccumulationWarmSource3d,
    Terrain3d, WorldInteractor3d, WorldInteractorState3d,
    gpu::{ComponentQuery, Surface, SurfaceExtraction, camera_position, finite, padded_mat3},
};

use self::gpu::{AccumulationGpu, HeightParams, Source};

const FALLBACK_HEIGHT: f64 = 0.0;

// Planning can precede pre-visibility recording. Only recording knows which
// history allocation committed, so publish the final snow revision through it.
#[derive(Clone, Default)]
pub(crate) struct SnowRevision(Arc<AtomicU64>);

impl SnowRevision {
    pub(crate) fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }

    pub(crate) fn set(&self, revision: u64) {
        self.0.store(revision, Ordering::Relaxed);
    }
}

#[derive(Clone, Copy)]
struct AccumulationFrame {
    scope: WorldFieldScope,
    settings: SurfaceAccumulation3d,
    metadata: WorldAccumulationFieldMetadata,
    basis: [f64; 3],
    environment: EnvironmentFrame3d,
    clock: VirtualTime,
    snow_revision: u64,
    full_snow: bool,
    shoreline_only: bool,
    hydrology: Option<crate::hydrology::PublishedHydrologyScope>,
}

#[derive(Clone)]
struct HeightFrame {
    transform: [u32; 12],
    asset: Arc<crate::Heightfield3dAsset>,
    entity: Entity,
    params: HeightParams,
    metadata: WorldTerrainHeightFieldMetadata,
    extent: Extent2d,
}

// Collision and accumulation share the terrain's immutable height samples. Material
// palettes and packed splat grids are only needed by the rendering feature.
struct HeightSource {
    heightfield: std::sync::Arc<crate::Heightfield3dAsset>,
    render_layers: nara_render_data::RenderLayers,
}
impl From<&Terrain3d> for HeightSource {
    fn from(source: &Terrain3d) -> Self {
        Self {
            heightfield: source.heightfield.clone(),
            render_layers: source.settings.render_layers,
        }
    }
}

/// Produces persistent surface coverage and a neutral terrain collision field once per submission.
/// The height field covers the full footprint of the visible terrain nearest the anchor, even
/// when the footprint extends beyond the camera frustum.
#[derive(Default)]
pub struct SurfaceAccumulationFeature3d {
    heightfields: crate::heightfield::SharedHeightfieldBuffers,
    hydrology_scopes: crate::hydrology::PublishedHydrologyScopes,
    compute_unavailable: bool,
    backend: Option<wgpu::Backend>,
    queries: SourceQueries,
    config: ComponentQuery<SurfaceAccumulation3d>,
    history: CoverageHistory,
    surfaces: SurfaceExtraction<Terrain3d, HeightSource>,
    dormant: crate::gpu::retention::DormantScopes<SurfaceScope>,
    pipelines: Option<std::sync::Arc<gpu::DevicePipelines>>,
    scopes: BTreeMap<WorldFieldScope, SurfaceScope>,
}

#[derive(Default)]
struct SurfaceScope {
    consumers: Vec<(RenderViewId, ViewVisibility)>,
    scene_offset: [f64; 3],
    snow: SnowRevision,
    accumulation: Option<AccumulationFrame>,
    height: Option<HeightFrame>,
    sources: Vec<Source>,
    gpu: Option<AccumulationGpu>,
}

impl SurfaceAccumulationFeature3d {
    pub(crate) fn with_shared_fields(
        heightfields: crate::heightfield::SharedHeightfieldBuffers,
        hydrology_scopes: crate::hydrology::PublishedHydrologyScopes,
    ) -> Self {
        Self {
            heightfields,
            hydrology_scopes,
            ..Self::default()
        }
    }
    /// Installs the submission producer, including camera-local metadata.
    pub fn register(self, pass: &mut Gpu3dPass) {
        pass.register_feature(self);
    }
}

#[derive(Default)]
struct CoverageHistory {
    world: Option<WorldId>,
    epoch: Option<GpuEpoch>,
    next_revision: u64,
    // The renderer selects the committed allocation after its submission ticket settles.
    snapshots: HashMap<GpuAllocationId, AccumulationFrame>,
}

impl CoverageHistory {
    fn prepare(&mut self, epoch: GpuEpoch) {
        if self.epoch.replace(epoch) != Some(epoch) {
            self.snapshots.clear();
        }
    }

    fn prune(&mut self, world: WorldId) {
        if self.world.replace(world) == Some(world) {
            self.snapshots.retain(|id, _| id.is_live());
        } else {
            self.snapshots.clear();
        }
    }
}

impl RenderFeature3d for SurfaceAccumulationFeature3d {
    fn name(&self) -> &'static str {
        "world.surface_accumulation"
    }

    fn prepare_device(
        &mut self,
        capabilities: nara_render_core::gpu::GpuCapabilitiesSummary,
        backend: wgpu::Backend,
    ) {
        self.compute_unavailable = !capabilities.supports_compute_storage_textures();
        self.backend = Some(backend);
    }

    fn descriptor(&self) -> FeatureDescriptor {
        FeatureDescriptor {
            flags: FeatureFlags::COMPUTE_ONLY,
            ..FeatureDescriptor::new(RenderFeature3dStage::PreVisibility)
        }
    }

    fn extract(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        if self.compute_unavailable {
            self.dormant = Default::default();
            self.scopes.clear();
            return;
        }
        if self.history.world != Some(world.id()) {
            self.dormant = Default::default();
            self.scopes.clear();
        }
        self.history.prune(world.id());
        self.surfaces
            .capture_with(world, frames, |_, terrain| HeightSource::from(&*terrain));
        self.surfaces.surfaces.retain(|surface| {
            world
                .get::<Terrain3d>(surface.entity)
                .is_some_and(|t| !t.settings.is_vista)
        });
        self.dormant.begin(&mut self.scopes);
        let mut views: Vec<_> = frames
            .iter()
            .flat_map(|f| f.views().iter().map(move |v| (*f, v)))
            .filter(|(_, v)| v.mapping_3d().is_some())
            .collect();
        views.sort_unstable_by_key(|(_, v)| (v.camera_entity, v.id));
        let config = self
            .config
            .first_enabled(world, |_, s| valid_accumulation(s));
        let explicit_anchor = config.and_then(|(entity, _)| position(world, entity));
        let origin = world
            .get_resource::<WorldOriginOffset3d>()
            .copied()
            .unwrap_or_default();
        let heights: Vec<_> = self
            .surfaces
            .surfaces
            .iter()
            .filter_map(|surface| {
                Some((
                    HeightFrame::new(surface)?,
                    is_origin_exempt(world, surface.entity),
                ))
            })
            .collect();
        for (frame, view) in views {
            let visibility = &self.surfaces.view_layers[&view.id];
            let visible = |surface: &&Surface<HeightSource>| {
                visibility.sees(surface.entity, surface.component.render_layers)
            };
            let anchor_entity = match (explicit_anchor, config) {
                (Some(_), Some((entity, _))) => entity,
                _ => view.camera_entity,
            };
            let anchor_exempt = is_origin_exempt(world, anchor_entity);
            let local_anchor = explicit_anchor.map_or_else(
                || {
                    let eye = camera_position(world, view).unwrap_or_default();
                    if anchor_exempt {
                        eye.as_dvec3().to_array()
                    } else {
                        let offset = frame.world_origin_offset();
                        std::array::from_fn(|axis| {
                            f64::from(eye[axis]) + (offset[axis] - origin.accumulated_offset[axis])
                        })
                    }
                },
                |anchor| anchor.as_dvec3().to_array(),
            );
            let height = heights
                .iter()
                .filter(|(height, _)| visibility.sees(height.entity, height.metadata.render_layers))
                .min_by(|(a, _), (b, _)| {
                    distance_to_bounds(a.metadata.bounds, local_anchor)
                        .total_cmp(&distance_to_bounds(b.metadata.bounds, local_anchor))
                        .then_with(|| a.entity.cmp(&b.entity))
                });
            let field_exempt = height.map_or(anchor_exempt, |(_, exempt)| *exempt);
            // P2-18: resolve per-view PublishedHydrologyScope BEFORE deduplicating accumulation
            // scopes so two cameras with different CameraEntityExclusions3d (e.g. one excluding
            // a water body) receive distinct scopes instead of sharing the first camera's hydrology.
            let published_hydrology = self
                .hydrology_scopes
                .get(view.id)
                .filter(|hydro| visibility.layers().intersects(hydro.metadata.render_layers));
            let hydrology_token = published_hydrology.map(|hydro| {
                use std::hash::{DefaultHasher, Hash, Hasher};
                let mut h = DefaultHasher::new();
                hydro.key.hash(&mut h);
                hydro.metadata.render_layers.bits().hash(&mut h);
                let digest = h.finish();
                let lo = digest & 0xffff_ffff;
                let hi = ((digest >> 32) & 0x7fff_ffff).max(1);
                Entity::from_bits(lo | (hi << 32))
            });
            let sources = self
                .surfaces
                .surfaces
                .iter()
                .filter(visible)
                .map(|s| s.entity)
                .chain(config.map(|(e, _)| e))
                .chain(hydrology_token);
            let scope = WorldFieldScope::new(sources, visibility.layers())
                .with_origin_domains(anchor_exempt, field_exempt);
            let field = self.scopes.entry(scope).or_insert_with(|| {
                let mut field = self.dormant.activate(scope);
                field.consumers.clear();
                field.sources.clear();
                field.accumulation = None;
                field
            });
            field.consumers.push((view.id, visibility.clone()));
            if field.consumers.len() > 1 {
                continue;
            }
            let (domain_offset, scene_offset) = if field_exempt {
                ([0.0; 3], origin.accumulated_offset)
            } else {
                (origin.accumulated_offset, [0.0; 3])
            };
            field.scene_offset = scene_offset;
            field.height = height.map(|(height, _)| {
                let mut height = height.clone();
                height.metadata.bounds = translate_bounds(height.metadata.bounds, domain_offset);
                height
            });
            let effective_config = if let Some((entity, settings)) = config {
                Some((Some(entity), settings, false))
            } else if field.height.is_some() && published_hydrology.is_some() {
                let preset = nara_render_core::gpu::RenderMemoryPressure::budget(world).preset;
                let resolution = match preset {
                    nara_render_core::gpu::RenderBudgetPreset::CompactTbdr => 128,
                    _ => 256,
                };
                Some((
                    None,
                    SurfaceAccumulation3d {
                        resolution,
                        cascade_extents_m: [64.0, 0.0, 0.0],
                        accumulation_seconds: nara_core::Vec4::new(60.0, 0.25, 60.0, 60.0),
                        melt_dry_seconds: nara_core::Vec4::new(60.0, 18.0, 60.0, 60.0),
                        ..Default::default()
                    },
                    true,
                ))
            } else {
                None
            };
            if let Some((config_entity, settings, shoreline_only)) = effective_config {
                let clock = frame
                    .captured_time()
                    .map(|time| time.virtual_time())
                    .or_else(|| world.get_resource::<VirtualTime>().copied())
                    .unwrap_or_default();
                let mut basis =
                    std::array::from_fn(|axis| local_anchor[axis] + domain_offset[axis]);
                basis[1] = field.height.as_ref().map_or(FALLBACK_HEIGHT, |height| {
                    height.metadata.bounds.height_origin_y
                });
                let environment =
                    EnvironmentSnapshot3d::capture(world).current(clock.elapsed_seconds());
                let anchor_layers = match (explicit_anchor, config_entity) {
                    (Some(_), Some(entity)) => world
                        .get::<RenderLayers>(entity)
                        .copied()
                        .unwrap_or_default(),
                    _ => visibility.layers(),
                };
                let layers = field.height.as_ref().map_or(anchor_layers, |height| {
                    anchor_layers.union(height.metadata.render_layers)
                });
                if !visibility.layers().intersects(layers) {
                    continue;
                }
                let metadata = cascade_bounds(settings, basis, layers);
                self.queries.capture_sources(
                    world,
                    basis,
                    layers,
                    clock.delta_seconds(),
                    &mut field.sources,
                );
                // Reserve a distinct revision even for a retried or discarded submission.
                self.history.next_revision = self.history.next_revision.wrapping_add(1).max(1);
                field.snow.set(self.history.next_revision);
                field.accumulation = Some(AccumulationFrame {
                    scope,
                    settings,
                    metadata,
                    basis,
                    environment,
                    clock,
                    snow_revision: self.history.next_revision,
                    full_snow: false,
                    shoreline_only,
                    hydrology: published_hydrology,
                });
            }
        }
    }
    fn publish_view_metadata(&self, view: &ExtractedView, metadata: &mut ViewMetadata) {
        for (&scope, field) in &self.scopes {
            let local = field.consumers.iter().any(|(id, _)| *id == view.id);
            let consumers = || field.consumers.iter().map(|(_, v)| v.clone()).collect();
            if let Some(frame) = field.accumulation {
                let mut published = frame.metadata;
                published.cascades = published
                    .cascades
                    .map(|bounds| translate_bounds(bounds, field.scene_offset));
                metadata.world_field(
                    WorldFieldShared::ACCUMULATION,
                    scope,
                    published,
                    local,
                    consumers(),
                );
                if local {
                    // Other passes consume scene-space bounds. Terrain samples in
                    // the physical domain of its own heightfield.
                    metadata.insert(AccumulationDomain(frame.metadata));
                    metadata.insert(frame.settings);
                    metadata.insert(field.snow.clone());
                }
            }
            if let Some(height) = &field.height {
                let mut published = height.metadata;
                published.bounds = translate_bounds(published.bounds, field.scene_offset);
                metadata.world_field(
                    WorldFieldShared::TERRAIN_HEIGHT,
                    scope,
                    published,
                    local,
                    consumers(),
                );
            }
        }
    }

    fn plan_pre_visibility(
        &self,
        plan: &mut SubmissionPassPlan<'_>,
    ) -> Result<(), WgpuRenderError> {
        for (&scope, field) in &self.scopes {
            if let Some(height) = &field.height {
                let key = scope.key(WorldFieldShared::TERRAIN_HEIGHT);
                if field
                    .gpu
                    .as_ref()
                    .is_some_and(|state| state.reuses_height(height))
                {
                    plan.publish_committed(key)?;
                } else {
                    let mut descriptor = field_descriptor(height.extent, None, self.backend);
                    descriptor.usage |= wgpu::TextureUsages::COPY_DST;
                    plan.write_texture(key, descriptor)?;
                }
            }
            if let Some(frame) = &field.accumulation {
                if let Some(hydro) = frame.hydrology {
                    plan.read(hydro.key);
                }
                let extent =
                    Extent2d::new(frame.settings.resolution, frame.settings.resolution).unwrap();
                plan.write_texture(
                    scope.key(WorldFieldShared::ACCUMULATION),
                    field_descriptor(extent, Some(frame.metadata.cascade_count), self.backend),
                )?;
            }
        }
        Ok(())
    }

    fn record_pre_visibility(
        &mut self,
        gpu: &mut SubmissionPassContext<'_>,
    ) -> Result<(), WgpuRenderError> {
        let epoch = gpu.gpu_context().epoch();
        self.heightfields.prune();
        self.history.prepare(epoch);
        for (&scope, field) in &mut self.scopes {
            if field.height.is_none() && field.accumulation.is_none() {
                continue;
            }
            if self
                .pipelines
                .as_ref()
                .is_none_or(|state| state.epoch != epoch)
            {
                nara_render_core::gpu::PipelineTarget::admit_compute(
                    gpu.gpu_context(),
                    "surface height",
                    &[&gpu::height_layout()],
                    crate::shader::builtin::SURFACE_ACCUMULATION_EXPORT_HEIGHT_WORKGROUP_SIZE,
                    0,
                )?;
                nara_render_core::gpu::PipelineTarget::admit_compute(
                    gpu.gpu_context(),
                    "surface accumulation",
                    &[&gpu::accumulation_layout()],
                    crate::shader::builtin::SURFACE_ACCUMULATION_ACCUMULATE_WORKGROUP_SIZE,
                    0,
                )?;
                self.pipelines = Some(std::sync::Arc::new(gpu::DevicePipelines::new(gpu)?));
            }
            if field.gpu.as_ref().is_none_or(|state| state.epoch != epoch) {
                field.gpu = Some(AccumulationGpu::new(
                    self.pipelines.as_ref().unwrap().clone(),
                    scope,
                    self.heightfields.clone(),
                )?);
            }
            field.gpu.as_mut().unwrap().record(
                gpu,
                field.height.as_ref(),
                field.accumulation.as_mut(),
                &field.sources,
                &mut self.history.snapshots,
            )?;
            if let Some(frame) = field.accumulation {
                field.snow.set(frame.snow_revision);
            }
        }
        Ok(())
    }
    fn finish_frame_extraction(&mut self, submitted: bool) {
        self.dormant.finish(submitted);
        for state in self
            .scopes
            .values_mut()
            .filter_map(|field| field.gpu.as_mut())
        {
            state.finish_height(submitted);
        }
    }

    fn clear_caches(&mut self) {
        self.pipelines = None;
        self.dormant = Default::default();
        self.heightfields.clear();
        for field in self.scopes.values_mut() {
            field.gpu = None;
        }
    }
}

fn valid_accumulation(settings: &SurfaceAccumulation3d) -> bool {
    if !settings.enabled {
        return false;
    }
    if let Err(error) = settings.validate() {
        static WARN: Once = Once::new();
        WARN.call_once(|| {
            emit_diagnostic_to_tracing(&Diagnostic {
                severity: DiagnosticSeverity::Warning,
                code: Some("invalid_surface_accumulation".into()),
                message: format!("Ignoring invalid SurfaceAccumulation3d ({error})"),
                location: None,
            });
        });
        return false;
    }
    true
}

fn field_descriptor(
    extent: Extent2d,
    layers: Option<u32>,
    backend: Option<wgpu::Backend>,
) -> PooledTextureDescriptor {
    let mut descriptor = PooledTextureDescriptor::target(extent, wgpu::TextureFormat::Rgba16Float);
    descriptor.usage = wgpu::TextureUsages::TEXTURE_BINDING
        | wgpu::TextureUsages::STORAGE_BINDING
        | wgpu::TextureUsages::COPY_SRC;
    if let Some(layers) = layers {
        descriptor.size.depth_or_array_layers = backend.map_or(layers, |backend| {
            nara_render_core::gpu::gl_safe_d2_array_layers(
                backend,
                extent.width,
                extent.height,
                layers,
            )
        });
        descriptor.view_dimension = Some(wgpu::TextureViewDimension::D2Array);
    }
    descriptor
}

fn cascade_bounds(
    settings: SurfaceAccumulation3d,
    basis: [f64; 3],
    render_layers: RenderLayers,
) -> WorldAccumulationFieldMetadata {
    let [x, y, z] = basis;
    let spans = settings.cascade_extents_m;
    let cascades = spans.map(|size| {
        let pitch = f64::from(size) / f64::from(settings.resolution);
        let snap = |center: f64| {
            if pitch > 0.0 {
                (center / pitch).floor() * pitch - f64::from(size) * 0.5
            } else {
                center
            }
        };
        WorldFieldBounds3d {
            min_xz: [snap(x), snap(z)],
            extent_xz: [size; 2],
            height_origin_y: y,
        }
    });
    WorldAccumulationFieldMetadata {
        cascades,
        cascade_count: spans.into_iter().filter(|&v| v > 0.0).count() as u32,
        render_layers,
    }
}

fn relative(world: [f64; 3], basis: [f64; 3]) -> Vec3 {
    Vec3::from_array(std::array::from_fn(|i| (world[i] - basis[i]) as f32))
}

fn position(world: &World, entity: Entity) -> Option<Vec3> {
    world
        .get::<GlobalTransform>(entity)
        .map(|global| {
            Vec3::from(
                world
                    .get_resource::<CameraPresentationPoses>()
                    .map_or_else(|| global.affine(), |poses| poses.resolve(entity, global))
                    .translation,
            )
        })
        .or_else(|| local_affine(world, entity).map(|affine| affine.translation.into()))
        .filter(|position| position.is_finite())
}

fn translate_bounds(mut bounds: WorldFieldBounds3d, offset: [f64; 3]) -> WorldFieldBounds3d {
    bounds.min_xz[0] += offset[0];
    bounds.min_xz[1] += offset[2];
    bounds.height_origin_y += offset[1];
    bounds
}

fn distance_to_bounds(bounds: WorldFieldBounds3d, point: [f64; 3]) -> f64 {
    [point[0], point[2]]
        .iter()
        .zip(bounds.min_xz)
        .zip(bounds.extent_xz)
        .map(|((&p, min), extent)| (p - p.clamp(min, min + f64::from(extent))).powi(2))
        .sum()
}

#[derive(Clone, Copy, PartialEq)]
struct HeightKey {
    asset: (u64, u64),
    transform: [u32; 12],
    bounds: WorldFieldBounds3d,
    extent: Extent2d,
}

impl HeightKey {
    fn reuses(self, confirmed: Self, id: GpuAllocationId, pending: Option<Self>) -> bool {
        id.is_live() && self == confirmed && pending.is_none_or(|other| self == other)
    }
}

impl HeightFrame {
    fn key(&self) -> HeightKey {
        HeightKey {
            asset: (self.asset.id(), self.asset.generation()),
            transform: self.transform,
            bounds: self.metadata.bounds,
            extent: self.extent,
        }
    }

    fn new(surface: &Surface<HeightSource>) -> Option<Self> {
        let field = &surface.component.heightfield;
        let half = field.size() * 0.5;
        let (low, high) = field.height_range();
        let mut transform = surface.world_from_local;
        let translation = Vec3::from(transform.translation).as_dvec3().to_array();
        transform.translation = Vec3::ZERO.into();
        let bounds = Aabb3d::new(
            Vec3::new(-half.x, low, -half.y),
            Vec3::new(half.x, high, half.y),
        )?
        .transformed(transform)?;
        let span = bounds.max() - bounds.min();
        if !span.is_finite() || span.x <= 0.0 || span.z <= 0.0 {
            return None;
        }
        let min = bounds.min().as_dvec3();
        let center = min + span.as_dvec3() * 0.5;
        let metadata = WorldTerrainHeightFieldMetadata {
            bounds: WorldFieldBounds3d {
                min_xz: [translation[0] + min.x, translation[2] + min.z],
                extent_xz: [span.x, span.z],
                height_origin_y: translation[1] + center.y,
            },
            render_layers: surface.component.render_layers,
        };
        transform.translation = (-center).as_vec3().into();
        let padding = (span.y * 1e-5).max(0.001);
        let shape = [field.columns() as u32, field.rows() as u32, 0, 0];
        let resolution = |samples: u32| samples.saturating_mul(2).clamp(256, 1024);
        Some(Self {
            transform: surface.world_from_local.to_cols_array().map(f32::to_bits),
            asset: field.clone(),
            entity: surface.entity,
            params: HeightParams {
                local_from_world: Mat4::from(transform.inverse()).to_cols_array_2d(),
                normal_from_local: padded_mat3(
                    Mat3::from(surface.local_from_world.matrix3).transpose(),
                ),
                local_grid: [
                    field.size().x,
                    field.size().y,
                    field.height_scale(),
                    span.y * 0.5 + padding,
                ],
                world_grid: [span.x, span.z, span.y + 2.0 * padding, 0.0],
                shape,
            },
            metadata,
            extent: Extent2d::new(resolution(shape[0]), resolution(shape[1]))?,
        })
    }
}

#[derive(Clone, Copy)]
pub(crate) struct AccumulationDomain(pub(crate) WorldAccumulationFieldMetadata);
type Positioned<T> = nara_ecs::CachedQuery<(Entity, &'static T, &'static GlobalTransform)>;
#[derive(Default)]
struct SourceQueries {
    shelters: Positioned<SurfaceAccumulationShelter3d>,
    heat: Positioned<SurfaceAccumulationWarmSource3d>,
    interactors: Positioned<WorldInteractor3d>,
    waterfalls: nara_ecs::CachedQuery<(Entity, &'static crate::Waterfall3d)>,
}
impl SourceQueries {
    fn capture_sources(
        &mut self,
        world: &World,
        local_basis: [f64; 3],
        layers: RenderLayers,
        dt: f32,
        sources: &mut Vec<Source>,
    ) {
        let visible = |entity| {
            world
                .get::<nara_scene::spatial::InheritedVisibility>(entity)
                .is_none_or(|v| v.get())
        };
        let matches = |entity| {
            visible(entity) && {
                layers.intersects(
                    world
                        .get::<RenderLayers>(entity)
                        .copied()
                        .unwrap_or_default(),
                )
            }
        };
        let in_field = |entity, position: Vec3| {
            relative(
                crate::coordinates::WorldCoordResolver::entity(world, entity).absolute(position),
                local_basis,
            )
        };
        let presentation = world.get_resource::<CameraPresentationPoses>();
        let resolve = |entity, global: &GlobalTransform| {
            presentation.map_or_else(|| global.affine(), |poses| poses.resolve(entity, global))
        };
        {
            sources.extend(
                self.shelters
                    .iter(world)
                    .filter(|(entity, _, _)| matches(*entity))
                    .filter_map(|(entity, shelter, transform)| {
                        let mut transform = resolve(entity, transform);
                        transform.translation =
                            in_field(entity, transform.translation.into()).into();
                        let inverse = transform.inverse();
                        (inverse.is_finite()
                            && shelter.half_extents.is_finite()
                            && shelter.half_extents.min_element() > 0.0)
                            .then(|| Source {
                                local_from_field: Mat4::from(inverse).to_cols_array_2d(),
                                shape: shelter
                                    .half_extents
                                    .extend(finite(shelter.feather, 0.25).max(0.0))
                                    .to_array(),
                                params: [
                                    unit(shelter.sky_occlusion),
                                    unit(shelter.wind_drift_bleed),
                                    0.0,
                                    0.0,
                                ],
                            })
                    }),
            );
        }
        {
            sources.extend(
                self.heat
                    .iter(world)
                    .filter(|(entity, _, _)| matches(*entity))
                    .filter_map(|(entity, source, transform)| {
                        let position =
                            in_field(entity, resolve(entity, transform).translation.into());
                        (position.is_finite() && source.radius.is_finite() && source.radius > 0.0)
                            .then(|| Source {
                                local_from_field: [[0.0; 4]; 4],
                                shape: position.extend(source.radius).to_array(),
                                params: [
                                    finite(source.snow_melt_rate, 0.0).clamp(0.0, 1000.0),
                                    finite(source.dry_rate, 0.0).clamp(0.0, 1000.0),
                                    unit(source.melt_strength),
                                    1.0,
                                ],
                            })
                    }),
            );
        }
        let mut fallback = WorldInteractorState3d::default();
        let state = if let Some(state) = world.get_resource::<WorldInteractorState3d>() {
            state
        } else {
            fallback.extract(
                dt,
                WorldOriginOffset3d::default(),
                self.interactors.iter(world),
            );
            &fallback
        };
        sources.extend(state.samples().filter_map(|(entity, row)| {
            // Untagged interactors have world-wide influence, as in the shared interactor selector.
            if !visible(entity)
                || layers.is_empty()
                || state
                    .sample_layers(entity, || world.get::<RenderLayers>(entity).copied())
                    .is_some_and(|mask| !layers.intersects(mask))
            {
                return None;
            }
            let [x, y, z, radius] = row.position_radius;
            let position = in_field(entity, Vec3::new(x, y, z));
            let [vx, vy, vz, bend] = row.velocity_strength;
            let previous = position - Vec3::new(vx, vy, vz) * dt.clamp(0.0, 0.25);
            Some(Source {
                local_from_field: [
                    previous.extend(0.0).to_array(),
                    row.axis_half_height,
                    [0.0; 4],
                    [0.0; 4],
                ],
                shape: position.extend(radius).to_array(),
                params: [row.params[0].max(0.001), 0.0, unit(bend), 2.0],
            })
        }));
        // Water-2B: Waterfall plunge-pool shoreline wetness feedback (source kind = 3.0).
        for (entity, waterfall) in self.waterfalls.iter(world) {
            if !visible(entity)
                || !waterfall.enabled
                || !layers.intersects(waterfall.render_layers)
                || waterfall.plunge_strength <= 0.0
            {
                continue;
            }
            let wet_radius = finite(waterfall.plunge_wetness_radius, 4.5).clamp(0.5, 32.0);
            for impact in waterfall.plunge_impacts(4) {
                let pos = relative(impact.world_position, local_basis);
                if pos.is_finite() {
                    sources.push(Source {
                        local_from_field: [[0.0; 4]; 4],
                        shape: pos.extend(wet_radius.max(impact.radius)).to_array(),
                        params: [0.0, 0.0, unit(impact.strength), 3.0],
                    });
                }
            }
        }
    }
}
fn unit(value: f32) -> f32 {
    finite(value, 0.0).clamp(0.0, 1.0)
}

#[test]
fn vista_never_enters_height_export_selection() {
    use nara_scene::spatial::InheritedVisibility;
    let mut world = World::new();
    let camera = world.spawn_empty().id();
    let field = crate::Heightfield3dAsset::flat(3, 3, nara_core::Vec2::ONE, 0.).unwrap();
    let mut terrain = Terrain3d::new(field);
    terrain.settings.is_vista = true;
    let entity = world
        .spawn((
            terrain,
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ))
        .id();
    let packet = crate::gpu::test_frame(
        &world,
        [(
            camera,
            nara_core::ViewMapping3d::new(Mat4::IDENTITY).unwrap(),
        )],
    );
    let mut producer = SurfaceAccumulationFeature3d::default();
    producer.extract(&world, &[&packet]);
    assert!(producer.surfaces.surfaces.is_empty());
    world
        .get_mut::<Terrain3d>(entity)
        .unwrap()
        .settings
        .is_vista = false;
    producer.extract(&world, &[&packet]);
    assert_eq!(producer.surfaces.surfaces.len(), 1);
}

#[test]
fn p2_18_two_cameras_with_different_water_exclusions_keep_distinct_hydrology_scopes() {
    use nara_render_data_3d::CameraEntityExclusions3d;
    use nara_scene::spatial::InheritedVisibility;

    let mut world = World::new();
    let field = crate::Heightfield3dAsset::flat(3, 3, nara_core::Vec2::splat(32.0), 0.0).unwrap();
    world.spawn((
        Terrain3d::new(field),
        GlobalTransform::IDENTITY,
        InheritedVisibility::VISIBLE,
    ));
    let water = world
        .spawn((
            crate::Water3d::default(),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ))
        .id();
    let cam_with_water = world.spawn_empty().id();
    let cam_without_water = world
        .spawn(CameraEntityExclusions3d([water].into_iter().collect()))
        .id();

    let packet = crate::gpu::test_frame(
        &world,
        [
            (
                cam_with_water,
                nara_core::ViewMapping3d::new(Mat4::IDENTITY).unwrap(),
            ),
            (
                cam_without_water,
                nara_core::ViewMapping3d::new(Mat4::IDENTITY).unwrap(),
            ),
        ],
    );
    let view_with = packet.views()[0].id;
    let view_without = packet.views()[1].id;

    let shared = crate::hydrology::PublishedHydrologyScopes::default();
    let mut hydro = crate::hydrology::HydrologyFeature3d::with_published_scopes(shared.clone());
    let mut accum = SurfaceAccumulationFeature3d::with_shared_fields(
        crate::heightfield::SharedHeightfieldBuffers::default(),
        shared,
    );

    hydro.extract(&world, &[&packet]);
    accum.extract(&world, &[&packet]);

    // Camera A sees water -> auto-activates a shoreline-only accumulation scope with hydrology.
    // Camera B excludes water -> gets its OWN distinct scope with NO hydrology (must not inherit Camera A's!).
    let scope_a = accum
        .scopes
        .values()
        .find(|s| s.consumers.iter().any(|(id, _)| *id == view_with))
        .expect("camera A scope");
    let scope_b = accum
        .scopes
        .values()
        .find(|s| s.consumers.iter().any(|(id, _)| *id == view_without))
        .expect("camera B scope");
    assert_eq!(
        accum.scopes.len(),
        2,
        "views with differing water exclusions must not share one accumulation scope"
    );
    assert!(
        scope_a
            .accumulation
            .is_some_and(|a| a.shoreline_only && a.hydrology.is_some()),
        "camera A must auto-activate shoreline wetness with hydrology"
    );
    assert!(
        scope_b.accumulation.is_none(),
        "camera B excluding water must not inherit camera A's hydrology wetness"
    );
}

#[cfg(test)]
#[path = "../../tests/unit/surface_accumulation.rs"]
mod tests;
