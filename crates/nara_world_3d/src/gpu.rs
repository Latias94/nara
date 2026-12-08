use std::{
    collections::{HashMap, VecDeque},
    num::NonZeroU64,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

use bytemuck::{Pod, Zeroable};
use nara_app::VirtualTime;
use nara_core::{Affine3A, Color, Mat3, Vec3};
use nara_ecs::{
    Component, Entity, World,
    bevy_ecs::{query::QueryState, world::WorldId},
};
use nara_render_3d::{
    CLOUD_SHADOW_LABEL, CloudShadowProjection, RenderFeature3dCascades, RenderFeature3dPrepare,
    RenderFeature3dShadowCasterView, RenderFeature3dView,
};
use nara_render_core::{
    Extent2d, ExtractedView, RenderFramePacket, ViewDimension,
    gpu::{PooledTextureDescriptor, WgpuRenderError},
};
use nara_render_data::RenderLayers;
use nara_scene::spatial::{GlobalTransform3d, InheritedVisibility};

pub(crate) struct Surface<T> {
    pub(crate) entity: Entity,
    pub(crate) component: T,
    pub(crate) world_from_local: Affine3A,
    pub(crate) local_from_world: Affine3A,
}

type SurfaceQuery<T> = (
    Entity,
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
                |(entity, component, transform, visibility)| {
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
                        entity,
                        component: component.clone(),
                        world_from_local,
                        local_from_world,
                    })
                },
            ));
        }
    }
}

pub(crate) struct ComponentQuery<T: Component>(Option<(WorldId, QueryState<&'static T>)>);

impl<T: Component> Default for ComponentQuery<T> {
    fn default() -> Self {
        Self(None)
    }
}

impl<T: Component + Copy> ComponentQuery<T> {
    pub(crate) fn first_enabled(
        &mut self,
        world: &World,
        enabled: impl Fn(&T) -> bool,
    ) -> Option<T> {
        match &mut self.0 {
            Some((id, query)) if *id == world.id() => query.update_archetypes(world),
            slot => *slot = QueryState::try_new(world).map(|query| (world.id(), query)),
        }
        self.0.as_ref()?.1.iter_manual(world).copied().find(enabled)
    }
}

pub(crate) fn virtual_elapsed(world: &World, frame: &RenderFramePacket) -> f64 {
    frame
        .captured_time()
        .map(|time| time.virtual_time())
        .or_else(|| world.get_resource::<VirtualTime>().copied())
        .map_or(0.0, |time| time.elapsed_seconds())
}

/// Returns the fixed-step interpolated clock so rendered water waves remain phase-locked with
/// fixed-step buoyancy even when `DiscardExcess` drops catch-up steps during frame hitches.
/// Falls back to virtual time only when the fixed clock has not been driven (headless render tests).
pub(crate) fn water_elapsed(world: &World, frame: &RenderFramePacket) -> f64 {
    water_elapsed_from_time(world, frame.captured_time())
}

pub(crate) fn water_elapsed_from_time(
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
    fog: [[f32; 4]; 5],
    csm: CascadeUniform,
    caster_direction: [f32; 4],
    caster_radiance: [f32; 4],
    cloud_shadow_bounds: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(crate) struct CascadeUniform {
    matrices: [[[f32; 4]; 4]; 3],
    splits: [f32; 4],
    texel_sizes: [f32; 4],
    inverse_depth_spans: [f32; 4],
    depth_axis: [f32; 4],
    filter: [f32; 4],
}

impl From<RenderFeature3dCascades<'_>> for CascadeUniform {
    fn from(csm: RenderFeature3dCascades<'_>) -> Self {
        Self {
            matrices: csm.matrices.map(|matrix| matrix.to_cols_array_2d()),
            splits: csm.splits.to_array(),
            texel_sizes: Vec3::from_array(csm.texel_sizes).extend(0.0).to_array(),
            inverse_depth_spans: Vec3::from_array(csm.inverse_depth_spans)
                .extend(0.0)
                .to_array(),
            depth_axis: csm.depth_axis.to_array(),
            filter: csm.filter.extend(0.0).to_array(),
        }
    }
}

impl ViewUniform {
    pub(crate) fn new(view: &RenderFeature3dView<'_>) -> Self {
        let lighting = view.lighting;
        let (csm, caster_direction, caster_radiance) = view.shadow_cascades.map_or(
            (
                CascadeUniform::zeroed(),
                (-lighting.sun_direction).extend(0.0).to_array(),
                [0.0; 4],
            ),
            |csm| {
                (
                    csm.into(),
                    (-csm.light_direction)
                        .extend(if csm.is_dominant { 2.0 } else { 1.0 })
                        .to_array(),
                    csm.light_radiance.extend(0.0).to_array(),
                )
            },
        );
        Self {
            view_proj: view.view_proj.to_cols_array_2d(),
            eye: view.eye.to_array(),
            forward: view.forward.extend(0.0).to_array(),
            sun_direction: (-lighting.sun_direction).extend(0.0).to_array(),
            sun_radiance: lighting.sun_radiance.extend(0.0).to_array(),
            ambient: lighting.ambient_color.extend(0.0).to_array(),
            sky_horizon: lighting.sky_horizon.extend(0.0).to_array(),
            sky_zenith: lighting.sky_zenith.extend(0.0).to_array(),
            fog: view.fog_uniform,
            csm,
            caster_direction,
            caster_radiance,
            cloud_shadow_bounds: view
                .cloud_shadow
                .map_or([0.0; 4], CloudShadowProjection::uniform),
        }
    }
}

pub(crate) fn shadow_view<'a>(
    cascade: &RenderFeature3dShadowCasterView<'a>,
) -> RenderFeature3dView<'a> {
    let mut view = cascade.camera.clone();
    view.view_proj = cascade.world_to_clip;
    view.viewport.physical_width = cascade.resolution;
    view.viewport.physical_height = cascade.resolution;
    view
}

struct WorldLightingEntry {
    shadow: wgpu::TextureView,
    ao: wgpu::TextureView,
    cloud_shadow: wgpu::TextureView,
    csm_token: Option<Weak<()>>,
    cloud_token: Option<Weak<()>>,
    group: wgpu::BindGroup,
}

fn weak_matches(cached: Option<&Weak<()>>, current: Option<&Weak<()>>) -> bool {
    match (cached, current) {
        (None, None) => true,
        (Some(a), Some(b)) => a.strong_count() > 0 && Weak::ptr_eq(a, b),
        _ => false,
    }
}

pub(crate) struct WorldLighting {
    pub(crate) layout: wgpu::BindGroupLayout,
    comparison: wgpu::Sampler,
    linear_clamp: wgpu::Sampler,
    fallback: wgpu::TextureView,
    bindings: VecDeque<WorldLightingEntry>,
}

impl WorldLighting {
    pub(crate) fn new(device: &wgpu::Device) -> Self {
        let fragment = wgpu::ShaderStages::FRAGMENT;
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_world_lighting"),
            entries: &[
                texture_layout(
                    0,
                    fragment,
                    wgpu::TextureSampleType::Depth,
                    wgpu::TextureViewDimension::D2Array,
                ),
                sampler_layout(1, fragment, wgpu::SamplerBindingType::Comparison),
                texture_layout(
                    2,
                    fragment,
                    wgpu::TextureSampleType::Float { filterable: false },
                    wgpu::TextureViewDimension::D2,
                ),
                texture_layout(
                    3,
                    fragment,
                    wgpu::TextureSampleType::Float { filterable: true },
                    wgpu::TextureViewDimension::D2,
                ),
                sampler_layout(4, fragment, wgpu::SamplerBindingType::Filtering),
            ],
        });
        let comparison = device.create_sampler(&wgpu::SamplerDescriptor {
            compare: Some(wgpu::CompareFunction::GreaterEqual),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let linear_clamp = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("nara_world_cloud_shadow_sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let fallback = device
            .create_texture(&wgpu::TextureDescriptor {
                label: Some("nara_world_empty_cascades"),
                size: wgpu::Extent3d {
                    width: 1,
                    height: 1,
                    depth_or_array_layers: 3,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Depth32Float,
                usage: wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            })
            .create_view(&Default::default());
        Self {
            layout,
            comparison,
            linear_clamp,
            fallback,
            bindings: VecDeque::new(),
        }
    }

    pub(crate) fn prepare(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        view: &RenderFeature3dView<'_>,
    ) -> Result<wgpu::BindGroup, WgpuRenderError> {
        self.bindings.retain(|entry| {
            entry
                .csm_token
                .as_ref()
                .is_none_or(|token| token.strong_count() != 0)
                && entry
                    .cloud_token
                    .as_ref()
                    .is_none_or(|token| token.strong_count() != 0)
        });
        let shadow = view
            .shadow_cascades
            .map_or(&self.fallback, |csm| csm.shadow_map);
        let ao = match view.ambient_visibility {
            Some(ao) => ao.clone(),
            None => gpu.white_image()?,
        };
        let (cloud_shadow, cloud_token) = match view.shared_texture(CLOUD_SHADOW_LABEL) {
            Some((tex, token)) => (tex.clone(), Some(token)),
            None => (gpu.white_image()?, None),
        };
        let entry = self
            .bindings
            .iter()
            .position(|entry| {
                entry.shadow == *shadow
                    && entry.ao == ao
                    && entry.cloud_shadow == cloud_shadow
                    && weak_matches(
                        entry.csm_token.as_ref(),
                        view.shadow_cascades_residency.as_ref(),
                    )
                    && weak_matches(entry.cloud_token.as_ref(), cloud_token.as_ref())
            })
            .and_then(|index| self.bindings.remove(index))
            .unwrap_or_else(|| {
                let group = gpu.device().create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("nara_world_lighting"),
                    layout: &self.layout,
                    entries: &[
                        texture_entry(0, shadow),
                        sampler_entry(1, &self.comparison),
                        texture_entry(2, &ao),
                        texture_entry(3, &cloud_shadow),
                        sampler_entry(4, &self.linear_clamp),
                    ],
                });
                WorldLightingEntry {
                    shadow: shadow.clone(),
                    ao,
                    cloud_shadow,
                    csm_token: view.shadow_cascades_residency.clone(),
                    cloud_token,
                    group,
                }
            });
        let group = entry.group.clone();
        if self.bindings.len() == 16 {
            self.bindings.pop_front();
        }
        self.bindings.push_back(entry);
        Ok(group)
    }
}

pub(crate) fn rgb(color: Color) -> Vec3 {
    Vec3::new(color.r, color.g, color.b).map(|value| finite(value, 0.0).clamp(0.0, 65_504.0))
}

pub(crate) fn sanitized_tint(color: Color) -> Color {
    let [r, g, b] = rgb(color).to_array();
    Color::rgba(r, g, b, finite(color.a, 1.0).clamp(0.0, 1.0))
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
    color: Option<wgpu::TextureFormat>,
    shadow: bool,
    depth: wgpu::TextureFormat,
    samples: u32,
}

impl From<&RenderFeature3dView<'_>> for PipelineKey {
    fn from(view: &RenderFeature3dView<'_>) -> Self {
        Self {
            color: Some(view.color_format),
            shadow: false,
            depth: view.depth_format,
            samples: view.sample_count,
        }
    }
}

impl PipelineKey {
    pub(crate) fn depth(view: &RenderFeature3dView<'_>, shadow: bool) -> Self {
        Self {
            color: None,
            shadow,
            ..view.into()
        }
    }

    fn create(
        self,
        device: &wgpu::Device,
        label: &str,
        shader: &wgpu::ShaderModule,
        bindings: &wgpu::PipelineLayout,
        blend: Option<wgpu::BlendState>,
    ) -> wgpu::RenderPipeline {
        let targets = self.color.map(|format| wgpu::ColorTargetState {
            format,
            blend,
            write_mask: wgpu::ColorWrites::ALL,
        });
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
                depth_write_enabled: Some(blend.is_none()),
                depth_compare: Some(if blend.is_some() {
                    wgpu::CompareFunction::Always
                } else {
                    wgpu::CompareFunction::GreaterEqual
                }),
                stencil: Default::default(),
                bias: if self.shadow {
                    wgpu::DepthBiasState {
                        constant: -2,
                        slope_scale: -1.5,
                        clamp: 0.0,
                    }
                } else {
                    Default::default()
                },
            }),
            multisample: wgpu::MultisampleState {
                count: self.samples,
                ..Default::default()
            },
            fragment: self.color.map(|_| wgpu::FragmentState {
                module: shader,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: std::slice::from_ref(&targets),
            }),
            multiview_mask: None,
            cache: None,
        })
    }
}

pub(crate) struct SurfacePipeline {
    pub(crate) bindings: wgpu::BindGroupLayout,
    layout: wgpu::PipelineLayout,
    depth_layout: wgpu::PipelineLayout,
    shader: wgpu::ShaderModule,
    pipelines: HashMap<PipelineKey, wgpu::RenderPipeline>,
    blend: Option<wgpu::BlendState>,
}

impl SurfacePipeline {
    pub(crate) fn new(
        device: &wgpu::Device,
        label: &str,
        shader: &'static str,
        entries: &[wgpu::BindGroupLayoutEntry],
        lighting: &wgpu::BindGroupLayout,
    ) -> Self {
        Self::with_blend(
            device,
            label,
            shader_module(device, label, shader),
            entries,
            None,
            Some(lighting),
        )
    }

    fn with_blend(
        device: &wgpu::Device,
        label: &str,
        shader: wgpu::ShaderModule,
        entries: &[wgpu::BindGroupLayoutEntry],
        blend: Option<wgpu::BlendState>,
        lighting: Option<&wgpu::BindGroupLayout>,
    ) -> Self {
        let bindings = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some(label),
            entries,
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some(label),
            bind_group_layouts: &[Some(&bindings), lighting][..1 + usize::from(lighting.is_some())],
            immediate_size: 0,
        });
        let depth_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some(label),
            bind_group_layouts: &[Some(&bindings)],
            immediate_size: 0,
        });
        Self {
            bindings,
            layout,
            depth_layout,
            shader,
            pipelines: HashMap::new(),
            blend,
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
            .or_insert_with(|| {
                key.create(
                    device,
                    label,
                    &self.shader,
                    if key.color.is_some() {
                        &self.layout
                    } else {
                        &self.depth_layout
                    },
                    self.blend,
                )
            })
            .clone()
    }
}

pub(crate) fn shader_module(
    device: &wgpu::Device,
    label: &str,
    source: &'static str,
) -> wgpu::ShaderModule {
    device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(label),
        source: wgpu::ShaderSource::Wgsl(source.into()),
    })
}

pub(crate) fn compute_pipeline(
    device: &wgpu::Device,
    shader: &wgpu::ShaderModule,
    layout: Option<&wgpu::PipelineLayout>,
    entry: &'static str,
) -> wgpu::ComputePipeline {
    device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some(entry),
        layout,
        module: shader,
        entry_point: Some(entry),
        compilation_options: Default::default(),
        cache: None,
    })
}

pub(crate) fn texture_layout(
    binding: u32,
    visibility: wgpu::ShaderStages,
    sample_type: wgpu::TextureSampleType,
    view_dimension: wgpu::TextureViewDimension,
) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility,
        ty: wgpu::BindingType::Texture {
            sample_type,
            view_dimension,
            multisampled: false,
        },
        count: None,
    }
}

pub(crate) fn sampler_layout(
    binding: u32,
    visibility: wgpu::ShaderStages,
    ty: wgpu::SamplerBindingType,
) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility,
        ty: wgpu::BindingType::Sampler(ty),
        count: None,
    }
}

pub(crate) fn storage_image_layout(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::StorageTexture {
            access: wgpu::StorageTextureAccess::WriteOnly,
            format: wgpu::TextureFormat::Rgba16Float,
            view_dimension: wgpu::TextureViewDimension::D2,
        },
        count: None,
    }
}

pub(crate) fn texture_entry(binding: u32, view: &wgpu::TextureView) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: wgpu::BindingResource::TextureView(view),
    }
}

pub(crate) fn sampler_entry(binding: u32, sampler: &wgpu::Sampler) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: wgpu::BindingResource::Sampler(sampler),
    }
}

pub(crate) fn hdr_storage_image(
    gpu: &mut RenderFeature3dPrepare<'_, '_>,
    label: &str,
    extent: Extent2d,
    extra_usage: wgpu::TextureUsages,
) -> wgpu::TextureView {
    gpu.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width: extent.width,
            height: extent.height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba16Float,
        usage: wgpu::TextureUsages::STORAGE_BINDING
            | wgpu::TextureUsages::TEXTURE_BINDING
            | extra_usage,
        view_formats: &[],
    })
    .create_view(&Default::default())
}

pub(crate) fn uniform_buffer<T: Pod>(
    gpu: &mut RenderFeature3dPrepare<'_, '_>,
    label: &str,
) -> wgpu::Buffer {
    gpu.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size: size_of::<T>() as u64,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

pub(crate) fn copy_uniform<T: Pod>(
    gpu: &mut RenderFeature3dPrepare<'_, '_>,
    label: &'static str,
    buffer: &wgpu::Buffer,
    uniform: &T,
) -> Result<(), WgpuRenderError> {
    // The same scratch buffer can serve consecutive views, even within a single submission.
    let upload = gpu.upload_buffer(
        label,
        wgpu::BufferUsages::COPY_SRC,
        bytemuck::bytes_of(uniform),
    )?;
    gpu.encoder()
        .copy_buffer_to_buffer(&upload, 0, buffer, 0, size_of::<T>() as u64);
    Ok(())
}

/// An encoded initialization can be reused by later commands in queue order. Dropping a failed
/// encoder also drops its callback, which allows a later frame to retry the initialization.
#[derive(Default)]
pub(crate) struct GpuInitialization(Arc<AtomicBool>);

impl GpuInitialization {
    pub(crate) fn run(
        &self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        encode: impl FnOnce(&mut RenderFeature3dPrepare<'_, '_>),
    ) {
        if Arc::strong_count(&self.0) == 1 && !self.0.load(Ordering::Acquire) {
            encode(gpu);
            let ready = Arc::clone(&self.0);
            gpu.encoder()
                .on_submitted_work_done(move || ready.store(true, Ordering::Release));
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(crate) struct VolumeView {
    clip_to_world: [[f32; 4]; 4],
    viewport: [f32; 4],
    scene_bounds: [f32; 4],
    image_size: [u32; 4],
    eye: [f32; 4],
    forward: [f32; 4],
    fog: [[f32; 4]; 5],
}

impl VolumeView {
    pub(crate) fn new(view: &RenderFeature3dView<'_>, extent: Extent2d) -> Self {
        let vp = view.viewport;
        Self {
            clip_to_world: view.inv_view_proj.to_cols_array_2d(),
            viewport: [
                vp.physical_x as f32,
                vp.physical_y as f32,
                vp.physical_width as f32,
                vp.physical_height as f32,
            ],
            scene_bounds: view.scene_color_bounds.to_array(),
            image_size: [extent.width, extent.height, 0, 0],
            eye: view.eye.to_array(),
            forward: view.forward.extend(0.0).to_array(),
            fog: view.fog_uniform,
        }
    }
}

pub(crate) fn volume_extent(view: &ExtractedView, scale: f32) -> Extent2d {
    Extent2d {
        width: (view.viewport.physical_width as f32 * scale)
            .ceil()
            .max(1.0) as u32,
        height: (view.viewport.physical_height as f32 * scale)
            .ceil()
            .max(1.0) as u32,
    }
}

pub(crate) fn volume_texture(view: &ExtractedView, scale: f32) -> PooledTextureDescriptor {
    PooledTextureDescriptor {
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::STORAGE_BINDING,
        ..PooledTextureDescriptor::target(
            volume_extent(view, scale),
            wgpu::TextureFormat::Rgba16Float,
        )
    }
}

pub(crate) struct VolumeInputs<'a> {
    pub(crate) extent: Extent2d,
    pub(crate) depth: &'a wgpu::TextureView,
    pub(crate) source: &'a wgpu::TextureView,
    pub(crate) sampler: &'a wgpu::Sampler,
}

struct VolumeBindings {
    depth: wgpu::TextureView,
    source: wgpu::TextureView,
    image: wgpu::TextureView,
    residency: [Option<Weak<()>>; 3],
    compute: wgpu::BindGroup,
    composite: wgpu::BindGroup,
}

pub(crate) struct VolumePass {
    label: &'static str,
    compute_layout: wgpu::BindGroupLayout,
    compute: wgpu::ComputePipeline,
    composite: SurfacePipeline,
    uniform: wgpu::Buffer,
    bindings: VecDeque<VolumeBindings>,
    draw: Option<wgpu::RenderPipeline>,
}

impl VolumePass {
    pub(crate) fn new<T: Pod>(
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        label: &'static str,
        source: &'static str,
        blend: wgpu::BlendState,
        extra: [wgpu::BindGroupLayoutEntry; 2],
    ) -> Self {
        let device = gpu.device();
        let shader = shader_module(device, label, source);
        let compute = wgpu::ShaderStages::COMPUTE;
        let fragment = wgpu::ShaderStages::FRAGMENT;
        let depth_layout = |stage| {
            texture_layout(
                1,
                stage,
                wgpu::TextureSampleType::Depth,
                wgpu::TextureViewDimension::D2,
            )
        };
        let uniform = |visibility| wgpu::BindGroupLayoutEntry {
            visibility,
            ..buffer_layout(0, wgpu::BufferBindingType::Uniform)
        };
        let compute_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some(label),
            entries: &[
                uniform(compute),
                depth_layout(compute),
                storage_image_layout(3),
                extra[0],
                extra[1],
            ],
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some(label),
            bind_group_layouts: &[Some(&compute_layout)],
            immediate_size: 0,
        });
        Self {
            label,
            compute: compute_pipeline(device, &shader, Some(&layout), "raymarch"),
            compute_layout,
            composite: SurfacePipeline::with_blend(
                device,
                label,
                shader,
                &[
                    uniform(fragment),
                    depth_layout(fragment),
                    texture_layout(
                        2,
                        fragment,
                        wgpu::TextureSampleType::Float { filterable: false },
                        wgpu::TextureViewDimension::D2,
                    ),
                ],
                Some(blend),
                None,
            ),
            uniform: uniform_buffer::<T>(gpu, label),
            bindings: VecDeque::new(),
            draw: None,
        }
    }

    pub(crate) fn clear_draw(&mut self) {
        self.draw = None;
    }

    pub(crate) fn prune_bindings(&mut self, enabled: bool) {
        self.clear_draw();
        self.bindings.retain(|entry| {
            enabled
                && entry
                    .residency
                    .iter()
                    .flatten()
                    .all(|token| token.strong_count() != 0)
        });
    }

    pub(crate) fn prepare<T: Pod>(
        &mut self,
        view: &RenderFeature3dView<'_>,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        input: VolumeInputs<'_>,
        uniform: &T,
    ) -> Result<(), WgpuRenderError> {
        let device = gpu.device();
        let image = gpu.scratch_texture().ok_or(WgpuRenderError::InvalidTarget(
            "volume requires graph scratch",
        ))?;
        self.bindings.retain(|entry| {
            entry
                .residency
                .iter()
                .flatten()
                .all(|token| token.strong_count() != 0)
        });
        let bindings = self
            .bindings
            .iter()
            .position(|entry| {
                &entry.depth == input.depth
                    && &entry.source == input.source
                    && &entry.image == image
            })
            .and_then(|index| self.bindings.remove(index))
            .unwrap_or_else(|| VolumeBindings {
                depth: input.depth.clone(),
                source: input.source.clone(),
                image: image.clone(),
                residency: [
                    view.opaque_depth_residency.clone(),
                    view.shadow_cascades_residency.clone(),
                    gpu.scratch_residency(),
                ],
                compute: device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some(self.label),
                    layout: &self.compute_layout,
                    entries: &[
                        uniform_entry::<T>(&self.uniform, 0),
                        texture_entry(1, input.depth),
                        texture_entry(3, image),
                        texture_entry(4, input.source),
                        sampler_entry(5, input.sampler),
                    ],
                }),
                composite: device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some(self.label),
                    layout: &self.composite.bindings,
                    entries: &[
                        uniform_entry::<T>(&self.uniform, 0),
                        texture_entry(1, input.depth),
                        texture_entry(2, image),
                    ],
                }),
            });
        copy_uniform(gpu, self.label, &self.uniform, uniform)?;
        {
            let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some(self.label),
                timestamp_writes: None,
            });
            pass.set_pipeline(&self.compute);
            pass.set_bind_group(0, &bindings.compute, &[]);
            pass.dispatch_workgroups(
                input.extent.width.div_ceil(8),
                input.extent.height.div_ceil(8),
                1,
            );
        }
        const MAX_BINDINGS: usize = 8;
        if self.bindings.len() == MAX_BINDINGS {
            self.bindings.pop_front();
        }
        self.bindings.push_back(bindings);
        self.draw = Some(self.composite.pipeline(device, self.label, view.into()));
        gpu.record_draw_calls(1);
        Ok(())
    }

    pub(crate) fn record(&self, pass: &mut wgpu::RenderPass<'_>) {
        if let (Some(pipeline), Some(bindings)) = (&self.draw, self.bindings.back()) {
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &bindings.composite, &[]);
            pass.draw(0..3, 0..1);
        }
    }
}
