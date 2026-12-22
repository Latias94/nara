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
    config: ComponentQuery<SurfaceAccumulation3d>,
    history: CoverageHistory,
    surfaces: SurfaceExtraction<Terrain3d, HeightSource>,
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
    fn descriptor(&self) -> FeatureDescriptor {
        FeatureDescriptor {
            flags: FeatureFlags::COMPUTE_ONLY,
            ..FeatureDescriptor::new(RenderFeature3dStage::PreVisibility)
        }
    }

    fn extract(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        if self.history.world != Some(world.id()) {
            self.scopes.clear();
        }
        self.history.prune(world.id());
        self.surfaces
            .capture_with(world, frames, |_, terrain| HeightSource::from(&*terrain));
        let mut previous = std::mem::take(&mut self.scopes);
        let mut views: Vec<_> = frames
            .iter()
            .flat_map(|f| f.views().iter().map(move |v| (*f, v)))
            .filter(|(_, v)| v.mapping_3d().is_some())
            .collect();
        views.sort_by_key(|(_, v)| (v.camera_entity, v.id));
        let config = self.config.first_enabled(world, valid_accumulation);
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
            let sources = self
                .surfaces
                .surfaces
                .iter()
                .filter(visible)
                .map(|s| s.entity)
                .chain(config.map(|(e, _)| e));
            let scope = WorldFieldScope::new(sources, visibility.layers())
                .with_origin_domains(anchor_exempt, field_exempt);
            let field = self.scopes.entry(scope).or_insert_with(|| {
                let mut field = previous.remove(&scope).unwrap_or_default();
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
            if let Some((entity, settings)) = config {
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
                let anchor_layers = if explicit_anchor.is_some() {
                    world
                        .get::<RenderLayers>(entity)
                        .copied()
                        .unwrap_or_default()
                } else {
                    visibility.layers()
                };
                let layers = field.height.as_ref().map_or(anchor_layers, |height| {
                    anchor_layers.union(height.metadata.render_layers)
                });
                if !visibility.layers().intersects(layers) {
                    continue;
                }
                let metadata = cascade_bounds(settings, basis, layers);
                capture_sources(
                    world,
                    std::array::from_fn(|axis| basis[axis] - domain_offset[axis]),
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
                    let mut descriptor = field_descriptor(height.extent, None);
                    descriptor.usage |= wgpu::TextureUsages::COPY_DST;
                    plan.write_texture(key, descriptor)?;
                }
            }
            if let Some(frame) = &field.accumulation {
                let extent =
                    Extent2d::new(frame.settings.resolution, frame.settings.resolution).unwrap();
                plan.write_texture(
                    scope.key(WorldFieldShared::ACCUMULATION),
                    field_descriptor(extent, Some(frame.metadata.cascade_count)),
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
        self.history.prepare(epoch);
        for (&scope, field) in &mut self.scopes {
            if field.height.is_none() && field.accumulation.is_none() {
                continue;
            }
            if field.gpu.as_ref().is_none_or(|state| state.epoch != epoch) {
                field.gpu = Some(AccumulationGpu::new(gpu, scope));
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
        for state in self
            .scopes
            .values_mut()
            .filter_map(|field| field.gpu.as_mut())
        {
            state.finish_height(submitted);
        }
    }

    fn clear_caches(&mut self) {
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

fn field_descriptor(extent: Extent2d, layers: Option<u32>) -> PooledTextureDescriptor {
    let mut descriptor = PooledTextureDescriptor::target(extent, wgpu::TextureFormat::Rgba16Float);
    descriptor.usage = wgpu::TextureUsages::TEXTURE_BINDING
        | wgpu::TextureUsages::STORAGE_BINDING
        | wgpu::TextureUsages::COPY_SRC;
    if let Some(layers) = layers {
        descriptor.size.depth_or_array_layers = layers;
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

fn capture_sources(
    world: &World,
    local_basis: [f64; 3],
    layers: RenderLayers,
    dt: f32,
    sources: &mut Vec<Source>,
) {
    let matches = |entity| {
        layers.intersects(
            world
                .get::<RenderLayers>(entity)
                .copied()
                .unwrap_or_default(),
        )
    };
    let in_field = |position: Vec3| relative(position.as_dvec3().to_array(), local_basis);
    let presentation = world.get_resource::<CameraPresentationPoses>();
    let resolve = |entity, global: &GlobalTransform| {
        presentation.map_or_else(|| global.affine(), |poses| poses.resolve(entity, global))
    };
    if let Some(mut query) =
        world.try_query::<(Entity, &SurfaceAccumulationShelter3d, &GlobalTransform)>()
    {
        sources.extend(
            query
                .iter(world)
                .filter(|(entity, _, _)| matches(*entity))
                .filter_map(|(entity, shelter, transform)| {
                    let mut transform = resolve(entity, transform);
                    transform.translation = in_field(transform.translation.into()).into();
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
    if let Some(mut query) =
        world.try_query::<(Entity, &SurfaceAccumulationWarmSource3d, &GlobalTransform)>()
    {
        sources.extend(
            query
                .iter(world)
                .filter(|(entity, _, _)| matches(*entity))
                .filter_map(|(entity, source, transform)| {
                    let position = in_field(resolve(entity, transform).translation.into());
                    (position.is_finite() && source.radius.is_finite() && source.radius > 0.0).then(
                        || Source {
                            local_from_field: [[0.0; 4]; 4],
                            shape: position.extend(source.radius).to_array(),
                            params: [
                                finite(source.snow_melt_rate, 0.0).clamp(0.0, 1000.0),
                                finite(source.dry_rate, 0.0).clamp(0.0, 1000.0),
                                unit(source.melt_strength),
                                1.0,
                            ],
                        },
                    )
                }),
        );
    }
    let mut fallback = WorldInteractorState3d::default();
    let state = if let Some(state) = world.get_resource::<WorldInteractorState3d>() {
        state
    } else {
        if let Some(mut query) = world.try_query::<(Entity, &WorldInteractor3d, &GlobalTransform)>()
        {
            fallback.extract(dt, WorldOriginOffset3d::default(), query.iter(world));
        }
        &fallback
    };
    sources.extend(state.samples().filter_map(|(entity, row)| {
        // Untagged interactors have world-wide influence, as in the shared interactor selector.
        if layers.is_empty()
            || state
                .sample_layers(entity, || world.get::<RenderLayers>(entity).copied())
                .is_some_and(|mask| !layers.intersects(mask))
        {
            return None;
        }
        let [x, y, z, radius] = row.position_radius;
        let position = in_field(Vec3::new(x, y, z));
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
}

fn unit(value: f32) -> f32 {
    finite(value, 0.0).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_app::App;
    use nara_core::{Affine3A, Vec2, ViewMapping3d};
    use nara_ecs::{ChildOf, Disabled};
    use nara_render_core::gpu::GpuAllocation;
    use nara_scene::spatial::{
        DAffine3, InheritedVisibility, OriginExempt, SpatialAffineOverride, SpatialPlugin,
        Transform,
    };

    fn flat_terrain() -> Terrain3d {
        Terrain3d::new(crate::Heightfield3dAsset::flat(4, 4, Vec2::splat(8.0), 0.25).unwrap())
    }

    #[test]
    fn root_anchor_uses_published_affine_and_falls_back_to_the_local_override() {
        let mut app = App::new();
        app.add_plugin(SpatialPlugin).unwrap();
        let world = app.world_mut().unwrap();
        let camera = world.spawn_empty().id();
        let center = Vec3::new(10_000.0, 8.0, -64.0);
        let anchor = world
            .spawn((
                SurfaceAccumulation3d::default(),
                Transform::IDENTITY,
                SpatialAffineOverride(DAffine3::from_translation(center.as_dvec3())),
            ))
            .id();
        app.update_with_delta(std::time::Duration::ZERO).unwrap();
        let world = app.world_mut().unwrap();
        let next = center + Vec3::X * 4096.0;
        world
            .entity_mut(anchor)
            .insert(SpatialAffineOverride(DAffine3::from_translation(
                next.as_dvec3(),
            )));
        let packet = crate::gpu::test_frame(
            world,
            [(camera, ViewMapping3d::new(Mat4::IDENTITY).unwrap())],
        );
        let mut producer = SurfaceAccumulationFeature3d::default();
        producer.extract(world, &[&packet]);
        let frame = producer
            .scopes
            .values()
            .next()
            .unwrap()
            .accumulation
            .unwrap();
        assert_eq!(frame.basis, [10_000.0, FALLBACK_HEIGHT, -64.0]);
        assert_eq!(frame.metadata.cascades[0].height_origin_y, FALLBACK_HEIGHT);
        world.entity_mut(anchor).remove::<GlobalTransform>();
        assert_eq!(position(world, anchor), Some(next));
    }

    #[test]
    fn camera_fallback_scopes_share_only_within_the_same_origin_domain() {
        let mut world = World::new();
        world.spawn(SurfaceAccumulation3d::default());
        let relay = world.spawn((OriginExempt, Disabled)).id();
        let cameras = [
            world.spawn_empty().id(),
            world.spawn(ChildOf(relay)).id(),
            world.spawn(ChildOf(relay)).id(),
        ];
        let mapping = ViewMapping3d::new(Mat4::IDENTITY).unwrap();
        let packet = crate::gpu::test_frame(&world, cameras.map(|camera| (camera, mapping)));
        let mut producer = SurfaceAccumulationFeature3d::default();
        producer.extract(&world, &[&packet]);
        assert_eq!(producer.scopes.len(), 2);
        let consumers = |view_id| {
            producer
                .scopes
                .values()
                .find(|field| field.consumers.iter().any(|(id, _)| *id == view_id))
                .unwrap()
                .consumers
                .len()
        };
        for view in packet.views() {
            assert_eq!(
                consumers(view.id),
                if view.camera_entity == cameras[0] {
                    1
                } else {
                    2
                }
            );
        }
        let bases = |producer: &SurfaceAccumulationFeature3d| {
            producer
                .scopes
                .values()
                .map(|scope| scope.accumulation.unwrap().basis)
                .collect::<Vec<_>>()
        };
        let before = bases(&producer);
        world.insert_resource(WorldOriginOffset3d {
            accumulated_offset: [16.125, 0.0, -1.5],
            generation: 1,
            ..Default::default()
        });
        producer.extract(&world, &[&packet]);
        assert_eq!(bases(&producer), before);
    }

    #[test]
    fn coverage_follows_terrain_motion_when_anchor_and_terrain_use_different_domains() {
        for terrain_exempt in [false, true] {
            for anchor_exempt in [false, true] {
                let mut world = World::new();
                let camera = world.spawn_empty().id();
                let anchor_position = Vec3::new(2.0, 0.0, -1.0);
                let anchor = world
                    .spawn((
                        SurfaceAccumulation3d::default(),
                        GlobalTransform::from_transform(Transform::from_translation(
                            anchor_position,
                        )),
                    ))
                    .id();
                let terrain = world
                    .spawn((
                        flat_terrain(),
                        GlobalTransform::IDENTITY,
                        InheritedVisibility::VISIBLE,
                    ))
                    .id();
                if terrain_exempt {
                    world.entity_mut(terrain).insert(OriginExempt);
                }
                if anchor_exempt {
                    world.entity_mut(anchor).insert(OriginExempt);
                }
                let mut producer = SurfaceAccumulationFeature3d::default();
                let packet = crate::gpu::test_frame(
                    &world,
                    [(camera, ViewMapping3d::new(Mat4::IDENTITY).unwrap())],
                );
                producer.extract(&world, &[&packet]);
                let before = producer
                    .scopes
                    .values()
                    .next()
                    .unwrap()
                    .accumulation
                    .unwrap();
                let delta = Vec3::new(16.125, 4.5, -7.75);
                world.insert_resource(WorldOriginOffset3d {
                    accumulated_offset: delta.as_dvec3().to_array(),
                    generation: 1,
                    last_delta: delta,
                });
                for (entity, initial, exempt) in [
                    (terrain, Vec3::ZERO, terrain_exempt),
                    (anchor, anchor_position, anchor_exempt),
                ] {
                    let position = initial - if exempt { Vec3::ZERO } else { delta };
                    world
                        .entity_mut(entity)
                        .insert(GlobalTransform::from_transform(
                            Transform::from_translation(position),
                        ));
                }
                producer.extract(&world, &[&packet]);
                let field = producer.scopes.values().next().unwrap();
                let after = field.accumulation.unwrap();
                assert_eq!(after.scope, before.scope);
                let shift = match (terrain_exempt, anchor_exempt) {
                    (false, true) => delta,
                    (true, false) => -delta,
                    _ => Vec3::ZERO,
                };
                assert_eq!(
                    after.basis,
                    [
                        before.basis[0] + f64::from(shift.x),
                        before.basis[1],
                        before.basis[2] + f64::from(shift.z),
                    ]
                );
                assert_eq!(
                    field.scene_offset,
                    if terrain_exempt {
                        delta.as_dvec3().to_array()
                    } else {
                        [0.0; 3]
                    }
                );
            }
        }
    }

    #[test]
    fn matrix_only_views_publish_fields_on_contributing_layers() {
        let mut world = World::new();
        let terrain_layers = RenderLayers::layer(2);
        let anchor_layers = RenderLayers::layer(5);
        let camera = world.spawn(terrain_layers).id();
        let anchor_camera = world.spawn(anchor_layers).id();
        let unrelated = world.spawn(RenderLayers::layer(7)).id();
        let mut terrain = flat_terrain();
        terrain.settings.render_layers = terrain_layers;
        world.spawn((
            terrain,
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ));
        let position = Vec3::new(24.0, 5.0, -48.0);
        world.spawn((
            SurfaceAccumulation3d::default(),
            GlobalTransform::from_transform(Transform::from_translation(position)),
            anchor_layers,
        ));
        let matrix = ViewMapping3d::new(Mat4::from_translation(Vec3::X * 400.0)).unwrap();
        let frame = crate::gpu::test_frame(
            &world,
            [
                (camera, matrix),
                (anchor_camera, matrix),
                (unrelated, matrix),
            ],
        );
        let mut producer = SurfaceAccumulationFeature3d::default();
        producer.extract(&world, &[&frame]);
        assert!(producer.scopes.values().any(|s| {
            s.accumulation
                .is_some_and(|a| a.basis == [24.0, 0.25, -48.0])
        }));
        for view in frame.views() {
            let mut metadata = ViewMetadata::default();
            producer.publish_view_metadata(view, &mut metadata);
            let height = metadata.get::<WorldTerrainHeightFieldMetadata>();
            assert_eq!(
                height.map(|height| height.render_layers),
                (view.camera_entity == camera).then_some(terrain_layers)
            );
            let coverage = metadata.get::<WorldAccumulationFieldMetadata>();
            assert_eq!(
                coverage.map(|field| field.render_layers),
                (view.camera_entity != unrelated).then_some(if view.camera_entity == camera {
                    terrain_layers.union(anchor_layers)
                } else {
                    anchor_layers
                })
            );
        }
    }

    #[test]
    fn static_height_export_reuses_only_the_same_live_content() {
        let surface = Surface::new(
            Entity::PLACEHOLDER,
            HeightSource::from(&flat_terrain()),
            Affine3A::IDENTITY,
        )
        .unwrap();
        let build = || HeightFrame::new(&surface).unwrap();
        let confirmed = build().key();
        let lease = GpuAllocation::default();
        let id = lease.id();
        let reusable = |next: &HeightFrame| next.key().reuses(confirmed, id, None);
        assert!(reusable(&build()));
        let mut next = build();
        next.transform[9] = 1.0f32.to_bits();
        assert!(!reusable(&next));
        assert!(!build().key().reuses(confirmed, id, Some(next.key())));
        let mut next = build();
        next.asset = flat_terrain().heightfield;
        assert!(!reusable(&next));
        let mut next = build();
        next.metadata.bounds.min_xz[0] += 1.0;
        assert!(!reusable(&next));
        let mut next = build();
        next.extent.width *= 2;
        assert!(!reusable(&next));
        drop(lease);
        assert!(!reusable(&build()));
    }

    #[test]
    fn height_ray_and_metadata_share_submeter_center_at_large_translation() {
        let surface = Surface::new(
            Entity::PLACEHOLDER,
            HeightSource::from(&flat_terrain()),
            Affine3A::from_translation(Vec3::Y * 8_388_608.0),
        )
        .unwrap();
        let frame = HeightFrame::new(&surface).unwrap();
        assert_eq!(frame.metadata.bounds.height_origin_y, 8_388_608.25);
        let local_from_world = Mat4::from_cols_array_2d(&frame.params.local_from_world);
        assert_eq!(
            local_from_world.transform_point3(Vec3::ZERO),
            Vec3::Y * 0.25
        );
    }

    #[test]
    fn sources_respect_field_layers_with_and_without_interactor_snapshots() {
        let mut world = World::new();
        let field_layers = RenderLayers::layer(2);
        let other_layers = RenderLayers::layer(7);
        let mut spawn_sources = |layers| {
            world
                .spawn((
                    SurfaceAccumulationShelter3d::default(),
                    SurfaceAccumulationWarmSource3d::default(),
                    WorldInteractor3d::default(),
                    GlobalTransform::IDENTITY,
                    layers,
                ))
                .id()
        };
        let included = spawn_sources(field_layers);
        spawn_sources(other_layers);

        let mut sources = Vec::new();
        capture_sources(&world, [0.0; 3], field_layers, 1.0, &mut sources);
        assert_eq!(
            sources
                .iter()
                .map(|source| source.params[3])
                .collect::<Vec<_>>(),
            [0.0, 1.0, 2.0]
        );

        let mut state = WorldInteractorState3d::default();
        let mut query = world.query::<(
            Entity,
            &WorldInteractor3d,
            &GlobalTransform,
            Option<&RenderLayers>,
        )>();
        state.extract_layered(1.0, WorldOriginOffset3d::default(), query.iter(&world));
        world.insert_resource(state);
        world.entity_mut(included).insert(other_layers);
        sources.clear();
        capture_sources(&world, [0.0; 3], field_layers, 1.0, &mut sources);
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].params[3], 2.0);
    }

    #[test]
    fn directed_accumulation_anchors_shelters_and_heat_restore_canonical_together() {
        let mut world = World::new();
        let entity = world
            .spawn((
                SurfaceAccumulation3d::default(),
                SurfaceAccumulationShelter3d::default(),
                SurfaceAccumulationWarmSource3d::default(),
                GlobalTransform::from_transform(Transform::from_xyz(100.0, 0.0, 0.0)),
            ))
            .id();
        let mut poses = CameraPresentationPoses::default();
        poses.insert_pose(entity, Affine3A::from_translation(Vec3::X * 20.0));
        world.insert_resource(poses);
        let mut sources = Vec::new();
        for expected in [20.0, 100.0] {
            sources.clear();
            capture_sources(
                &world,
                [0.0; 3],
                RenderLayers::default(),
                0.02,
                &mut sources,
            );
            assert_eq!(position(&world, entity), Some(Vec3::X * expected));
            assert_eq!(sources.len(), 2);
            assert_eq!(
                Mat4::from_cols_array_2d(&sources[0].local_from_field)
                    .transform_point3(Vec3::ZERO)
                    .x,
                -expected
            );
            assert_eq!(sources[1].shape[0], expected);
            assert_eq!(
                world
                    .get::<GlobalTransform>(entity)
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
    fn no_terrain_height_and_heat_stay_at_the_same_absolute_height_after_rebase() {
        let mut world = World::new();
        let camera = world.spawn_empty().id();
        let anchor = world
            .spawn((SurfaceAccumulation3d::default(), GlobalTransform::IDENTITY))
            .id();
        let heat_pose =
            |height| GlobalTransform::from_transform(Transform::from_translation(Vec3::Y * height));
        let heat = world
            .spawn((SurfaceAccumulationWarmSource3d::default(), heat_pose(0.25)))
            .id();
        let frame = crate::gpu::test_frame(
            &world,
            [(camera, ViewMapping3d::new(Mat4::IDENTITY).unwrap())],
        );
        let mut producer = SurfaceAccumulationFeature3d::default();
        producer.extract(&world, &[&frame]);
        let before = producer
            .scopes
            .values()
            .next()
            .unwrap()
            .accumulation
            .unwrap();
        let source = producer.scopes.values().next().unwrap().sources[0].shape;
        assert_eq!(source[1], 0.25);

        world.insert_resource(WorldOriginOffset3d {
            accumulated_offset: [0.0, 4096.0, 0.0],
            ..Default::default()
        });
        world.entity_mut(anchor).insert(heat_pose(-4096.0));
        world.entity_mut(heat).insert(heat_pose(-4095.75));
        producer.extract(&world, &[&frame]);
        let after = producer
            .scopes
            .values()
            .next()
            .unwrap()
            .accumulation
            .unwrap();
        assert_eq!(before.basis, after.basis);
        assert_eq!(after.basis[1], 0.0);
        assert_eq!(
            producer.scopes.values().next().unwrap().sources[0].shape,
            source
        );
    }

    #[test]
    fn allocation_snapshots_survive_cache_clear_until_their_allocation_or_world_retires() {
        let mut world = World::new();
        let camera = world.spawn_empty().id();
        world.spawn(SurfaceAccumulation3d::default());
        let frame = crate::gpu::test_frame(
            &world,
            [(camera, ViewMapping3d::new(Mat4::IDENTITY).unwrap())],
        );
        let mut producer = SurfaceAccumulationFeature3d::default();
        producer.extract(&world, &[&frame]);
        let captured = producer
            .scopes
            .values()
            .next()
            .unwrap()
            .accumulation
            .unwrap();
        let allocation = GpuAllocation::default();
        let id = allocation.id();
        producer.history.snapshots.insert(id, captured);
        producer.clear_caches();
        producer.extract(&world, &[&frame]);
        assert_eq!(producer.history.snapshots[&id].basis, captured.basis);

        drop(allocation);
        producer.extract(&world, &[&frame]);
        assert!(producer.history.snapshots.is_empty());

        let allocation = GpuAllocation::default();
        producer.history.snapshots.insert(allocation.id(), captured);
        producer.extract(&World::new(), &[]);
        assert!(producer.history.snapshots.is_empty());
    }
}
