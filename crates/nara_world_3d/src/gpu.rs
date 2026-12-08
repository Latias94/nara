use std::{collections::HashMap, num::NonZeroU64};

use bytemuck::{Pod, Zeroable};
use nara_core::{Affine3A, Color, Mat3, Vec2, Vec3};
use nara_ecs::{
    Component, World,
    bevy_ecs::{query::QueryState, world::WorldId},
};
use nara_render_3d::{FogMode3d, RenderFeature3dPrepare, RenderFeature3dView};
use nara_render_core::{RenderFramePacket, ViewDimension, gpu::WgpuRenderError};
use nara_render_data::RenderLayers;
use nara_scene::spatial::{GlobalTransform3d, InheritedVisibility};

pub(crate) struct Surface<T> {
    pub(crate) component: T,
    pub(crate) world_from_local: Affine3A,
    pub(crate) local_from_world: Affine3A,
}

type SurfaceQuery<T> = (
    &'static T,
    &'static GlobalTransform3d,
    &'static InheritedVisibility,
);

pub(crate) struct SurfaceExtraction<T: Component> {
    query: Option<(WorldId, QueryState<SurfaceQuery<T>>)>,
    pub(crate) surfaces: Vec<Surface<T>>,
    pub(crate) view_layers: HashMap<nara_render_core::RenderViewId, RenderLayers>,
}

impl<T: Component> Default for SurfaceExtraction<T> {
    fn default() -> Self {
        Self {
            query: None,
            surfaces: Vec::new(),
            view_layers: HashMap::new(),
        }
    }
}

impl<T: Component + Clone> SurfaceExtraction<T> {
    pub(crate) fn capture(&mut self, world: &World, frame: &RenderFramePacket) {
        self.view_layers.clear();
        self.view_layers.extend(
            frame
                .views()
                .iter()
                .filter(|view| view.dimension() == ViewDimension::ThreeD)
                .map(|view| {
                    (
                        view.id,
                        world
                            .get::<RenderLayers>(view.camera_entity)
                            .copied()
                            .unwrap_or_default(),
                    )
                }),
        );
        self.surfaces.clear();
        if self.view_layers.is_empty() {
            return;
        }
        match &mut self.query {
            Some((id, query)) if *id == world.id() => query.update_archetypes(world),
            slot => *slot = QueryState::try_new(world).map(|query| (world.id(), query)),
        }
        if let Some((_, query)) = &self.query {
            self.surfaces.extend(query.iter_manual(world).filter_map(
                |(component, transform, visibility)| {
                    let world_from_local = transform.affine();
                    let determinant = world_from_local.matrix3.determinant();
                    if !visibility.get()
                        || !world_from_local.is_finite()
                        || !determinant.is_finite()
                        || determinant == 0.0
                    {
                        return None;
                    }
                    let local_from_world = world_from_local.inverse();
                    local_from_world.is_finite().then(|| Surface {
                        component: component.clone(),
                        world_from_local,
                        local_from_world,
                    })
                },
            ));
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(crate) struct ViewUniform {
    view_proj: [[f32; 4]; 4],
    eye: [f32; 4],
    forward: [f32; 4],
    sun_direction: [f32; 4],
    sun_radiance: [f32; 4],
    ambient: [f32; 4],
    sky_horizon: [f32; 4],
    sky_zenith: [f32; 4],
    fog: FogUniform,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct FogUniform {
    color_mode: [f32; 4],
    profile: [f32; 4],
    sun_color: [f32; 4],
    sun_direction: [f32; 4],
    near_center: [f32; 4],
}

impl ViewUniform {
    pub(crate) fn new(view: &RenderFeature3dView<'_>) -> Self {
        let lighting = view.lighting;
        let perspective = [
            view.view_proj.x_axis.w,
            view.view_proj.y_axis.w,
            view.view_proj.z_axis.w,
        ]
        .into_iter()
        .any(|entry| entry != 0.0);
        let forward = view
            .view
            .mapping_3d()
            .and_then(|mapping| mapping.ray(Vec2::ZERO))
            .map_or(-Vec3::Z, |ray| ray.direction());
        let near_center = view.inv_view_proj.project_point3(Vec3::Z);
        let eye = if perspective {
            view.camera_position
        } else {
            near_center
        };
        let sun_direction = -lighting.sun_direction;
        let mut fog = FogUniform {
            near_center: near_center.extend(1.0).to_array(),
            ..FogUniform::zeroed()
        };
        if let Some(source) = lighting.fog {
            let (mode, start_or_density, end) = match source.mode {
                FogMode3d::Linear { start, end }
                    if start.is_finite()
                        && start >= 0.0
                        && end.is_finite()
                        && end - start >= f32::MIN_POSITIVE =>
                {
                    (1.0, start, end)
                }
                FogMode3d::Exponential { density } if density.is_finite() && density > 0.0 => {
                    (2.0, density, 0.0)
                }
                FogMode3d::ExponentialSquared { density }
                    if density.is_finite() && density > 0.0 =>
                {
                    (3.0, density, 0.0)
                }
                _ => (0.0, 0.0, 0.0),
            };
            if source.base_height.is_finite()
                && source.height_falloff.is_finite()
                && source.height_falloff >= 0.0
            {
                fog.color_mode = rgb(source.color).extend(mode).to_array();
                fog.profile = [
                    source.base_height,
                    source.height_falloff,
                    start_or_density,
                    end,
                ];
                fog.sun_color = rgb(source.sun_scattering).extend(0.0).to_array();
                fog.sun_direction = sun_direction.extend(0.0).to_array();
            }
        }
        Self {
            view_proj: view.view_proj.to_cols_array_2d(),
            eye: eye.extend(f32::from(perspective)).to_array(),
            forward: forward.extend(0.0).to_array(),
            sun_direction: sun_direction.extend(0.0).to_array(),
            sun_radiance: lighting.sun_radiance.extend(0.0).to_array(),
            ambient: lighting.ambient_color.extend(0.0).to_array(),
            sky_horizon: lighting.sky_horizon.extend(0.0).to_array(),
            sky_zenith: lighting.sky_zenith.extend(0.0).to_array(),
            fog,
        }
    }
}

pub(crate) fn rgb(color: Color) -> Vec3 {
    Vec3::new(color.r, color.g, color.b).map(|value| finite(value, 0.0).clamp(0.0, 65_504.0))
}

pub(crate) fn finite(value: f32, fallback: f32) -> f32 {
    if value.is_finite() { value } else { fallback }
}

pub(crate) fn padded_mat3(matrix: Mat3) -> [[f32; 4]; 3] {
    [matrix.x_axis, matrix.y_axis, matrix.z_axis].map(|column| column.extend(0.0).to_array())
}

pub(crate) fn grid_cell(x: u32, z: u32, stride: u32) -> [u32; 6] {
    let a = z * stride + x;
    let c = a + stride;
    [a, c, a + 1, c, c + 1, a + 1]
}

pub(crate) fn immutable_buffer(
    gpu: &mut RenderFeature3dPrepare<'_, '_>,
    label: &'static str,
    usage: wgpu::BufferUsages,
    bytes: &[u8],
) -> Result<wgpu::Buffer, WgpuRenderError> {
    let size = bytes.len() as u64;
    let limits = gpu.device().limits();
    if size > limits.max_buffer_size
        || (usage.contains(wgpu::BufferUsages::STORAGE)
            && size > limits.max_storage_buffer_binding_size)
    {
        return Err(WgpuRenderError::Capacity(label));
    }
    let buffer = gpu.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size,
        usage,
        mapped_at_creation: true,
    });
    buffer
        .get_mapped_range_mut(..)
        .map_err(|err| WgpuRenderError::Device(err.to_string()))?
        .copy_from_slice(bytes);
    buffer.unmap();
    Ok(buffer)
}

/// Packs a view's draw uniforms into one frame-ring upload with device-aligned binding ranges.
#[derive(Default)]
pub(crate) struct UniformBytes(Vec<u8>);

impl UniformBytes {
    pub(crate) fn clear(&mut self) {
        self.0.clear();
    }

    pub(crate) fn push<T: Pod>(&mut self, data: &T, alignment: usize) -> u64 {
        let offset = self.0.len().next_multiple_of(alignment);
        self.0.resize(offset, 0);
        self.0.extend_from_slice(bytemuck::bytes_of(data));
        offset as u64
    }

    pub(crate) fn upload(
        &self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        label: &'static str,
    ) -> Result<wgpu::Buffer, WgpuRenderError> {
        gpu.upload_buffer(label, wgpu::BufferUsages::UNIFORM, &self.0)
    }
}

pub(crate) fn uniform_entry<T>(buffer: &wgpu::Buffer, offset: u64) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding: 0,
        resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
            buffer,
            offset,
            size: NonZeroU64::new(size_of::<T>() as u64),
        }),
    }
}

pub(crate) fn buffer_layout(
    binding: u32,
    ty: wgpu::BufferBindingType,
) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
        ty: wgpu::BindingType::Buffer {
            ty,
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct PipelineKey {
    color: wgpu::TextureFormat,
    depth: wgpu::TextureFormat,
    samples: u32,
}

impl From<&RenderFeature3dView<'_>> for PipelineKey {
    fn from(view: &RenderFeature3dView<'_>) -> Self {
        Self {
            color: view.color_format,
            depth: view.depth_format,
            samples: view.sample_count,
        }
    }
}

impl PipelineKey {
    pub(crate) fn create(
        self,
        device: &wgpu::Device,
        label: &str,
        shader: &wgpu::ShaderModule,
        bindings: &wgpu::PipelineLayout,
    ) -> wgpu::RenderPipeline {
        device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some(label),
            layout: Some(bindings),
            vertex: wgpu::VertexState {
                module: shader,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: Some(wgpu::DepthStencilState {
                format: self.depth,
                depth_write_enabled: Some(true),
                depth_compare: Some(wgpu::CompareFunction::GreaterEqual),
                stencil: Default::default(),
                bias: Default::default(),
            }),
            multisample: wgpu::MultisampleState {
                count: self.samples,
                ..Default::default()
            },
            fragment: Some(wgpu::FragmentState {
                module: shader,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: self.color,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        })
    }
}

pub(crate) struct SurfacePipeline {
    pub(crate) bindings: wgpu::BindGroupLayout,
    layout: wgpu::PipelineLayout,
    shader: wgpu::ShaderModule,
    pipelines: HashMap<PipelineKey, wgpu::RenderPipeline>,
}

impl SurfacePipeline {
    pub(crate) fn new(
        device: &wgpu::Device,
        label: &str,
        shader: &'static str,
        entries: &[wgpu::BindGroupLayoutEntry],
    ) -> Self {
        let bindings = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some(label),
            entries,
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some(label),
            bind_group_layouts: &[Some(&bindings)],
            immediate_size: 0,
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some(label),
            source: wgpu::ShaderSource::Wgsl(shader.into()),
        });
        Self {
            bindings,
            layout,
            shader,
            pipelines: HashMap::new(),
        }
    }

    pub(crate) fn pipeline(
        &mut self,
        device: &wgpu::Device,
        label: &str,
        key: PipelineKey,
    ) -> wgpu::RenderPipeline {
        self.pipelines
            .entry(key)
            .or_insert_with(|| key.create(device, label, &self.shader, &self.layout))
            .clone()
    }
}
