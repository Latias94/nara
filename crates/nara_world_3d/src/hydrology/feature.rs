use std::collections::HashMap;

use nara_core::{Vec2, Vec3};
use nara_ecs::{
    Entity, World,
    bevy_ecs::{query::QueryState, world::WorldId},
};
use nara_render_3d::{
    FeatureDescriptor, FeatureFlags, RenderFeature3d, RenderFeature3dStage, ViewMetadata,
    WorldFieldBounds3d, WorldFieldShared, WorldHydrologyFieldMetadata,
};
use nara_render_core::{
    Extent2d, ExtractedView, RenderFramePacket,
    gpu::{
        GpuAllocationId, PooledTextureDescriptor, SubmissionPassContext, SubmissionPassPlan,
        WgpuRenderError, bind_group, binding, create_compute_pipeline, texture_binding,
    },
};
use nara_render_data::{HydrologyWaterBody3d, RenderLayers};
use nara_scene::spatial::wind3d::EnvironmentSnapshot3d;
use nara_scene::{
    WorldOriginOffset3d,
    spatial::{GlobalTransform3d, InheritedVisibility},
};

use crate::{HydrologyField3d, River3d, Water3d, WaterSurfaceQuery, WaterWaveModel};

const SIDE: u32 = 256;
const LABEL: &str = "nara_hydrology_field_3d";
const KEY: nara_render_core::gpu::GraphResourceKey = WorldFieldShared::HYDROLOGY;

type Bodies = (
    &'static Water3d,
    &'static GlobalTransform3d,
    &'static InheritedVisibility,
);

/// Publishes a camera-independent water field before view visibility and shading.
#[derive(Default)]
pub struct HydrologyFeature3d {
    world: Option<WorldId>,
    rivers: Option<QueryState<(Entity, &'static River3d)>>,
    waters: Option<QueryState<Bodies>>,
    field: HydrologyField3d,
    bounds: Option<WorldFieldBounds3d>,
    texels: Vec<[f32; 4]>,
    gpu: Option<Producer>,
}

impl RenderFeature3d for HydrologyFeature3d {
    fn descriptor(&self) -> FeatureDescriptor {
        FeatureDescriptor {
            flags: FeatureFlags::COMPUTE_ONLY,
            ..FeatureDescriptor::new(RenderFeature3dStage::PreVisibility)
        }
    }

    fn extract(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.bounds = None;
        let layers = frames
            .iter()
            .flat_map(|frame| frame.views())
            .filter(|view| view.mapping_3d().is_some())
            .map(|view| {
                world
                    .get::<RenderLayers>(view.camera_entity)
                    .copied()
                    .unwrap_or_default()
            })
            .fold(RenderLayers::NONE, RenderLayers::union);
        if layers.is_empty() {
            return;
        }
        if self.world != Some(world.id()) {
            self.rivers = None;
            self.waters = None;
            self.world = Some(world.id());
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
        let rivers = self
            .rivers
            .iter()
            .flat_map(|query| query.iter_manual(world))
            .map(|(_, river)| river)
            .filter(|river| layers.intersects(river.render_layers));
        let mut min = [f64::INFINITY; 2];
        let mut max = [f64::NEG_INFINITY; 2];
        let mut height = None;
        let mut include = |world: [f64; 3]| {
            if !world.into_iter().all(f64::is_finite) {
                return;
            }
            height.get_or_insert(world[1]);
            min[0] = min[0].min(world[0]);
            min[1] = min[1].min(world[2]);
            max[0] = max[0].max(world[0]);
            max[1] = max[1].max(world[2]);
        };
        let body_center = frames
            .iter()
            .flat_map(|frame| frame.views())
            .find_map(|view| view.mapping_3d()?.camera_world_position())
            .unwrap_or(Vec3::ZERO);
        let bodies = self
            .waters
            .iter()
            .flat_map(|query| query.iter_manual(world))
            .filter_map(|(water, transform, visibility)| {
                if !visibility.get()
                    || !water.has_surface()
                    || !layers.intersects(water.render_layers)
                {
                    return None;
                }
                let affine = transform.affine();
                if water.infinite_ocean {
                    for side in [-128.0, 128.0] {
                        include(origin.local_to_world_f64(Vec3::new(
                            body_center.x + side,
                            transform.translation().y,
                            body_center.z + side,
                        )));
                    }
                } else {
                    let half = water.size * 0.5;
                    for [x, z] in [[-1.0, -1.0], [-1.0, 1.0], [1.0, -1.0], [1.0, 1.0]] {
                        include(origin.local_to_world_f64(affine.transform_point3(Vec3::new(
                            x * half.x,
                            0.0,
                            z * half.y,
                        ))));
                    }
                }
                // Publish the mean column; renderer and buoyancy add their own resolved wave displacement.
                Some(HydrologyWaterBody3d {
                    water: Water3d {
                        wave_model: WaterWaveModel::Gerstner,
                        wave_amplitude: 0.0,
                        ..*water
                    },
                    world_from_local: affine,
                    origin_offset: origin.accumulated_offset,
                    seconds: 0.0,
                    wind: None,
                })
            });
        self.field.rebuild(rivers.clone(), bodies, environment);
        if let Some([start, end]) = self.field.river_bounds() {
            let y = rivers
                .flat_map(|river| &river.points)
                .find(|point| point.position.is_finite())
                .map_or(0.0, |point| f64::from(point.position.y));
            include([f64::from(start.x), y, f64::from(start.y)]);
            include([f64::from(end.x), y, f64::from(end.y)]);
        }
        if let Some(height_origin_y) = height {
            let span = std::array::from_fn(|i| (max[i] - min[i]).max(0.01) as f32);
            if Vec2::from_array(span).is_finite() {
                self.bounds = Some(WorldFieldBounds3d {
                    min_xz: min,
                    extent_xz: span,
                    height_origin_y,
                });
            }
        }
    }

    fn publish_view_metadata(&self, _: &ExtractedView, metadata: &mut ViewMetadata) {
        if let Some(bounds) = self.bounds {
            metadata.insert(WorldHydrologyFieldMetadata {
                bounds,
                render_layers: RenderLayers::ALL,
            });
        }
    }

    fn plan_pre_visibility(
        &self,
        pass: &mut SubmissionPassPlan<'_>,
    ) -> Result<(), WgpuRenderError> {
        if self.bounds.is_some() {
            pass.write_texture(
                KEY,
                PooledTextureDescriptor {
                    usage: wgpu::TextureUsages::STORAGE_BINDING
                        | wgpu::TextureUsages::TEXTURE_BINDING,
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
        let Some(bounds) = self.bounds else {
            return Ok(());
        };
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
                .sample_water(world)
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
        let state = self.gpu.get_or_insert_with(|| Producer::new(pass.device()));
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
        pass.publish_write(KEY, &[0])
    }

    fn clear_caches(&mut self) {
        self.gpu = None;
    }
}

struct Producer {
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
    fn new(device: &wgpu::Device) -> Self {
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
