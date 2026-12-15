use std::{
    collections::{HashMap, HashSet},
    hash::{DefaultHasher, Hash, Hasher},
};

use nara_core::{Vec2, Vec3};
use nara_ecs::{
    Entity, World,
    bevy_ecs::{query::QueryState, world::WorldId},
};
use nara_render_3d::{
    CameraEntityExclusions3d, FeatureDescriptor, FeatureFlags, RenderFeature3d,
    RenderFeature3dStage, ViewMetadata, WorldFieldBounds3d, WorldFieldShared,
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
use nara_render_data::{HydrologyWaterBody3d, RenderLayers};
use nara_scene::spatial::wind3d::EnvironmentSnapshot3d;
use nara_scene::{
    EnvironmentFrame3d, WorldOriginOffset3d,
    spatial::{GlobalTransform3d, InheritedVisibility},
};

use crate::{HydrologyField3d, River3d, Water3d, gpu::camera_position};

const SIDE: u32 = 256;
const LABEL: &str = "nara_hydrology_field_3d";
const KEY: nara_render_core::gpu::GraphResourceKey = WorldFieldShared::HYDROLOGY;

type Bodies = (
    Entity,
    &'static Water3d,
    &'static GlobalTransform3d,
    &'static InheritedVisibility,
);

#[derive(Clone, Copy)]
struct FieldContent {
    metadata: WorldHydrologyFieldMetadata,
    sources: u64,
    fingerprint: u64,
}

#[derive(Clone, Copy)]
struct FieldVersion {
    fingerprint: u64,
    allocation: GpuAllocationId,
}

struct HydrologyView<'a> {
    id: RenderViewId,
    layers: RenderLayers,
    exclusions: Option<&'a CameraEntityExclusions3d>,
    position: [f64; 3],
}

impl HydrologyView<'_> {
    fn sees(&self, entity: Entity, layers: RenderLayers) -> bool {
        self.layers.intersects(layers)
            && self
                .exclusions
                .is_none_or(|excluded| !excluded.0.contains(&entity))
    }
}

/// Publishes the calm water column before view visibility and shading.
/// Views with differing contributing sources fall back when they cannot share the field.
#[derive(Default)]
pub struct HydrologyFeature3d {
    world: Option<WorldId>,
    rivers: Option<QueryState<(Entity, &'static River3d)>>,
    waters: Option<QueryState<Bodies>>,
    consumers: HashSet<RenderViewId>,
    field: HydrologyField3d,
    content: Option<FieldContent>,
    confirmed: Option<FieldVersion>,
    submitted: Option<FieldVersion>,
    recorded: Option<FieldVersion>,
    texels: Vec<[f32; 4]>,
    gpu: Option<Producer>,
}

impl HydrologyFeature3d {
    fn reuses_committed(&self, fingerprint: u64) -> bool {
        self.confirmed.is_some_and(|version| {
            version.fingerprint == fingerprint && version.allocation.is_live()
        }) && self
            .submitted
            .is_none_or(|version| version.fingerprint == fingerprint)
    }
}

impl RenderFeature3d for HydrologyFeature3d {
    fn descriptor(&self) -> FeatureDescriptor {
        FeatureDescriptor {
            flags: FeatureFlags::COMPUTE_ONLY,
            ..FeatureDescriptor::new(RenderFeature3dStage::PreVisibility)
        }
    }

    fn extract(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        let last_content = self.content.take();
        if self.world != Some(world.id()) {
            self.rivers = None;
            self.waters = None;
            self.confirmed = None;
            self.submitted = None;
            self.world = Some(world.id());
        }
        self.consumers.clear();
        let cameras: Vec<_> = frames
            .iter()
            .flat_map(|frame| frame.views().iter().map(|view| (*frame, view)))
            .filter_map(|(frame, view)| {
                let position = camera_position(world, view)?;
                let layers = world
                    .get::<RenderLayers>(view.camera_entity)
                    .copied()
                    .unwrap_or_default();
                let origin = frame.world_origin_offset();
                Some(HydrologyView {
                    id: view.id,
                    layers,
                    exclusions: world.get::<CameraEntityExclusions3d>(view.camera_entity),
                    position: std::array::from_fn(|i| origin[i] + f64::from(position[i])),
                })
            })
            .collect();
        if cameras.iter().all(|view| view.layers.is_empty()) {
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
        let environment = EnvironmentSnapshot3d::capture(world).current(0.0);
        let mut rivers: Vec<_> = self
            .rivers
            .iter()
            .flat_map(|query| query.iter_manual(world))
            .filter(|(entity, river)| {
                cameras
                    .iter()
                    .any(|view| view.sees(*entity, river.render_layers))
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
                        .any(|view| view.sees(*entity, water.render_layers))
            })
            .collect();
        waters.sort_unstable_by_key(|(entity, ..)| *entity);

        // A submission has one texture. A view can use it only if it sees every source.
        let mut compatible: Vec<_> = cameras
            .iter()
            .filter(|view| {
                rivers
                    .iter()
                    .all(|(entity, river)| view.sees(*entity, river.render_layers))
            })
            .collect();
        let mut hash = DefaultHasher::new();
        hash_environment(&mut hash, environment, origin);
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
        for (entity, water, transform, _) in waters {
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
            compatible.retain(|view| view.sees(entity, water.render_layers));
            if water.infinite_ocean {
                ocean_height = ocean_height
                    .min(origin.accumulated_offset[1] + f64::from(transform.translation().y));
            } else {
                let half = water.size * 0.5;
                for [x, z] in [[-1.0, -1.0], [-1.0, 1.0], [1.0, -1.0], [1.0, 1.0]] {
                    bounds.include(origin.local_to_world_f64(affine.transform_point3(Vec3::new(
                        x * half.x,
                        0.0,
                        z * half.y,
                    ))));
                }
            }
            contributing_layers = contributing_layers.union(water.render_layers);
            affine.to_cols_array().map(f32::to_bits).hash(&mut hash);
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
        if compatible.is_empty() {
            return;
        }
        self.consumers.extend(compatible.iter().map(|view| view.id));
        if ocean_height.is_finite() {
            let [min, max] = ocean_bounds(compatible.iter().map(|view| view.position));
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
        self.field
            .rebuild(rivers.iter().map(|(_, river)| *river), bodies, environment);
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
            self.content = Some(FieldContent {
                metadata: WorldHydrologyFieldMetadata {
                    bounds,
                    render_layers: contributing_layers,
                },
                sources,
                fingerprint: hash.finish(),
            });
        }
    }

    fn publish_view_metadata(&self, view: &ExtractedView, metadata: &mut ViewMetadata) {
        if let Some(content) = self.content
            && self.consumers.contains(&view.id)
        {
            metadata.insert(content.metadata);
        }
    }

    fn plan_pre_visibility(
        &self,
        pass: &mut SubmissionPassPlan<'_>,
    ) -> Result<(), WgpuRenderError> {
        if let Some(content) = self.content {
            if self.reuses_committed(content.fingerprint) {
                return pass.publish_committed(KEY);
            }
            pass.write_texture(
                KEY,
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

    fn record_pre_visibility(
        &mut self,
        pass: &mut SubmissionPassContext<'_>,
    ) -> Result<(), WgpuRenderError> {
        let Some(content) = self.content else {
            return Ok(());
        };
        if self.reuses_committed(content.fingerprint) {
            return Ok(());
        }
        let bounds = content.metadata.bounds;
        let previous = pass.previous(KEY)?;
        let previous_id = previous.and_then(|field| field.texture.allocation_id);
        self.confirmed = [self.submitted.take(), self.confirmed]
            .into_iter()
            .flatten()
            .find(|version| Some(version.allocation) == previous_id);
        let dst = pass.write(KEY)?;
        let allocation = dst.allocation_id.ok_or(WgpuRenderError::DeviceLost)?;
        let copy = self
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
            self.update_texture(pass, bounds)?;
        }
        pass.publish_write(KEY, &[0])?;
        self.recorded = Some(FieldVersion {
            fingerprint: content.fingerprint,
            allocation,
        });
        Ok(())
    }

    fn finish_frame_extraction(&mut self, submitted: bool) {
        if let Some(recorded) = self.recorded.take().filter(|_| submitted) {
            self.submitted = Some(recorded);
        }
    }

    fn clear_caches(&mut self) {
        self.gpu = None;
        self.confirmed = None;
        self.submitted = None;
        self.recorded = None;
    }
}

impl HydrologyFeature3d {
    fn update_texture(
        &mut self,
        pass: &mut SubmissionPassContext<'_>,
        bounds: WorldFieldBounds3d,
    ) -> Result<(), WgpuRenderError> {
        self.texels.clear();
        self.texels.extend((0..SIDE * SIDE).map(|i| {
            let [x, z] = [i % SIDE, i / SIDE];
            let world = [
                bounds.min_xz[0]
                    + (f64::from(x) + 0.5) * f64::from(bounds.extent_xz[0]) / f64::from(SIDE),
                bounds.height_origin_y,
                bounds.min_xz[1]
                    + (f64::from(z) + 0.5) * f64::from(bounds.extent_xz[1]) / f64::from(SIDE),
            ];
            self.field
                .sample_mean_water(world)
                // Reserve the lowest finite half-float height for dry texels.
                .map_or(
                    [WorldFieldShared::HYDROLOGY_DRY_HEIGHT, 0.0, 0.0, 0.0],
                    |sample| {
                        [
                            ((sample.surface_y - bounds.height_origin_y) as f32)
                                .clamp(WorldFieldShared::HYDROLOGY_MIN_VALID_HEIGHT, 65504.0),
                            sample.flow_velocity.x,
                            sample.flow_velocity.y,
                            sample.ice_thickness,
                        ]
                    },
                )
        }));
        let epoch = pass.gpu_context().epoch();
        if self
            .gpu
            .as_ref()
            .is_none_or(|producer| producer.epoch != epoch)
        {
            self.gpu = Some(Producer::new(pass.device(), epoch));
        }
        let state = self.gpu.as_mut().unwrap();
        let source = pass.upload_buffer(
            LABEL,
            wgpu::BufferUsages::COPY_SRC,
            bytemuck::cast_slice(&self.texels),
        )?;
        pass.encoder
            .copy_buffer_to_buffer(&source, 0, &state.data, 0, state.data.size());
        let dst = pass.write(KEY)?;
        state.groups.retain(|token, _| token.is_live());
        let group = state
            .groups
            .entry(dst.allocation_id.ok_or(WgpuRenderError::DeviceLost)?)
            .or_insert_with(|| {
                bind_group(
                    pass.device(),
                    LABEL,
                    &state.layout,
                    &[
                        binding(0, state.data.as_entire_binding()),
                        texture_binding(1, dst.target.view),
                    ],
                )
            });
        {
            let mut compute = pass.encoder.begin_compute_pass(&Default::default());
            compute.set_pipeline(&state.pipeline);
            compute.set_bind_group(0, &*group, &[]);
            compute.dispatch_workgroups(SIDE.div_ceil(8), SIDE.div_ceil(8), 1);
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

fn hash_environment(
    hash: &mut DefaultHasher,
    frame: EnvironmentFrame3d,
    origin: WorldOriginOffset3d,
) {
    [
        frame.temperature_c,
        frame.surface_targets.frost,
        frame.cyclic_phase,
    ]
    .map(f32::to_bits)
    .hash(hash);
    frame.climate_weights.map(f32::to_bits).hash(hash);
    origin.accumulated_offset.map(f64::to_bits).hash(hash);
    origin.generation.hash(hash);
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
        let center = min[axis].midpoint(max[axis]);
        let radius = ((max[axis] - min[axis]) * 0.5 + 128.0).min(1024.0);
        min[axis] = center - radius;
        max[axis] = center + radius;
    }
    [min, max]
}

struct Producer {
    epoch: GpuEpoch,
    data: wgpu::Buffer,
    layout: wgpu::BindGroupLayout,
    pipeline: wgpu::ComputePipeline,
    groups: HashMap<GpuAllocationId, wgpu::BindGroup>,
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

impl Producer {
    fn new(device: &wgpu::Device, epoch: GpuEpoch) -> Self {
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some(LABEL),
            entries: &hydrology_layout_entries(),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some(LABEL),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let shader = crate::gpu::shader_module(
            device,
            LABEL,
            include_str!("../../shaders/world3d/hydrology.wesl"),
        );
        let pipeline = create_compute_pipeline(
            device,
            &wgpu::ComputePipelineDescriptor {
                label: Some(LABEL),
                layout: Some(&pipeline_layout),
                module: &shader,
                entry_point: Some("cs_main"),
                compilation_options: Default::default(),
                cache: None,
            },
        );
        let data = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(LABEL),
            size: u64::from(SIDE * SIDE) * 16,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::STORAGE,
            mapped_at_creation: false,
        });
        Self {
            epoch,
            data,
            layout,
            pipeline,
            groups: HashMap::new(),
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/hydrology_layout.rs"]
mod tests;
