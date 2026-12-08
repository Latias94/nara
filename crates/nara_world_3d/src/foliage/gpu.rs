use std::{
    collections::HashMap,
    ops::Range,
    sync::{Arc, Weak},
};

use bytemuck::{Pod, Zeroable};
use nara_core::{Mat3, Mat4, Vec2, Vec3, Vec4};
use nara_render_3d::{RenderFeature3dPrepare, RenderFeature3dView};
use nara_render_core::{
    gpu::WgpuRenderError,
    shader::builtin::{FOLIAGE_3D, FOLIAGE_CULL_3D},
};

use crate::{
    Heightfield3dAsset,
    gpu::{Surface, ViewUniform, buffer_layout, finite, immutable_buffer, padded_mat3, rgb},
};

use super::FoliageField3d;

const WORKGROUP_EDGE: u32 = 8;
const BLADE_SIZE: u64 = 48;
const MAX_BLADES: u32 = 524_288;
const INDIRECT_INITIAL: [u32; 4] = [7, 0, 0, 0];

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct FoliageUniform {
    view: ViewUniform,
    world_from_local: [[f32; 4]; 4],
    normal_from_local: [[f32; 4]; 3],
    frustum: [[f32; 4]; 6],
    local_from_grid: [[f32; 4]; 2],
    camera_spacing: [f32; 4],
    grid_origin_eye: [f32; 4],
    cells: [i32; 4],
    field: [u32; 4],
    terrain: [f32; 4],
    limits: [f32; 4],
    blade: [f32; 4],
    wind: [f32; 4],
    phases: [f32; 4],
    colors: [[f32; 4]; 4],
}

impl FoliageUniform {
    pub(super) fn new(
        surface: &Surface<FoliageField3d>,
        view: &RenderFeature3dView<'_>,
        elapsed: f64,
    ) -> Option<Self> {
        let field = &surface.component;
        let terrain = &field.heightfield;
        let distance = finite(field.view_distance, 85.0).clamp(0.1, 100_000.0);
        // Bound dispatch work for very small spacing or very large fields. The effective grid
        // stays the same wherever the camera moves.
        let spacing = finite(field.spacing, 0.30).max(0.01).max(distance / 512.0);
        let radius = (distance / spacing).ceil() + 1.0;

        // The sampling plane is perpendicular to transformed local Y. It is world XZ on a
        // level terrain, and maps back to local XZ even on a tilted or sheared heightfield.
        let transform = surface.world_from_local;
        let up = Vec3::from(transform.matrix3.y_axis).try_normalize()?;
        let axis = if up.x.abs() < 0.9 { Vec3::X } else { Vec3::Z };
        let x = (axis - up * axis.dot(up)).normalize();
        let z = x.cross(up);
        let project = |v: Vec3| Vec2::new(x.dot(v), z.dot(v));
        let eye = project(view.camera_position);
        let origin = project(transform.translation.into());
        let center = (eye / spacing).floor();
        if !center.is_finite() || center.abs().max_element() > (1 << 22) as f32 {
            return None;
        }
        let size = terrain.size();
        let extent = project(transform.matrix3.x_axis.into()).abs() * (size.x * 0.5)
            + project(transform.matrix3.z_axis.into()).abs() * (size.y * 0.5);
        let min = (center - radius).max(((origin - extent) / spacing).floor());
        let max = (center + radius).min(((origin + extent) / spacing).floor());
        if !min.cmple(max).all() {
            return None;
        }
        let cell_count = (max - min).as_ivec2() + 1;
        let from_grid = [x, z].map(|axis| {
            let local = surface.local_from_world.transform_vector3(axis);
            [local.x, local.z, 0.0, 0.0]
        });

        let direction = field.wind_direction.try_normalize().unwrap_or(Vec2::X);
        let phase = f64::from(finite(field.wind_speed, 1.8)) * elapsed;
        let rolling = phase.rem_euclid(std::f64::consts::TAU) as f32;
        let gust = (phase * 0.61).rem_euclid(std::f64::consts::TAU) as f32;
        let minimum_height = finite(field.blade_height_min, 0.38).clamp(0.01, 64.0);
        let [row_x, row_y, row_z, row_w] = view
            .view_proj
            .transpose()
            .to_cols_array_2d()
            .map(Vec4::from_array);
        let frustum = [
            row_w + row_x,
            row_w - row_x,
            row_w + row_y,
            row_w - row_y,
            row_z,
            row_w - row_z,
        ]
        .map(|plane| {
            let length = plane.truncate().length();
            if length > 0.0 {
                (plane / length).to_array()
            } else {
                [0.0; 4]
            }
        });
        Some(Self {
            view: ViewUniform::new(view),
            world_from_local: Mat4::from(transform).to_cols_array_2d(),
            normal_from_local: padded_mat3(
                Mat3::from(surface.local_from_world.matrix3).transpose(),
            ),
            frustum,
            local_from_grid: from_grid,
            camera_spacing: view.camera_position.extend(spacing).to_array(),
            grid_origin_eye: [origin.x, origin.y, eye.x, eye.y],
            cells: [min.x as i32, min.y as i32, cell_count.x, cell_count.y],
            field: [
                terrain.columns() as u32,
                terrain.rows() as u32,
                field.seed,
                field.splat_channel.map_or(4, u32::from),
            ],
            terrain: [
                size.x,
                size.y,
                terrain.height_scale(),
                finite(field.min_elevation, 0.35),
            ],
            limits: [
                finite(field.max_slope_cos, 0.78).clamp(0.0, 1.0),
                finite(field.splat_threshold, 0.25).clamp(0.0, 1.0),
                distance,
                finite(field.lod_distance, 35.0).clamp(0.0, distance * 0.99),
            ],
            blade: [
                finite(field.blade_width, 0.07).clamp(0.002, 16.0),
                minimum_height,
                finite(field.blade_height_max, 0.85).clamp(minimum_height, 64.0),
                0.0,
            ],
            wind: [
                direction.x,
                direction.y,
                finite(field.wind_strength, 0.30).clamp(0.0, 1.5),
                finite(field.wind_gust_scale, 0.42).clamp(0.0, 16.0),
            ],
            phases: [
                rolling,
                gust,
                2.0 / view.viewport.physical_width as f32,
                2.0 / view.viewport.physical_height as f32,
            ],
            colors: [
                field.root_color,
                field.tip_color,
                field.dry_tip_color,
                field.subsurface_color,
            ]
            .map(|color| rgb(color).extend(0.0).to_array()),
        })
    }
}

type HeightfieldKey = (usize, usize, u64);

struct HeightfieldBuffers {
    source: Weak<Heightfield3dAsset>,
    heights: wgpu::Buffer,
    splats: wgpu::Buffer,
}

struct Slot {
    parameters: wgpu::Buffer,
    blades: wgpu::Buffer,
    indirect: wgpu::Buffer,
    render: wgpu::BindGroup,
    cull: Option<(HeightfieldKey, wgpu::BindGroup)>,
}

impl Slot {
    fn new(
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        layout: &wgpu::BindGroupLayout,
        capacity: u32,
    ) -> Result<Self, WgpuRenderError> {
        let parameters = gpu.create_buffer(&wgpu::BufferDescriptor {
            label: Some("nara_foliage3d_uniform"),
            size: size_of::<FoliageUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let blades = gpu.create_buffer(&wgpu::BufferDescriptor {
            label: Some("nara_foliage3d_blades"),
            size: u64::from(capacity) * BLADE_SIZE,
            usage: wgpu::BufferUsages::STORAGE,
            mapped_at_creation: false,
        });
        let indirect = immutable_buffer(
            gpu,
            "nara_foliage3d_indirect",
            wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::INDIRECT
                | wgpu::BufferUsages::COPY_DST,
            bytemuck::bytes_of(&INDIRECT_INITIAL),
        )?;
        let render = bind_buffers(
            gpu.device(),
            "nara_foliage3d_draw",
            layout,
            [&parameters, &blades],
        );
        Ok(Self {
            parameters,
            blades,
            indirect,
            render,
            cull: None,
        })
    }
}

pub(super) struct FoliageGpu {
    compute: wgpu::ComputePipeline,
    compute_layout: wgpu::BindGroupLayout,
    render_shader: wgpu::ShaderModule,
    render_layout: wgpu::BindGroupLayout,
    pipeline_layout: wgpu::PipelineLayout,
    pipelines: HashMap<(wgpu::TextureFormat, u32), wgpu::RenderPipeline>,
    fields: HashMap<HeightfieldKey, HeightfieldBuffers>,
    slots: Vec<Slot>,
}

impl FoliageGpu {
    pub(super) fn new(device: &wgpu::Device) -> Self {
        use wgpu::BufferBindingType::{Storage, Uniform};

        let read = Storage { read_only: true };
        let write = Storage { read_only: false };
        let compute_entries = [Uniform, read, read, write, write];
        let compute_entries: [_; 5] = std::array::from_fn(|binding| wgpu::BindGroupLayoutEntry {
            visibility: wgpu::ShaderStages::COMPUTE,
            ..buffer_layout(binding as u32, compute_entries[binding])
        });
        let compute_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_foliage3d_cull"),
            entries: &compute_entries,
        });
        let compute_pipeline_layout =
            pipeline_layout(device, &compute_layout, "nara_foliage3d_cull");
        let compute = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("nara_foliage3d_cull"),
            layout: Some(&compute_pipeline_layout),
            module: &shader(device, "nara_foliage3d_cull", FOLIAGE_CULL_3D),
            entry_point: Some("cs_main"),
            compilation_options: Default::default(),
            cache: None,
        });
        let render_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_foliage3d_draw"),
            entries: &[
                buffer_layout(0, Uniform),
                wgpu::BindGroupLayoutEntry {
                    visibility: wgpu::ShaderStages::VERTEX,
                    ..buffer_layout(1, read)
                },
            ],
        });
        Self {
            compute,
            compute_layout,
            render_shader: shader(device, "nara_foliage3d", FOLIAGE_3D),
            pipeline_layout: pipeline_layout(device, &render_layout, "nara_foliage3d_draw"),
            render_layout,
            pipelines: HashMap::new(),
            fields: HashMap::new(),
            slots: Vec::new(),
        }
    }

    pub(super) fn prune_heightfields(&mut self) {
        self.fields
            .retain(|_, field| field.source.strong_count() > 0);
        for slot in &mut self.slots {
            if slot
                .cull
                .as_ref()
                .is_some_and(|(key, _)| !self.fields.contains_key(key))
            {
                slot.cull = None;
            }
        }
    }

    pub(super) fn prepare_draw(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        index: usize,
        field: &FoliageField3d,
        uniform: &FoliageUniform,
    ) -> Result<(), WgpuRenderError> {
        let asset = &field.heightfield;
        let key = (
            Arc::as_ptr(asset) as usize,
            asset.heights().len(),
            asset.generation(),
        );
        let source = Arc::downgrade(asset);
        if !self
            .fields
            .get(&key)
            .is_some_and(|cached| Weak::ptr_eq(&cached.source, &source))
        {
            let heights = immutable_buffer(
                gpu,
                "nara_foliage3d_heights",
                wgpu::BufferUsages::STORAGE,
                bytemuck::cast_slice(asset.heights()),
            )?;
            let splats = asset
                .splat_weights()
                .map_or(&[255, 0, 0, 0][..], |weights| bytemuck::cast_slice(weights));
            let splats = immutable_buffer(
                gpu,
                "nara_foliage3d_splats",
                wgpu::BufferUsages::STORAGE,
                splats,
            )?;
            self.fields.insert(
                key,
                HeightfieldBuffers {
                    source,
                    heights,
                    splats,
                },
            );
        }

        let limits = gpu.device().limits();
        let device_capacity = limits
            .max_storage_buffer_binding_size
            .min(limits.max_buffer_size)
            / BLADE_SIZE;
        let capacity = u64::from(field.max_blades.clamp(1, MAX_BLADES)).min(device_capacity) as u32;
        if capacity == 0 {
            return Err(WgpuRenderError::Capacity("nara_foliage3d_blades"));
        }
        if index == self.slots.len() {
            self.slots
                .push(Slot::new(gpu, &self.render_layout, capacity)?);
        } else if self.slots[index].blades.size() < u64::from(capacity) * BLADE_SIZE {
            self.slots[index] = Slot::new(gpu, &self.render_layout, capacity)?;
        }
        let slot = &mut self.slots[index];
        let mut uniform = *uniform;
        uniform.blade[3] = capacity as f32;
        gpu.write_buffer(&slot.parameters, 0, bytemuck::bytes_of(&uniform));
        gpu.encoder().clear_buffer(&slot.indirect, 4, Some(4));
        if slot.cull.as_ref().is_some_and(|(cached, _)| *cached != key) {
            slot.cull = None;
        }
        let (_, bindings) = slot.cull.get_or_insert_with(|| {
            let samples = &self.fields[&key];
            (
                key,
                bind_buffers(
                    gpu.device(),
                    "nara_foliage3d_cull",
                    &self.compute_layout,
                    [
                        &slot.parameters,
                        &samples.heights,
                        &samples.splats,
                        &slot.blades,
                        &slot.indirect,
                    ],
                ),
            )
        });
        let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("nara_foliage3d_cull"),
            timestamp_writes: None,
        });
        pass.set_pipeline(&self.compute);
        pass.set_bind_group(0, &*bindings, &[]);
        pass.dispatch_workgroups(
            (uniform.cells[2] as u32).div_ceil(WORKGROUP_EDGE),
            (uniform.cells[3] as u32).div_ceil(WORKGROUP_EDGE),
            1,
        );
        Ok(())
    }

    pub(super) fn pipeline(
        &mut self,
        device: &wgpu::Device,
        view: &RenderFeature3dView<'_>,
    ) -> wgpu::RenderPipeline {
        self.pipelines
            .entry((view.color_format, view.sample_count))
            .or_insert_with(|| {
                device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some("nara_foliage3d"),
                    layout: Some(&self.pipeline_layout),
                    vertex: wgpu::VertexState {
                        module: &self.render_shader,
                        entry_point: Some("vs_main"),
                        compilation_options: Default::default(),
                        buffers: &[],
                    },
                    primitive: wgpu::PrimitiveState {
                        topology: wgpu::PrimitiveTopology::TriangleStrip,
                        ..Default::default()
                    },
                    depth_stencil: Some(wgpu::DepthStencilState {
                        format: view.depth_format,
                        depth_compare: Some(wgpu::CompareFunction::GreaterEqual),
                        depth_write_enabled: Some(true),
                        bias: Default::default(),
                        stencil: Default::default(),
                    }),
                    multisample: wgpu::MultisampleState {
                        count: view.sample_count,
                        ..Default::default()
                    },
                    fragment: Some(wgpu::FragmentState {
                        module: &self.render_shader,
                        entry_point: Some("fs_main"),
                        compilation_options: Default::default(),
                        targets: &[Some(wgpu::ColorTargetState {
                            format: view.color_format,
                            blend: None,
                            write_mask: wgpu::ColorWrites::ALL,
                        })],
                    }),
                    multiview_mask: None,
                    cache: None,
                })
            })
            .clone()
    }

    pub(super) fn draw(&self, pass: &mut wgpu::RenderPass<'_>, draws: Range<usize>) {
        for slot in &self.slots[draws] {
            pass.set_bind_group(0, &slot.render, &[]);
            pass.draw_indirect(&slot.indirect, 0);
        }
    }
}

fn shader(device: &wgpu::Device, label: &str, source: &'static str) -> wgpu::ShaderModule {
    device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(label),
        source: wgpu::ShaderSource::Wgsl(source.into()),
    })
}

fn pipeline_layout(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    label: &str,
) -> wgpu::PipelineLayout {
    device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some(label),
        bind_group_layouts: &[Some(layout)],
        immediate_size: 0,
    })
}

fn bind_buffers<const N: usize>(
    device: &wgpu::Device,
    label: &str,
    layout: &wgpu::BindGroupLayout,
    buffers: [&wgpu::Buffer; N],
) -> wgpu::BindGroup {
    let entries: [_; N] = std::array::from_fn(|index| wgpu::BindGroupEntry {
        binding: index as u32,
        resource: buffers[index].as_entire_binding(),
    });
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some(label),
        layout,
        entries: &entries,
    })
}
