#[cfg(test)]
use nara_render_core::gpu::GpuAllocationId;
use nara_render_core::gpu::ResidencyBindGroupCache;

use bytemuck::{Pod, Zeroable};
use nara_core::{Color, Vec3};
use nara_render_3d::{
    ProjectedLightMask, RenderFeature3dCascades, RenderFeature3dLightCookies,
    RenderFeature3dPrepare, RenderFeature3dShadowCasterView, RenderFeature3dView,
};
use nara_render_core::gpu::{WgpuRenderError, bind_group};

use super::{
    finite,
    resources::{buffer_layout, sampler_entry, sampler_layout, texture_entry, texture_layout},
};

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
            texel_sizes: Vec3::from_array(csm.texel_sizes)
                .extend(csm.pcss[0])
                .to_array(),
            inverse_depth_spans: Vec3::from_array(csm.inverse_depth_spans)
                .extend(csm.pcss[1])
                .to_array(),
            depth_axis: csm.depth_axis.to_array(),
            filter: csm.filter.extend(csm.near_distance).to_array(),
        }
    }
}

// RenderFeature3dCascades borrows a live depth array even though packing only reads scalars.
#[cfg(not(target_family = "wasm"))]
#[test]
#[ignore = "requires a native WGPU adapter"]
fn cascade_uniform_preserves_pcss() {
    use nara_core::{LinearRgb, Mat4, Vec4};
    let gpu = nara_render_core::gpu::GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: if cfg!(target_os = "macos") {
                wgpu::Backends::METAL
            } else {
                wgpu::Backends::VULKAN
            },
            ..wgpu::InstanceDescriptor::new_without_display_handle_from_env()
        }),
        None,
    )
    .unwrap();
    let shadow_map = gpu
        .device()
        .create_texture(&wgpu::TextureDescriptor {
            label: Some("pcss_uniform_test"),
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
            texture_binding_view_dimension: None,
        })
        .create_view(&Default::default());
    let csm = RenderFeature3dCascades {
        shadow_map: &shadow_map,
        matrices: [Mat4::IDENTITY; 3],
        projections: [nara_render_3d::ShadowProjection {
            origin: Vec3::ZERO,
            relative: Mat4::IDENTITY,
        }; 3],
        light_direction: Vec3::NEG_Y,
        light_radiance: LinearRgb::WHITE,
        is_dominant: true,
        filter: Vec3::ZERO,
        near_distance: 0.0,
        pcss: [0.00465, 1.75],
        splits: Vec4::ZERO,
        texel_sizes: [0.01, 0.02, 0.04],
        inverse_depth_spans: [0.25, 0.125, 0.0625],
        origin: Vec3::splat(1_000_000.0),
        near_center_relative: Vec3::Z * 0.0005,
        depth_axis: Vec3::Z.extend(-1_000_000.0),
    };
    let uniform = CascadeUniform::relative_from(csm, csm.origin);
    assert_eq!(uniform.depth_axis[3], -0.0005);
    assert_eq!(uniform.texel_sizes[3], csm.pcss[0]);
    assert_eq!(uniform.inverse_depth_spans[3], csm.pcss[1]);
}

impl CascadeUniform {
    pub(crate) fn relative_from(csm: RenderFeature3dCascades<'_>, origin: Vec3) -> Self {
        let mut uniform = Self::from(csm);
        uniform.matrices = csm
            .matrices_relative_to(origin)
            .map(|m| m.to_cols_array_2d());
        uniform.depth_axis = csm.depth_axis_relative_to(origin).to_array();
        uniform
    }
}

/// Derive both ray anchors before any translation to absolute coordinates.
pub(super) fn relative_fog(
    view: &RenderFeature3dView<'_>,
    inverse: Option<nara_core::Mat4>,
) -> ([f32; 4], [[f32; 4]; 5]) {
    let settings: nara_render_3d::view_fog::ViewFog = bytemuck::cast(view.fog_uniform);
    let mut fog = settings.relative_to(view.raster_origin());
    let mut eye = [0.0, 0.0, 0.0, view.eye.w];
    if let Some(inverse) = inverse {
        let near = inverse.project_point3(Vec3::Z);
        if near.is_finite() {
            fog.set_near_center(near);
        }
        let homogeneous = inverse.z_axis;
        if view.eye.w != 0.0 && homogeneous.w != 0.0 {
            let relative = homogeneous / homogeneous.w;
            if relative.is_finite() {
                eye = relative.to_array();
            }
        }
    }
    (eye, bytemuck::cast(fog))
}

impl ViewUniform {
    pub(crate) fn new(
        view: &RenderFeature3dView<'_>,
        projection: nara_core::Mat4,
        light_mask: Option<ProjectedLightMask>,
    ) -> Self {
        let lighting = view.lighting;
        let (eye, fog) = relative_fog(view, view.raster_relative_world_to_clip.try_inverse());
        let (csm, caster_direction, caster_radiance) = view.shadow_cascades.map_or(
            (
                CascadeUniform::zeroed(),
                (-lighting.sun_direction).extend(0.0).to_array(),
                [0.0; 4],
            ),
            |csm| {
                (
                    CascadeUniform::relative_from(csm, view.raster_origin()),
                    (-csm.light_direction)
                        .extend(if csm.is_dominant { 2.0 } else { 1.0 })
                        .to_array(),
                    csm.light_radiance.to_vec3().extend(0.0).to_array(),
                )
            },
        );
        Self {
            view_proj: projection.to_cols_array_2d(),
            eye,
            forward: view.forward.extend(0.0).to_array(),
            sun_direction: (-lighting.sun_direction).extend(0.0).to_array(),
            sun_radiance: lighting.sun_radiance.to_vec3().extend(0.0).to_array(),
            ambient: lighting.ambient_color.to_vec3().extend(0.0).to_array(),
            sky_horizon: lighting.sky_horizon.to_vec3().extend(0.0).to_array(),
            sky_zenith: lighting.sky_zenith.to_vec3().extend(0.0).to_array(),
            fog,
            csm,
            caster_direction,
            caster_radiance,
            cloud_shadow_bounds: light_mask.map_or([0.0; 4], |mask| {
                mask.relative_to(view.raster_origin()).uniform()
            }),
            // PBR light data stores light travel, while WorldView stores directions toward lights.
            cloud_shadow_direction: light_mask.map_or([0.0; 4], |projection| {
                (-projection.light_direction).extend(0.0).to_array()
            }),
        }
    }
}

pub(crate) fn shadow_view<'a, const LOCAL: bool>(
    cascade: &RenderFeature3dShadowCasterView<'a, LOCAL>,
) -> RenderFeature3dView<'a> {
    let mut view = cascade.camera.clone();
    view.raster_relative_world_to_clip = cascade.clip_from_origin(view.raster_origin());
    view.viewport.physical_width = cascade.resolution;
    view.viewport.physical_height = cascade.resolution;
    view
}

type LightingKey = ([wgpu::TextureView; 4], Option<CookieBindingKey>);
#[derive(Clone, Hash, PartialEq, Eq)]
struct CookieBindingKey {
    atlas: wgpu::TextureView,
    view: BufferBindingKey,
    lights: BufferBindingKey,
}

#[derive(Clone, Hash, PartialEq, Eq)]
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

pub(crate) struct WorldLighting {
    pub(crate) layout: wgpu::BindGroupLayout,
    comparison: wgpu::Sampler,
    linear_clamp: wgpu::Sampler,
    fallback: Option<wgpu::TextureView>,
    screen_fallbacks: Option<nara_render_3d::ScreenLightingFallbacks>,
    bindings: ResidencyBindGroupCache<LightingKey>,
    directional_cookies: bool,
    used: bool,
}

impl WorldLighting {
    pub(crate) fn new(device: &wgpu::Device) -> Self {
        Self::create(device, false)
    }

    pub(crate) fn with_directional_cookies(device: &wgpu::Device) -> Self {
        Self::create(device, true)
    }

    pub(crate) fn layout_entries(directional_cookies: bool) -> Vec<wgpu::BindGroupLayoutEntry> {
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
                14,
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
            nara_render_3d::contact_shadow_layout(25),
        ];
        if directional_cookies {
            entries.extend([
                texture_layout(
                    5,
                    fragment,
                    wgpu::TextureSampleType::Float { filterable: true },
                    wgpu::TextureViewDimension::D2Array,
                ),
                buffer_layout(6, fragment, wgpu::BufferBindingType::Uniform),
                buffer_layout(
                    7,
                    fragment,
                    wgpu::BufferBindingType::Storage { read_only: true },
                ),
            ]);
        }
        entries
    }

    fn create(device: &wgpu::Device, directional_cookies: bool) -> Self {
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_world_lighting"),
            entries: &Self::layout_entries(directional_cookies),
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
        Self {
            layout,
            comparison,
            linear_clamp,
            fallback: None,
            screen_fallbacks: None,
            // Pooled light inputs and retained views rotate independently.
            bindings: ResidencyBindGroupCache::rotating(16),
            directional_cookies,
            used: false,
        }
    }

    pub(crate) fn finish_frame(&mut self) {
        if std::mem::take(&mut self.used) {
            self.bindings.begin_frame();
        } else {
            self.bindings.clear();
        }
    }

    #[cfg(test)]
    pub(crate) fn binds_allocation(&self, id: GpuAllocationId) -> bool {
        self.bindings.binds(id)
    }

    pub(crate) fn prepare(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        view: &RenderFeature3dView<'_>,
        board: &nara_render_3d::ViewBlackboard<'_, '_>,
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

        let shadow = if let Some(csm) = view.shadow_cascades {
            csm.shadow_map
        } else {
            if self.fallback.is_none() {
                let allocation = gpu.uploads().create_texture(
                    &wgpu::TextureDescriptor {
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
                        texture_binding_view_dimension: None,
                    },
                    None,
                )?;
                self.fallback = Some(allocation.get(gpu.epoch)?.create_view(&Default::default()));
            }
            self.fallback.as_ref().expect("empty cascades initialized")
        };
        let fallback = self
            .screen_fallbacks
            .get_or_insert_with(|| nara_render_3d::ScreenLightingFallbacks::for_pass(gpu));
        let ao = view
            .screen_indirect_ao
            .unwrap_or(&fallback.indirect)
            .clone();
        let contact_shadows = view
            .contact_shadows
            .unwrap_or(&fallback.contact_shadows)
            .clone();
        let (cloud_shadow, cloud_token) = match board.optional_read(crate::CLOUD_LIGHT_MASK)? {
            Some((tex, token)) => (tex.clone(), Some(token)),
            None => (gpu.white_image()?, None),
        };
        let residency = [
            view.shadow_cascades_residency,
            view.screen_indirect_ao_residency,
            view.contact_shadows_residency,
            cloud_token,
            cookies.map(|cookie| cookie.atlas_residency),
            cookies.map(|cookie| cookie.buffer_residency),
        ];
        let group = self.bindings.optional(
            (
                [
                    shadow.clone(),
                    ao.clone(),
                    contact_shadows.clone(),
                    cloud_shadow.clone(),
                ],
                cookie_key,
            ),
            residency,
            || {
                let mut entries = vec![
                    texture_entry(0, shadow),
                    sampler_entry(1, &self.comparison),
                    texture_entry(14, &ao),
                    texture_entry(3, &cloud_shadow),
                    sampler_entry(4, &self.linear_clamp),
                    texture_entry(25, &contact_shadows),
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
                bind_group(gpu.device(), "nara_world_lighting", &self.layout, &entries)
            },
        );
        self.used = true;
        Ok(group)
    }
}

pub(crate) fn rgb(color: Color) -> Vec3 {
    Vec3::new(color.r, color.g, color.b)
        .map(|value| finite(value, 0.0).clamp(0.0, nara_core::MAX_HALF_FLOAT))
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
