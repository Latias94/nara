use std::{
    collections::{BTreeMap, HashMap},
    hash::{DefaultHasher, Hash, Hasher},
    sync::{Arc, Mutex},
};

use nara_core::{Vec2, Vec3};
use nara_ecs::{
    Entity, World,
    bevy_ecs::{query::QueryState, world::WorldId},
};
use nara_render_3d::{
    FeatureDescriptor, FeatureFlags, RenderFeature3d, RenderFeature3dStage, ViewMetadata,
    ViewVisibility, WorldFieldBounds3d, WorldFieldScope, WorldFieldShared,
    WorldHydrologyFieldMetadata,
};
use nara_render_core::{
    Extent2d, ExtractedView, RenderFramePacket, RenderViewId,
    gpu::{
        GpuAllocationId, GpuEpoch, PooledTextureDescriptor, SubmissionPassContext,
        SubmissionPassPlan, WgpuRenderError, bind_group, binding, create_compute_pipeline,
        texture_binding,
    },
};
use nara_render_data::RenderLayers;
use nara_render_data_3d::HydrologyWaterBody3d;
use nara_scene::spatial::wind3d::EnvironmentSnapshot3d;
use nara_scene::{
    EnvironmentFrame3d, WorldOriginOffset3d,
    spatial::{GlobalTransform, InheritedVisibility},
};

use crate::{HydrologyField3d, River3d, Water3d, gpu::camera_position};

const SIDE: u32 = 256;
const LABEL: &str = "nara_hydrology_field_3d";
const KEY: nara_render_core::gpu::GraphResourceKey = WorldFieldShared::HYDROLOGY;

type Bodies = (
    Entity,
    &'static Water3d,
    &'static GlobalTransform,
    &'static InheritedVisibility,
);

// Metadata includes the absolute water level, but the GPU texture stores
// heights relative to that level. Track the two independently for a flat ocean.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TextureContent {
    Sampled(u64),
    Uniform([u32; 4]),
}

#[derive(Clone, Copy)]
struct FieldContent {
    metadata: WorldHydrologyFieldMetadata,
    sources: u64,
    fingerprint: TextureContent,
}

#[derive(Clone, Copy)]
struct FieldVersion {
    fingerprint: TextureContent,
    allocation: GpuAllocationId,
}

struct HydrologyView {
    id: RenderViewId,
    visibility: ViewVisibility,
    position: [f64; 3],
}

/// Per-view published hydrology field key & world bounds shared with downstream
/// `PreVisibility` producers such as [`crate::SurfaceAccumulationFeature3d`] (P0-3).
#[derive(Clone, Copy, Debug)]
pub(crate) struct PublishedHydrologyScope {
    pub(crate) key: nara_render_core::gpu::GraphResourceKey,
    pub(crate) metadata: WorldHydrologyFieldMetadata,
}

#[derive(Clone, Default)]
pub(crate) struct PublishedHydrologyScopes(
    pub(crate) Arc<Mutex<HashMap<RenderViewId, PublishedHydrologyScope>>>,
);

impl PublishedHydrologyScopes {
    pub(crate) fn clear(&self) {
        crate::gpu::cache_lock(&self.0).clear();
    }

    pub(crate) fn insert(&self, view: RenderViewId, scope: PublishedHydrologyScope) {
        crate::gpu::cache_lock(&self.0).insert(view, scope);
    }

    pub(crate) fn get(&self, view: RenderViewId) -> Option<PublishedHydrologyScope> {
        crate::gpu::cache_lock(&self.0).get(&view).copied()
    }
}

/// Publishes a calm water column for each distinct set of visible sources.
#[derive(Default)]
pub struct HydrologyFeature3d {
    compute_unavailable: bool,
    world: Option<WorldId>,
    rivers: Option<QueryState<(Entity, &'static River3d)>>,
    waters: Option<QueryState<Bodies>>,
    volumes: nara_ecs::CachedQuery<super::ExclusionQuery<'static>>,
    hulls: nara_ecs::CachedQuery<super::HullExclusionQuery<'static>>,
    exclusions: super::Exclusions,
    published_scopes: PublishedHydrologyScopes,
    dormant: crate::gpu::retention::DormantScopes<HydrologyScope>,
    pipelines: Option<DevicePipelines>,
    scopes: BTreeMap<WorldFieldScope, HydrologyScope>,
}

impl HydrologyFeature3d {
    pub(crate) fn with_published_scopes(published_scopes: PublishedHydrologyScopes) -> Self {
        Self {
            published_scopes,
            ..Self::default()
        }
    }
}

#[derive(Default)]
struct HydrologyScope {
    scope: WorldFieldScope,
    consumers: Vec<HydrologyView>,
    field: HydrologyField3d,
    exclusions: Vec<(crate::WaterExclusion3d, nara_core::Affine3A)>,
    content: Option<FieldContent>,
    texels: Vec<[f32; 4]>,
    device: HydrologyDeviceState,
}

#[derive(Default)]
struct HydrologyDeviceState {
    confirmed: Option<FieldVersion>,
    submitted: Option<FieldVersion>,
    recorded: Option<FieldVersion>,
    gpu: Option<Producer>,
}

impl HydrologyScope {
    fn reuses_committed(&self, fingerprint: TextureContent) -> bool {
        self.device.confirmed.is_some_and(|version| {
            version.fingerprint == fingerprint && version.allocation.is_live()
        }) && self
            .device
            .submitted
            .is_none_or(|version| version.fingerprint == fingerprint)
    }
}

impl RenderFeature3d for HydrologyFeature3d {
    fn name(&self) -> &'static str {
        "world.hydrology"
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
            flags: FeatureFlags::COMPUTE_ONLY,
            ..FeatureDescriptor::new(RenderFeature3dStage::PreVisibility)
        }
    }

    fn extract(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.published_scopes.clear();
        if self.compute_unavailable {
            self.dormant = Default::default();
            self.scopes.clear();
            return;
        }
        if self.world != Some(world.id()) {
            self.rivers = None;
            self.waters = None;
            self.dormant = Default::default();
            self.scopes.clear();
            self.world = Some(world.id());
        }
        self.dormant.begin(&mut self.scopes);
        let cameras: Vec<_> = frames
            .iter()
            .flat_map(|frame| frame.views().iter().map(|view| (*frame, view)))
            .filter_map(|(frame, view)| {
                let position = camera_position(world, view)?;
                let origin = crate::gpu::camera_origin(
                    world,
                    view,
                    WorldOriginOffset3d {
                        accumulated_offset: frame.world_origin_offset(),
                        ..Default::default()
                    },
                );
                Some(HydrologyView {
                    id: view.id,
                    visibility: ViewVisibility::capture(world, view),
                    position: origin.local_to_world_f64(position),
                })
            })
            .collect();
        if cameras
            .iter()
            .all(|view| view.visibility.layers().is_empty())
        {
            return;
        }
        self.rivers = self.rivers.take().or_else(|| QueryState::try_new(world));
        self.waters = self.waters.take().or_else(|| QueryState::try_new(world));
        self.rivers
            .iter_mut()
            .for_each(|query| query.update_archetypes(world));
        self.waters
            .iter_mut()
            .for_each(|query| query.update_archetypes(world));
        let origin = world
            .get_resource::<WorldOriginOffset3d>()
            .copied()
            .unwrap_or_default();
        let environment = EnvironmentSnapshot3d::capture(world)
            .current(crate::gpu::virtual_elapsed(world, frames));
        self.exclusions.capture_all_with_hulls(
            self.volumes.iter(world),
            self.hulls.iter(world),
            world.get_resource::<nara_render_data::CameraPresentationPoses>(),
        );
        self.exclusions.active.sort_unstable_by_key(|row| row.0);
        for (entity, _, inverse, _) in &mut self.exclusions.active {
            if nara_scene::spatial::is_origin_exempt(world, *entity) {
                super::rebase_exclusion(inverse, origin.accumulated_offset);
            }
        }
        let mut rivers: Vec<_> = self
            .rivers
            .iter()
            .flat_map(|query| query.iter_manual(world))
            .filter(|(entity, river)| {
                world
                    .get::<nara_scene::spatial::InheritedVisibility>(*entity)
                    .is_none_or(|v| v.get())
                    && cameras
                        .iter()
                        .any(|view| view.visibility.sees(*entity, river.render_layers))
            })
            .collect();
        rivers.sort_unstable_by_key(|(entity, _)| *entity);
        let mut waters: Vec<_> = self
            .waters
            .iter()
            .flat_map(|query| query.iter_manual(world))
            .filter(|(entity, water, _, visibility)| {
                visibility.get()
                    && water.has_surface()
                    && cameras
                        .iter()
                        .any(|view| view.visibility.sees(*entity, water.render_layers))
            })
            .collect();
        waters.sort_unstable_by_key(|(entity, ..)| *entity);

        for camera in cameras {
            let sees = |entity, layers| camera.visibility.sees(entity, layers);
            let sources = rivers
                .iter()
                .filter(|(e, r)| sees(*e, r.render_layers))
                .map(|(e, _)| *e)
                .chain(
                    waters
                        .iter()
                        .filter(|(e, w, ..)| sees(*e, w.render_layers))
                        .map(|(e, ..)| *e),
                )
                .chain(
                    self.exclusions
                        .active
                        .iter()
                        .filter(|(e, v, ..)| sees(*e, v.render_layers))
                        .map(|row| row.0),
                );
            let scope = WorldFieldScope::new(sources, RenderLayers::NONE);
            let field = self.scopes.entry(scope).or_insert_with(|| {
                let mut field = self.dormant.activate(scope);
                field.scope = scope;
                field.consumers.clear();
                field
            });
            field.consumers.push(camera);
        }
        for field in self.scopes.values_mut() {
            let visibility = &field.consumers[0].visibility;
            let rivers = rivers
                .iter()
                .copied()
                .filter(|(e, r)| visibility.sees(*e, r.render_layers))
                .collect();
            let waters = waters
                .iter()
                .copied()
                .filter(|(e, w, ..)| visibility.sees(*e, w.render_layers))
                .map(|(entity, water, global, _)| {
                    let pose = world
                        .get_resource::<nara_render_data::CameraPresentationPoses>()
                        .map_or_else(|| global.affine(), |poses| poses.resolve(entity, global));
                    (
                        entity,
                        water,
                        GlobalTransform::from_affine(pose),
                        nara_scene::spatial::is_origin_exempt(world, entity),
                    )
                })
                .collect();
            field.exclusions.clear();
            field.exclusions.extend(
                self.exclusions
                    .active
                    .iter()
                    .filter(|(e, v, ..)| visibility.sees(*e, v.render_layers))
                    .map(|(_, volume, inverse, _)| (*volume, *inverse)),
            );
            field.rebuild(rivers, waters, environment, origin);
            if let Some(content) = field.content {
                let published = PublishedHydrologyScope {
                    key: field.scope.key(KEY),
                    metadata: content.metadata,
                };
                for consumer in &field.consumers {
                    self.published_scopes.insert(consumer.id, published);
                }
            }
        }
    }
    fn publish_view_metadata(&self, view: &ExtractedView, metadata: &mut ViewMetadata) {
        for field in self.scopes.values() {
            if let Some(content) = field.content {
                metadata.world_field(
                    KEY,
                    field.scope,
                    content.metadata,
                    field.consumers.iter().any(|c| c.id == view.id),
                    field
                        .consumers
                        .iter()
                        .map(|c| c.visibility.clone())
                        .collect(),
                );
            }
        }
    }
    fn plan_pre_visibility(
        &self,
        pass: &mut SubmissionPassPlan<'_>,
    ) -> Result<(), WgpuRenderError> {
        self.scopes.values().try_for_each(|field| field.plan(pass))
    }
    fn record_pre_visibility(
        &mut self,
        pass: &mut SubmissionPassContext<'_>,
    ) -> Result<(), WgpuRenderError> {
        self.scopes
            .values_mut()
            .try_for_each(|field| field.record(pass, &mut self.pipelines))
    }
    fn finish_frame_extraction(&mut self, submitted: bool) {
        self.dormant.finish(submitted);
        for field in self.scopes.values_mut() {
            field.finish(submitted);
        }
    }
    fn clear_caches(&mut self) {
        self.pipelines = None;
        self.dormant = Default::default();
        for scope in self.scopes.values_mut() {
            scope.device = HydrologyDeviceState::default();
        }
    }
}

impl HydrologyScope {
    fn rebuild(
        &mut self,
        rivers: Vec<(Entity, &River3d)>,
        waters: Vec<(Entity, &Water3d, GlobalTransform, bool)>,
        environment: EnvironmentFrame3d,
        origin: WorldOriginOffset3d,
    ) {
        let last_content = self.content.take();
        let mut hash = DefaultHasher::new();
        hash_environment(&mut hash, environment);
        self.exclusions.len().hash(&mut hash);
        if !self.exclusions.is_empty() {
            origin.accumulated_offset.map(f64::to_bits).hash(&mut hash);
            for (volume, inverse) in &self.exclusions {
                super::hash_exclusion_shape(&volume.shape, &mut hash);
                volume.render_layers.bits().hash(&mut hash);
                inverse.to_cols_array().map(f32::to_bits).hash(&mut hash);
            }
        }
        rivers.len().hash(&mut hash);
        for (_, river) in &rivers {
            river.render_layers.bits().hash(&mut hash);
            river.points.len().hash(&mut hash);
            for point in &river.points {
                point.position.to_array().map(f32::to_bits).hash(&mut hash);
                [
                    point.half_width,
                    point.bed_depth,
                    point.flow_speed,
                    point.shoreline_ice_bias,
                    point.rapids,
                    point.tint.r,
                    point.tint.g,
                    point.tint.b,
                    point.clarity,
                ]
                .map(f32::to_bits)
                .hash(&mut hash);
            }
        }
        let mut bounds = FieldBounds::default();
        let mut contributing_layers = RenderLayers::NONE;
        let mut ocean_height = f64::INFINITY;
        let mut bodies = Vec::with_capacity(waters.len());
        for (_, water, transform, exempt) in waters {
            let origin =
                crate::coordinates::WorldCoordResolver::new(origin.accumulated_offset, exempt)
                    .origin();
            let affine = transform.affine();
            let determinant = affine.matrix3.determinant();
            let x = affine.matrix3.x_axis;
            let z = affine.matrix3.z_axis;
            let horizontal_determinant = Vec2::new(x.x, x.z).perp_dot(Vec2::new(z.x, z.z));
            if !affine.is_finite()
                || !determinant.is_finite()
                || determinant.abs() <= 1.0e-7
                || !horizontal_determinant.is_finite()
                || horizontal_determinant.abs() <= 1.0e-7
            {
                continue;
            }

            if water.infinite_ocean {
                ocean_height = ocean_height
                    .min(origin.accumulated_offset[1] + f64::from(transform.translation().y));
            } else {
                let half = water.size * 0.5;
                for [x, z] in [[-1.0, -1.0], [-1.0, 1.0], [1.0, -1.0], [1.0, 1.0]] {
                    let center = origin.local_to_world_f64(transform.translation());
                    let corner = affine.transform_vector3(Vec3::new(x * half.x, 0., z * half.y));
                    bounds.include(std::array::from_fn(|i| center[i] + f64::from(corner[i])));
                }
            }
            contributing_layers = contributing_layers.union(water.render_layers);
            affine
                .matrix3
                .to_cols_array()
                .map(f32::to_bits)
                .hash(&mut hash);
            origin
                .local_to_world_f64(transform.translation())
                .map(f64::to_bits)
                .hash(&mut hash);
            water.size.to_array().map(f32::to_bits).hash(&mut hash);
            water.infinite_ocean.hash(&mut hash);
            water.render_layers.bits().hash(&mut hash);
            bodies.push(
                HydrologyWaterBody3d {
                    water: *water,
                    world_from_local: affine,
                    origin_offset: origin.accumulated_offset,
                    seconds: 0.0,
                    wind: None,
                }
                .calm(),
            );
        }
        if ocean_height.is_finite() {
            let [min, max] = ocean_bounds(self.consumers.iter().map(|view| view.position));
            bounds.include([min[0], ocean_height, min[1]]);
            bounds.include([max[0], ocean_height, max[1]]);
        }
        bodies.len().hash(&mut hash);
        bounds.hash(&mut hash);
        let sources = hash.finish();
        if last_content.is_some_and(|content| content.sources == sources) {
            self.content = last_content;
            return;
        }
        let flat_ocean = self.exclusions.is_empty()
            && rivers.is_empty()
            && matches!(bodies.as_slice(), [body]
            if body.water.infinite_ocean
                && body.world_from_local.matrix3 == nara_core::Affine3A::IDENTITY.matrix3);
        self.field
            .rebuild(rivers.iter().map(|(_, river)| *river), bodies, environment);
        self.field
            .set_exclusions(origin.accumulated_offset, self.exclusions.iter().copied());
        if let Some([[min_x, min_z], [max_x, max_z]]) = self.field.river_bounds() {
            let y = rivers
                .iter()
                .flat_map(|(_, river)| &river.points)
                .map(|point| point.position.y)
                .filter(|y| y.is_finite())
                .min_by(f32::total_cmp)
                .unwrap_or_default();
            bounds.include([min_x, f64::from(y), min_z]);
            bounds.include([max_x, f64::from(y), max_z]);
            contributing_layers = contributing_layers.union(self.field.river_render_layers());
        }
        if let Some(bounds) = bounds.finish() {
            bounds.min_xz.map(f64::to_bits).hash(&mut hash);
            bounds.extent_xz.map(f32::to_bits).hash(&mut hash);
            bounds.height_origin_y.to_bits().hash(&mut hash);
            // The calm query has no waves. For a single translated infinite plane,
            // depth, flow and ice are constant too. Check both ends of the grid so
            // out-of-range rebased coordinates still use the normal dry-texel path.
            let fingerprint = if flat_ocean
                && let Some(first) = self.texel(bounds, 0)
                && self.texel(bounds, SIDE * SIDE - 1) == Some(first)
            {
                TextureContent::Uniform(first.map(f32::to_bits))
            } else {
                TextureContent::Sampled(hash.finish())
            };
            self.content = Some(FieldContent {
                metadata: WorldHydrologyFieldMetadata {
                    bounds,
                    render_layers: contributing_layers,
                },
                sources,
                fingerprint,
            });
        }
    }

    fn plan(&self, pass: &mut SubmissionPassPlan<'_>) -> Result<(), WgpuRenderError> {
        if let Some(content) = self.content {
            if self.reuses_committed(content.fingerprint) {
                return pass.publish_committed(self.scope.key(KEY));
            }
            pass.write_texture(
                self.scope.key(KEY),
                PooledTextureDescriptor {
                    usage: wgpu::TextureUsages::STORAGE_BINDING
                        | wgpu::TextureUsages::TEXTURE_BINDING
                        | wgpu::TextureUsages::COPY_SRC
                        | wgpu::TextureUsages::COPY_DST,
                    view_dimension: Some(wgpu::TextureViewDimension::D2),
                    ..PooledTextureDescriptor::target(
                        Extent2d::new(SIDE, SIDE).unwrap(),
                        wgpu::TextureFormat::Rgba16Float,
                    )
                },
            )?;
        }
        Ok(())
    }

    fn record(
        &mut self,
        pass: &mut SubmissionPassContext<'_>,
        pipelines: &mut Option<DevicePipelines>,
    ) -> Result<(), WgpuRenderError> {
        let Some(content) = self.content else {
            return Ok(());
        };
        if self.reuses_committed(content.fingerprint) {
            return Ok(());
        }
        let previous = pass.previous(self.scope.key(KEY))?;
        let previous_id = previous.and_then(|field| field.texture.allocation_id);
        self.device.confirmed = [self.device.submitted.take(), self.device.confirmed]
            .into_iter()
            .flatten()
            .find(|version| Some(version.allocation) == previous_id);
        let dst = pass.write(self.scope.key(KEY))?;
        let allocation = dst.allocation_id.ok_or(WgpuRenderError::DeviceLost)?;
        let copy = self
            .device
            .confirmed
            .is_some_and(|version| version.fingerprint == content.fingerprint);
        if copy {
            // Planning cannot inspect the verified version. Preserve it through this first
            // matching update, then publish it directly on subsequent unchanged submissions.
            let source = previous
                .and_then(|field| field.texture.texture)
                .ok_or(WgpuRenderError::DeviceLost)?
                .clone();
            let destination = dst.texture.ok_or(WgpuRenderError::DeviceLost)?.clone();
            pass.encoder.copy_texture_to_texture(
                source.as_image_copy(),
                destination.as_image_copy(),
                destination.size(),
            );
        } else {
            self.update_texture(pass, content, pipelines)?;
        }
        pass.publish_write(self.scope.key(KEY), &[0])?;
        self.device.recorded = Some(FieldVersion {
            fingerprint: content.fingerprint,
            allocation,
        });
        Ok(())
    }

    fn finish(&mut self, submitted: bool) {
        if let Some(recorded) = self.device.recorded.take().filter(|_| submitted) {
            self.device.submitted = Some(recorded);
        }
    }

    fn texel(&self, bounds: WorldFieldBounds3d, i: u32) -> Option<[f32; 4]> {
        let [x, z] = [i % SIDE, i / SIDE];
        let world = [
            bounds.min_xz[0]
                + (f64::from(x) + 0.5) * f64::from(bounds.extent_xz[0]) / f64::from(SIDE),
            bounds.height_origin_y,
            bounds.min_xz[1]
                + (f64::from(z) + 0.5) * f64::from(bounds.extent_xz[1]) / f64::from(SIDE),
        ];
        let sample = self.field.sample_mean_water(world)?;
        Some([
            ((sample.surface_y - bounds.height_origin_y) as f32).clamp(
                WorldFieldShared::HYDROLOGY_MIN_VALID_HEIGHT,
                nara_core::MAX_HALF_FLOAT,
            ),
            sample.velocity.x,
            sample.velocity.z,
            sample.ice_thickness,
        ])
    }

    fn update_texture(
        &mut self,
        pass: &mut SubmissionPassContext<'_>,
        content: FieldContent,
        pipelines: &mut Option<DevicePipelines>,
    ) -> Result<(), WgpuRenderError> {
        self.texels.clear();
        match content.fingerprint {
            TextureContent::Uniform(bits) => self
                .texels
                .resize((SIDE * SIDE) as usize, bits.map(f32::from_bits)),
            TextureContent::Sampled(_) => {
                self.texels.reserve((SIDE * SIDE) as usize);
                for i in 0..SIDE * SIDE {
                    let sample = self.texel(content.metadata.bounds, i);
                    self.texels.push(sample.unwrap_or([
                        WorldFieldShared::HYDROLOGY_DRY_HEIGHT,
                        0.0,
                        0.0,
                        0.0,
                    ]));
                }
            }
        }
        let epoch = pass.gpu_context().epoch();
        if pipelines.as_ref().is_none_or(|p| p.epoch != epoch) {
            nara_render_core::gpu::PipelineTarget::admit_compute(
                pass.gpu_context(),
                "hydrology",
                &[&hydrology_layout_entries()],
                crate::shader::builtin::HYDROLOGY_CS_MAIN_WORKGROUP_SIZE,
                0,
            )?;
            *pipelines = Some(DevicePipelines::new(pass, epoch));
        }
        let pipelines = pipelines.as_ref().unwrap();
        if self.device.gpu.as_ref().is_none_or(|p| p.epoch != epoch) {
            self.device.gpu = Some(Producer::new(pass, epoch)?);
        }
        let state = self.device.gpu.as_mut().unwrap();
        let source = pass.upload_buffer(
            LABEL,
            wgpu::BufferUsages::COPY_SRC,
            bytemuck::cast_slice(&self.texels),
        )?;
        pass.encoder
            .copy_buffer_to_buffer(&source, 0, &state.data, 0, state.data.size());
        let dst = pass.write(self.scope.key(KEY))?;
        state.groups.retain(|token, _| token.is_live());
        let group = state
            .groups
            .entry(dst.allocation_id.ok_or(WgpuRenderError::DeviceLost)?)
            .or_insert_with(|| {
                bind_group(
                    pass.device(),
                    LABEL,
                    &pipelines.layout,
                    &[
                        binding(0, state.data.as_entire_binding()),
                        texture_binding(1, dst.target.view),
                    ],
                )
            });
        {
            pass.encoder.insert_debug_marker("world.hydrology");
            let mut compute = pass.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("nara_world_hydrology"),
                timestamp_writes: None,
            });
            compute.set_pipeline(&pipelines.pipeline);
            compute.set_bind_group(0, &*group, &[]);
            let [x, y, z] = crate::shader::builtin::dispatch::dispatch_workgroups_2d(
                [SIDE, SIDE],
                crate::shader::builtin::HYDROLOGY_CS_MAIN_WORKGROUP_SIZE,
            );
            compute.dispatch_workgroups(x, y, z);
        }
        Ok(())
    }
}

struct FieldBounds {
    min: [f64; 2],
    max: [f64; 2],
    height: f64,
}

impl Default for FieldBounds {
    fn default() -> Self {
        Self {
            min: [f64::INFINITY; 2],
            max: [f64::NEG_INFINITY; 2],
            height: f64::INFINITY,
        }
    }
}

impl FieldBounds {
    fn include(&mut self, [x, y, z]: [f64; 3]) {
        if [x, y, z].into_iter().all(f64::is_finite) {
            self.height = self.height.min(y);
            for (axis, value) in [x, z].into_iter().enumerate() {
                self.min[axis] = self.min[axis].min(value);
                self.max[axis] = self.max[axis].max(value);
            }
        }
    }

    fn hash(&self, hash: &mut DefaultHasher) {
        self.min.map(f64::to_bits).hash(hash);
        self.max.map(f64::to_bits).hash(hash);
        self.height.to_bits().hash(hash);
    }

    fn finish(self) -> Option<WorldFieldBounds3d> {
        let span = std::array::from_fn(|i| (self.max[i] - self.min[i]).max(0.01) as f32);
        (self.height.is_finite() && Vec2::from_array(span).is_finite()).then_some(
            WorldFieldBounds3d {
                min_xz: self.min,
                extent_xz: span,
                height_origin_y: self.height,
            },
        )
    }
}

fn hash_environment(hash: &mut DefaultHasher, frame: EnvironmentFrame3d) {
    let freeze = nara_render_data_3d::freeze_potential(frame);
    // Canonicalize signed zero across the freezing point.
    (freeze + 0.0).to_bits().hash(hash);
}

fn ocean_bounds(cameras: impl IntoIterator<Item = [f64; 3]>) -> [[f64; 2]; 2] {
    let mut bounds = FieldBounds::default();
    for position in cameras {
        bounds.include(position);
    }
    if !bounds.height.is_finite() {
        return [[-128.0; 2], [128.0; 2]];
    }
    let mut min = bounds.min;
    let mut max = bounds.max;
    for axis in 0..2 {
        // Quantize the span too, so independent cameras cannot continuously resize the grid.
        let span = ((max[axis] - min[axis]).round() + 256.0).min(2048.0);
        let texel = span / f64::from(SIDE);
        let start = min[axis].midpoint(max[axis]) - span * 0.5;
        min[axis] = ((start + 128.0) / texel).round() * texel - 128.0;
        max[axis] = min[axis] + span;
    }
    [min, max]
}

struct Producer {
    epoch: GpuEpoch,
    data: wgpu::Buffer,
    groups: HashMap<GpuAllocationId, wgpu::BindGroup>,
}
struct DevicePipelines {
    epoch: GpuEpoch,
    layout: wgpu::BindGroupLayout,
    pipeline: wgpu::ComputePipeline,
}

fn hydrology_layout_entries() -> [wgpu::BindGroupLayoutEntry; 2] {
    use wgpu::{BindingType, ShaderStages};
    [
        wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: ShaderStages::COMPUTE,
            count: None,
            ty: BindingType::Buffer {
                ty: wgpu::BufferBindingType::Storage { read_only: true },
                has_dynamic_offset: false,
                min_binding_size: None,
            },
        },
        wgpu::BindGroupLayoutEntry {
            binding: 1,
            visibility: ShaderStages::COMPUTE,
            count: None,
            ty: BindingType::StorageTexture {
                access: wgpu::StorageTextureAccess::WriteOnly,
                format: wgpu::TextureFormat::Rgba16Float,
                view_dimension: wgpu::TextureViewDimension::D2,
            },
        },
    ]
}

impl DevicePipelines {
    fn new(pass: &mut SubmissionPassContext<'_>, epoch: GpuEpoch) -> Self {
        let device = pass.device();
        let cache = pass.pipeline_cache();
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some(LABEL),
            entries: &hydrology_layout_entries(),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some(LABEL),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let shader = crate::gpu::shader_module(device, LABEL, crate::shader::builtin::HYDROLOGY());
        let pipeline = create_compute_pipeline(
            device,
            &wgpu::ComputePipelineDescriptor {
                label: Some(LABEL),
                layout: Some(&pipeline_layout),
                module: &shader,
                entry_point: Some("cs_main"),
                compilation_options: Default::default(),
                cache,
            },
        );
        Self {
            epoch,
            layout,
            pipeline,
        }
    }
}
impl Producer {
    fn new(pass: &mut SubmissionPassContext<'_>, epoch: GpuEpoch) -> Result<Self, WgpuRenderError> {
        let data = pass
            .uploads()
            .create_buffer(
                &wgpu::BufferDescriptor {
                    label: Some(LABEL),
                    size: u64::from(SIDE * SIDE) * 16,
                    usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::STORAGE,
                    mapped_at_creation: false,
                },
                None,
            )?
            .get(epoch)?
            .clone();
        Ok(Self {
            epoch,
            data,

            groups: HashMap::new(),
        })
    }
}

#[cfg(test)]
#[path = "../../tests/unit/hydrology_layout.rs"]
mod tests;
