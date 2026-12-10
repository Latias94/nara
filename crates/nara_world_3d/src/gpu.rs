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
use nara_core::{Affine3A, Color, Mat3, Mat4, Vec2, Vec3};
use nara_ecs::{
    Component, Entity, World,
    bevy_ecs::{query::QueryState, world::WorldId},
};
use nara_render_3d::{
    CLOUD_SHADOW_LABEL, CloudShadowProjection, RenderFeature3dCascades,
    RenderFeature3dLightCookies, RenderFeature3dPrepare, RenderFeature3dShadowCasterView,
    RenderFeature3dView,
};
use nara_render_core::{
    Extent2d, ExtractedView, RenderFramePacket, ViewDimension,
    gpu::{PooledTextureDescriptor, WgpuRenderError},
};
use nara_render_data::{
    AtmosphericSky3d, DayNightSample, RenderLayers, atmosphere3d::AtmosphereParams,
};
use nara_scene::spatial::{GlobalTransform3d, InheritedVisibility};

pub(crate) struct Surface<T> {
    pub(crate) entity: Entity,
    pub(crate) component: T,
    pub(crate) world_from_local: Affine3A,
    pub(crate) local_from_world: Affine3A,
}

impl<T> Surface<T> {
    pub(crate) fn local_eye(&self, view: &RenderFeature3dView<'_>) -> [f64; 3] {
        let eye = view.raster_origin().as_dvec3();
        let center = Vec3::from(self.world_from_local.translation).as_dvec3();
        (Mat3::from(self.local_from_world.matrix3).as_dmat3() * (eye - center)).to_array()
    }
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
    cloud_shadow_direction: [f32; 4],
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
            // PBR light data stores light travel, while WorldView stores directions toward lights.
            cloud_shadow_direction: view.cloud_shadow.map_or([0.0; 4], |projection| {
                (-projection.light_direction).extend(0.0).to_array()
            }),
        }
    }
}

pub(crate) fn shadow_view<'a>(
    cascade: &RenderFeature3dShadowCasterView<'a>,
) -> RenderFeature3dView<'a> {
    let mut view = cascade.camera.clone();
    view.view_proj = cascade.world_to_clip;
    let mut clip = cascade.world_to_clip;
    clip.w_axis = (clip.as_dmat4() * view.raster_origin().as_dvec3().extend(1.0)).as_vec4();
    view.raster_relative_world_to_clip = clip;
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
    cookies: Option<CookieBindingKey>,
    group: wgpu::BindGroup,
}

#[derive(PartialEq, Eq)]
struct CookieBindingKey {
    atlas: wgpu::TextureView,
    view: BufferBindingKey,
    lights: BufferBindingKey,
}

#[derive(PartialEq, Eq)]
struct BufferBindingKey(wgpu::Buffer, u64, Option<wgpu::BufferSize>);

impl From<&wgpu::BufferBinding<'_>> for BufferBindingKey {
    fn from(binding: &wgpu::BufferBinding<'_>) -> Self {
        Self(binding.buffer.clone(), binding.offset, binding.size)
    }
}

impl From<&RenderFeature3dLightCookies<'_>> for CookieBindingKey {
    fn from(cookies: &RenderFeature3dLightCookies<'_>) -> Self {
        Self {
            atlas: cookies.atlas.clone(),
            view: (&cookies.view).into(),
            lights: (&cookies.lights).into(),
        }
    }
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
    directional_cookies: bool,
}

impl WorldLighting {
    pub(crate) fn new(device: &wgpu::Device) -> Self {
        Self::create(device, false)
    }

    pub(crate) fn with_directional_cookies(device: &wgpu::Device) -> Self {
        Self::create(device, true)
    }

    fn create(device: &wgpu::Device, directional_cookies: bool) -> Self {
        let fragment = wgpu::ShaderStages::FRAGMENT;
        let mut entries = vec![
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
        ];
        if directional_cookies {
            entries.extend([
                texture_layout(
                    5,
                    fragment,
                    wgpu::TextureSampleType::Float { filterable: true },
                    wgpu::TextureViewDimension::D2Array,
                ),
                wgpu::BindGroupLayoutEntry {
                    visibility: fragment,
                    ..buffer_layout(6, wgpu::BufferBindingType::Uniform)
                },
                wgpu::BindGroupLayoutEntry {
                    visibility: fragment,
                    ..buffer_layout(7, wgpu::BufferBindingType::Storage { read_only: true })
                },
            ]);
        }
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_world_lighting"),
            entries: &entries,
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
            directional_cookies,
        }
    }

    pub(crate) fn prepare(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        view: &RenderFeature3dView<'_>,
    ) -> Result<wgpu::BindGroup, WgpuRenderError> {
        let cookies = if self.directional_cookies {
            Some(
                view.light_cookies
                    .as_ref()
                    .ok_or(WgpuRenderError::InvalidTarget(
                        "3D surface requires directional light cookie bindings",
                    ))?,
            )
        } else {
            None
        };
        let cookie_key = cookies.map(CookieBindingKey::from);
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
                    && entry.cookies == cookie_key
                    && weak_matches(
                        entry.csm_token.as_ref(),
                        view.shadow_cascades_residency.as_ref(),
                    )
                    && weak_matches(entry.cloud_token.as_ref(), cloud_token.as_ref())
            })
            .and_then(|index| self.bindings.remove(index))
            .unwrap_or_else(|| {
                let mut entries = vec![
                    texture_entry(0, shadow),
                    sampler_entry(1, &self.comparison),
                    texture_entry(2, &ao),
                    texture_entry(3, &cloud_shadow),
                    sampler_entry(4, &self.linear_clamp),
                ];
                if let Some(cookies) = cookies {
                    entries.extend([
                        texture_entry(5, cookies.atlas),
                        wgpu::BindGroupEntry {
                            binding: 6,
                            resource: wgpu::BindingResource::Buffer(cookies.view.clone()),
                        },
                        wgpu::BindGroupEntry {
                            binding: 7,
                            resource: wgpu::BindingResource::Buffer(cookies.lights.clone()),
                        },
                    ]);
                }
                let group = gpu.device().create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("nara_world_lighting"),
                    layout: &self.layout,
                    entries: &entries,
                });
                WorldLightingEntry {
                    shadow: shadow.clone(),
                    ao,
                    cloud_shadow,
                    csm_token: view.shadow_cascades_residency.clone(),
                    cloud_token,
                    cookies: cookie_key,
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

/// Bound celestial radiance by the peak of the scene light while preserving its chromaticity.
pub(crate) fn bounded_celestial_radiance(celestial: Vec3, direct: Vec3) -> Vec3 {
    let peak = celestial.max_element();
    if peak > 0.0 {
        celestial * (direct.max_element().clamp(0.0, peak) / peak)
    } else {
        Vec3::ZERO
    }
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

    pub(crate) fn create(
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

pub(crate) fn repeat_linear_sampler(device: &wgpu::Device, label: &str) -> wgpu::Sampler {
    device.create_sampler(&wgpu::SamplerDescriptor {
        label: Some(label),
        address_mode_u: wgpu::AddressMode::Repeat,
        address_mode_v: wgpu::AddressMode::Repeat,
        address_mode_w: wgpu::AddressMode::Repeat,
        mag_filter: wgpu::FilterMode::Linear,
        min_filter: wgpu::FilterMode::Linear,
        ..Default::default()
    })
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

#[derive(Default)]
pub(crate) struct VolumeAtmospheres(HashMap<nara_render_core::RenderViewId, DayNightSample>);

impl VolumeAtmospheres {
    pub(crate) fn capture(&mut self, world: &World, frame: &RenderFramePacket, enabled: bool) {
        self.0.clear();
        if enabled {
            self.0.extend(
                frame
                    .views()
                    .iter()
                    .filter(|view| view.dimension() == ViewDimension::ThreeD)
                    .filter_map(|view| {
                        let sky = world.get::<AtmosphericSky3d>(view.camera_entity)?;
                        Some((view.id, AtmosphereParams::from(sky).day_night_sample(1.0)))
                    }),
            );
        }
    }

    pub(crate) fn get(&self, view: &RenderFeature3dView<'_>) -> Option<&DayNightSample> {
        self.0.get(&view.view.id)
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(crate) struct VolumeView {
    clip_to_relative: [[f32; 4]; 4],
    relative_to_prev_clip: [[f32; 4]; 4],
    viewport: [f32; 4],
    scene_bounds: [f32; 4],
    image_size: [u32; 4],
    eye: [f32; 4],
    forward: [f32; 4],
    fog: [[f32; 4]; 5],
    origin: [f32; 4],
    depth_axis: [f32; 4],
    reprojection: [f32; 4],
    temporal: [u32; 4],
}

pub(crate) fn rebase_previous_raster_clip(
    previous_relative: Mat4,
    current_origin: Vec3,
    previous_origin: Vec3,
) -> Mat4 {
    // Move the previous projection into the current relative space without forming an
    // absolute world-space matrix or rounding the origin delta before projection.
    let delta = current_origin.as_dvec3() - previous_origin.as_dvec3();
    let translation = previous_relative.as_dmat4() * delta.extend(1.0);
    Mat4::from_cols(
        previous_relative.x_axis,
        previous_relative.y_axis,
        previous_relative.z_axis,
        translation.as_vec4(),
    )
}

impl VolumeView {
    pub(crate) fn origin(view: &RenderFeature3dView<'_>) -> Vec3 {
        view.raster_origin()
    }

    pub(crate) fn new(
        view: &RenderFeature3dView<'_>,
        extent: Extent2d,
        distance_cap: f32,
        temporal_blend: f32,
    ) -> Self {
        let vp = view.viewport;
        let temporal = view.temporal;
        let origin = Self::origin(view);
        let relative_to_clip = view.raster_relative_world_to_clip;
        let relative_to_prev_clip = rebase_previous_raster_clip(
            view.prev_raster_relative_world_to_clip,
            origin,
            temporal.prev_origin,
        );
        let near_normal = |clip: Mat4| (clip.row(3) - clip.row(2)).truncate();
        Self {
            clip_to_relative: relative_to_clip.inverse().to_cols_array_2d(),
            relative_to_prev_clip: relative_to_prev_clip.to_cols_array_2d(),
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
            origin: origin.extend(0.0).to_array(),
            depth_axis: near_normal(relative_to_clip)
                .normalize_or_zero()
                .extend(0.0)
                .to_array(),
            reprojection: [
                distance_cap,
                temporal_blend,
                near_normal(relative_to_prev_clip).length().recip(),
                0.0,
            ],
            temporal: [temporal.frame_index, 0, 0, 0],
        }
    }

    pub(crate) fn with_history(mut self, valid: bool) -> Self {
        self.temporal[1] = valid.into();
        self
    }

    /// Phase at the camera origin in a periodic density field under horizontal world wind.
    pub(crate) fn advected_phase(
        view: &RenderFeature3dView<'_>,
        local_wind: Vec2,
        local_elapsed: f64,
        frequency: f64,
        period: f64,
    ) -> Vec2 {
        let wind = view.wind.params;
        let offset = view.temporal.world_xz_f64(Self::origin(view))
            - local_wind.as_dvec2() * local_elapsed
            - wind.direction.as_dvec2()
                * (f64::from(wind.speed) * f64::from(view.wind.time_seconds));
        let phase = offset * frequency;
        Vec2::new(
            phase.x.rem_euclid(period) as f32,
            phase.y.rem_euclid(period) as f32,
        )
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(crate) struct VolumeWind {
    tile: [f32; 4],
    flow: [f32; 4],
}

impl VolumeWind {
    pub(crate) fn new(view: &RenderFeature3dView<'_>) -> Self {
        let wind = view.wind.params;
        let time = f64::from(view.wind.time_seconds);
        let tile_size = f64::from(wind.noise_scale);
        let uv = VolumeView::advected_phase(view, Vec2::ZERO, 0.0, tile_size.recip(), 1.0);
        let phase =
            (time * f64::from(wind.gust_frequency)).rem_euclid(1.0) as f32 * std::f32::consts::TAU;
        // The mean flow already advances the density phase. Bound the local backtrace to a
        // fraction of the wind tile so the gust and curl warp stays stable over long runtimes.
        let distance = (f64::from(wind.speed) * time).clamp(0.0, tile_size * 0.25) as f32;
        Self {
            tile: [
                uv.x,
                uv.y,
                wind.noise_scale.recip(),
                wind.gust_strength * phase.cos(),
            ],
            flow: [
                wind.direction.x,
                wind.direction.y,
                distance,
                wind.turbulence,
            ],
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
    volume_descriptor(volume_extent(view, scale))
}

fn volume_descriptor(extent: Extent2d) -> PooledTextureDescriptor {
    PooledTextureDescriptor {
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::STORAGE_BINDING,
        ..PooledTextureDescriptor::target(extent, wgpu::TextureFormat::Rgba16Float)
    }
}

pub(crate) struct VolumeInputs<'a> {
    pub(crate) extent: Extent2d,
    pub(crate) depth: &'a wgpu::TextureView,
    pub(crate) source: &'a wgpu::TextureView,
    pub(crate) sampler: &'a wgpu::Sampler,
    pub(crate) weather: Option<&'a wgpu::TextureView>,
    /// A repeat sampler for passes whose source sampler is a comparison sampler.
    pub(crate) wind_sampler: Option<&'a wgpu::Sampler>,
}

struct VolumeBindings {
    textures: [wgpu::TextureView; 8],
    residency: [Option<Weak<()>>; 8],
    raymarch: wgpu::BindGroup,
    resolve: Option<wgpu::BindGroup>,
    composite: wgpu::BindGroup,
}

pub(crate) struct VolumePass {
    label: &'static str,
    history_slot: &'static str,
    geometry_slot: &'static str,
    raymarch_layout: wgpu::BindGroupLayout,
    resolve_layout: wgpu::BindGroupLayout,
    raymarch: wgpu::ComputePipeline,
    resolve: wgpu::ComputePipeline,
    composite: SurfacePipeline,
    uniform: wgpu::Buffer,
    dummy_geometry: wgpu::TextureView,
    bindings: VecDeque<VolumeBindings>,
    draw: Option<wgpu::RenderPipeline>,
}

impl VolumePass {
    pub(crate) fn new<T: Pod>(
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        label: &'static str,
        shader: wgpu::ShaderModule,
        blend: wgpu::BlendState,
        slots: [&'static str; 2],
        raymarch_inputs: &[wgpu::BindGroupLayoutEntry],
    ) -> Self {
        let device = gpu.device();
        let compute = wgpu::ShaderStages::COMPUTE;
        let fragment = wgpu::ShaderStages::FRAGMENT;
        let depth = |stage| {
            texture_layout(
                1,
                stage,
                wgpu::TextureSampleType::Depth,
                wgpu::TextureViewDimension::D2,
            )
        };
        let sampled = |binding, stage| {
            texture_layout(
                binding,
                stage,
                wgpu::TextureSampleType::Float { filterable: false },
                wgpu::TextureViewDimension::D2,
            )
        };
        let uniform = |visibility| wgpu::BindGroupLayoutEntry {
            visibility,
            ..buffer_layout(0, wgpu::BufferBindingType::Uniform)
        };
        let pipeline = |entry, entries| {
            let bindings = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some(entry),
                entries,
            });
            let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some(entry),
                bind_group_layouts: &[Some(&bindings)],
                immediate_size: 0,
            });
            (
                compute_pipeline(device, &shader, Some(&layout), entry),
                bindings,
            )
        };
        let mut raymarch_entries = vec![
            uniform(compute),
            depth(compute),
            storage_image_layout(3),
            storage_image_layout(6),
            texture_layout(
                12,
                compute,
                wgpu::TextureSampleType::Float { filterable: true },
                wgpu::TextureViewDimension::D2,
            ),
        ];
        raymarch_entries.extend_from_slice(raymarch_inputs);
        let (raymarch, raymarch_layout) = pipeline("raymarch", &raymarch_entries);
        let (resolve, resolve_layout) = pipeline(
            "resolve_history",
            &[
                uniform(compute),
                depth(compute),
                sampled(2, compute),
                storage_image_layout(3),
                sampled(7, compute),
                sampled(8, compute),
                sampled(9, compute),
            ],
        );
        let dummy_geometry = gpu
            .create_texture(&wgpu::TextureDescriptor {
                label: Some("nara_volume_fallback_geometry"),
                size: wgpu::Extent3d {
                    width: 1,
                    height: 1,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba16Float,
                usage: wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            })
            .create_view(&Default::default());
        Self {
            label,
            history_slot: slots[0],
            geometry_slot: slots[1],
            raymarch_layout,
            resolve_layout,
            raymarch,
            resolve,
            composite: SurfacePipeline::with_blend(
                device,
                label,
                shader,
                &[uniform(fragment), depth(fragment), sampled(2, fragment)],
                Some(blend),
                None,
            ),
            uniform: uniform_buffer::<T>(gpu, label),
            dummy_geometry,
            bindings: VecDeque::new(),
            draw: None,
        }
    }

    pub(crate) fn uniform(&self) -> &wgpu::Buffer {
        &self.uniform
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
        uniform: impl FnOnce(bool) -> T,
    ) -> Result<(), WgpuRenderError> {
        let device = gpu.device();
        let raw = gpu.scratch_texture().ok_or(WgpuRenderError::InvalidTarget(
            "volume requires graph scratch",
        ))?;
        let raw_residency = gpu.scratch_residency();
        let descriptor = volume_descriptor(input.extent);
        let mut acquire = |slot| match gpu.acquire_persistent_texture(
            view.view.id,
            slot,
            descriptor,
            view.temporal.history_reset,
        ) {
            Ok(pair) => Ok(Some((
                pair.current.clone(),
                pair.prev.cloned(),
                pair.current_residency,
                pair.prev_residency,
                pair.history_valid,
            ))),
            Err(WgpuRenderError::TargetsBusy) => Ok(None),
            Err(error) => Err(error),
        };
        let color_pair = acquire(self.history_slot)?;
        let geometry_pair = if color_pair.is_some() {
            acquire(self.geometry_slot)?
        } else {
            None
        };
        let temporal_active = color_pair.is_some() && geometry_pair.is_some();
        let (
            current,
            previous,
            current_token,
            previous_token,
            geometry,
            prev_geometry,
            geometry_token,
            prev_geometry_token,
            history_valid,
        ) = match (color_pair, geometry_pair) {
            (
                Some((current, previous, current_token, previous_token, color_valid)),
                Some((geometry, prev_geometry, geometry_token, prev_geometry_token, geo_valid)),
            ) => (
                current,
                previous,
                Some(current_token),
                previous_token,
                geometry,
                prev_geometry,
                Some(geometry_token),
                prev_geometry_token,
                color_valid && geo_valid && !view.temporal.history_reset,
            ),
            _ => (
                raw.clone(),
                None,
                raw_residency.clone(),
                None,
                self.dummy_geometry.clone(),
                None,
                None,
                None,
                false,
            ),
        };
        let textures = [
            input.depth,
            input.source,
            raw,
            &current,
            previous.as_ref().unwrap_or(raw),
            &geometry,
            prev_geometry.as_ref().unwrap_or(&geometry),
            view.wind.noise,
        ];
        let residency = [
            view.opaque_depth_residency.clone(),
            view.shadow_cascades_residency.clone(),
            raw_residency,
            current_token,
            previous_token,
            geometry_token,
            prev_geometry_token,
            Some(view.wind.noise_residency.clone()),
        ];
        self.prune_bindings(true);
        let bindings = self
            .bindings
            .iter()
            .position(|entry| {
                entry.textures.iter().eq(textures)
                    && entry
                        .residency
                        .iter()
                        .zip(&residency)
                        .all(|(a, b)| match (a, b) {
                            (Some(a), Some(b)) => a.ptr_eq(b),
                            (None, None) => true,
                            _ => false,
                        })
            })
            .and_then(|index| self.bindings.remove(index))
            .unwrap_or_else(|| {
                let group = |layout: &wgpu::BindGroupLayout,
                             entries: &[wgpu::BindGroupEntry<'_>]| {
                    device.create_bind_group(&wgpu::BindGroupDescriptor {
                        label: Some(self.label),
                        layout,
                        entries,
                    })
                };
                let mut raymarch = vec![
                    uniform_entry::<T>(&self.uniform, 0),
                    texture_entry(1, input.depth),
                    texture_entry(3, raw),
                    texture_entry(4, input.source),
                    sampler_entry(5, input.sampler),
                    texture_entry(6, &geometry),
                    texture_entry(12, view.wind.noise),
                ];
                if let Some(weather) = input.weather {
                    raymarch.push(texture_entry(11, weather));
                }
                if let Some(sampler) = input.wind_sampler {
                    raymarch.push(sampler_entry(13, sampler));
                }
                VolumeBindings {
                    textures: textures.map(Clone::clone),
                    residency,
                    raymarch: group(&self.raymarch_layout, &raymarch),
                    resolve: if temporal_active {
                        Some(group(
                            &self.resolve_layout,
                            &[
                                uniform_entry::<T>(&self.uniform, 0),
                                texture_entry(1, input.depth),
                                texture_entry(2, raw),
                                texture_entry(3, &current),
                                texture_entry(7, &geometry),
                                texture_entry(8, textures[4]),
                                texture_entry(9, textures[6]),
                            ],
                        ))
                    } else {
                        None
                    },
                    composite: group(
                        &self.composite.bindings,
                        &[
                            uniform_entry::<T>(&self.uniform, 0),
                            texture_entry(1, input.depth),
                            texture_entry(2, &current),
                        ],
                    ),
                }
            });
        copy_uniform(gpu, self.label, &self.uniform, &uniform(history_valid))?;
        let dispatch = |gpu: &mut RenderFeature3dPrepare<'_, '_>,
                        pipeline: &wgpu::ComputePipeline,
                        group: &wgpu::BindGroup| {
            let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some(self.label),
                timestamp_writes: None,
            });
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, group, &[]);
            pass.dispatch_workgroups(
                input.extent.width.div_ceil(8),
                input.extent.height.div_ceil(8),
                1,
            );
        };
        dispatch(gpu, &self.raymarch, &bindings.raymarch);
        if let Some(resolve_group) = &bindings.resolve {
            dispatch(gpu, &self.resolve, resolve_group);
        }
        const MAX_BINDINGS: usize = 64;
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

#[cfg(test)]
mod celestial_radiance_tests {
    use super::*;

    #[test]
    fn sunset_hue_survives_a_weaker_white_directional_light() {
        let sunset = Vec3::new(8.0, 3.0, 1.0);
        let bounded = bounded_celestial_radiance(sunset, Vec3::splat(2.0));
        assert_eq!(bounded, Vec3::new(2.0, 0.75, 0.25));
        assert_eq!(bounded / bounded.x, sunset / sunset.x);
        assert_eq!(
            bounded_celestial_radiance(sunset, Vec3::splat(10.0)),
            sunset
        );
        assert_eq!(bounded_celestial_radiance(sunset, Vec3::ZERO), Vec3::ZERO);
        assert_eq!(
            bounded_celestial_radiance(Vec3::ZERO, Vec3::ONE),
            Vec3::ZERO
        );
    }
}

#[cfg(test)]
mod volume_view_tests {
    use super::*;
    use nara_render_3d::Projection3d;
    use nara_render_core::ViewportRect;

    #[test]
    fn previous_raster_clip_preserves_jitter_across_large_world_origins() {
        let viewport = ViewportRect::new(0, 0, 128, 128).unwrap();
        let current_origin = Vec3::new(67_108_864.0, 2_048.0, -67_108_864.0);
        let previous_origin = current_origin - Vec3::splat(8.0);
        let point = Vec3::new(2.0, -3.0, -32.0);
        let jitter = Vec3::new(0.003, -0.004, 0.0);
        for projection in [
            Projection3d::default(),
            Projection3d::Orthographic {
                viewport_height: 64.0,
                near: 0.1,
                far: 100.0,
            },
        ] {
            let stable = projection.projection_matrix(viewport).unwrap();
            let previous_raster = Mat4::from_translation(jitter) * stable;
            let rebased =
                rebase_previous_raster_clip(previous_raster, current_origin, previous_origin);
            let previous_point =
                point.as_dvec3() + current_origin.as_dvec3() - previous_origin.as_dvec3();
            let expected = previous_raster.as_dmat4() * previous_point.extend(1.0);
            let actual = rebased * point.extend(1.0);
            assert!(
                actual.abs_diff_eq(expected.as_vec4(), 1.0e-5),
                "{projection:?}: {actual:?} != {expected:?}"
            );
            let stable_clip = stable * previous_point.as_vec3().extend(1.0);
            assert!(
                (actual.truncate() / actual.w - stable_clip.truncate() / stable_clip.w)
                    .abs_diff_eq(jitter, 1.0e-6)
            );
        }
    }
}
