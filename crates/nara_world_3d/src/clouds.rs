use std::{collections::HashMap, sync::Weak};

use crate::shader::builtin::{CLOUDS_3D, CLOUDS_NOISE_3D};
use bytemuck::{Pod, Zeroable};
use nara_core::{Vec2, Vec3};
use nara_ecs::{Component, EntityRef, QueryState, World, bevy_ecs::world::WorldId};
use nara_render_3d::{
    CLOUD_SHADOW_LABEL, CloudShadowProjection, DirectionalLight, RenderFeature3d,
    RenderFeature3dPrepare, RenderFeature3dView, WorldWind3dView,
};
use nara_render_core::{
    Extent2d, ExtractedView, RenderFramePacket, RenderViewId, ViewMapping,
    gpu::{PooledTextureDescriptor, WgpuRenderError},
};
use nara_render_data::{DayNightSample, RenderLayers};
use nara_scene::spatial::{GlobalTransform3d, InheritedVisibility, WorldOriginOffset3d};

use crate::gpu::{
    ComponentQuery, GpuInitialization, VolumeAtmospheres, VolumeInputs, VolumePass, VolumeView,
    VolumeWind, bounded_celestial_radiance, compute_pipeline, copy_uniform, repeat_linear_sampler,
    rgb, sampler_entry, sampler_layout, shader_module, texture_entry, texture_layout,
    uniform_entry, virtual_elapsed, volume_extent, volume_texture,
};

/// A world-wide cloud layer. The enabled layer with the lowest entity index is used.
pub use nara_render_data::VolumetricClouds3d;

/// Wind policy for the cloud layer on this entity. By default the global flow adds to the
/// layer's authored drift and supplies gusts to both the visible clouds and their shadows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Component)]
#[require(VolumetricClouds3d)]
pub struct CloudWind3d {
    pub use_world_wind: bool,
}

impl Default for CloudWind3d {
    fn default() -> Self {
        Self {
            use_world_wind: true,
        }
    }
}

#[derive(Clone, Copy)]
struct CloudLayer {
    settings: VolumetricClouds3d,
    use_world_wind: bool,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct CloudUniform {
    view: VolumeView,
    sun_direction: [f32; 4],
    sun_radiance: [f32; 4],
    moon_direction: [f32; 4],
    moon_radiance: [f32; 4],
    ambient: [f32; 4],
    wind: VolumeWind,
    layer: [f32; 4],
    noise: [f32; 4],
    weather: [f32; 4],
    shape: [f32; 4],
    shadow: [f32; 4],
    steps: [u32; 4],
}

const CLOUD_LABEL: &str = "nara_volumetric_clouds";
const NOISE_LABEL: &str = "nara_clouds_noise";
const NOISE_SIZE: u32 = 64;
const WEATHER_SIZE: u32 = NOISE_SIZE * 2;
const SHADOW_SIZE: u32 = 256;
const SHADOW_EXTENT: Extent2d = Extent2d {
    width: SHADOW_SIZE,
    height: SHADOW_SIZE,
};

impl CloudUniform {
    fn new(
        layer: CloudLayer,
        elapsed: f64,
        view: &RenderFeature3dView<'_>,
        atmosphere: Option<&DayNightSample>,
    ) -> Self {
        let clouds = layer.settings;
        let origin = VolumeView::origin(view);
        let altitude = view.temporal.world_position_f64(origin).y as f32;
        let lighting = view.lighting;
        let sky_irradiance =
            lighting.ambient_color * 0.45 + lighting.sky_zenith.lerp(lighting.sky_horizon, 0.20);
        let direction = -lighting.sun_direction;
        let (sun_direction, sun_radiance, moon_direction, moon_radiance) = atmosphere.map_or(
            (direction, lighting.sun_radiance, Vec3::ZERO, Vec3::ZERO),
            |sky| {
                let mut sun = rgb(sky.sun_color) * sky.sun_intensity;
                let mut moon = rgb(sky.moon_color) * sky.moon_intensity;
                if lighting.sun_radiance.max_element() > 0.0 {
                    // Respect the active light's radiance up to the sky's local illumination.
                    if direction.dot(sky.sun_direction) >= direction.dot(sky.moon_direction) {
                        sun = bounded_celestial_radiance(sun, lighting.sun_radiance);
                    } else {
                        moon = bounded_celestial_radiance(moon, lighting.sun_radiance);
                    }
                }
                (sky.sun_direction, sun, sky.moon_direction, moon)
            },
        );
        let tangent = |height: f32| (height * (2.0 * clouds.planet_radius + height)).sqrt();
        let top = (clouds.base_altitude + clouds.layer_thickness).max(0.0);
        let distance = (1.25 * (tangent(altitude.max(0.0)) + tangent(top))).max(20_000.0);
        // A small isotropic term approximates light scattered back into the layer.
        let ambient = sky_irradiance + 0.05 * (sun_radiance + moon_radiance);
        let phase = |frequency| {
            VolumeView::advected_phase(
                view,
                (clouds.wind_velocity, elapsed),
                layer.use_world_wind,
                f64::from(frequency),
                1.0,
            )
        };
        let noise = phase(clouds.cloud_scale);
        let weather = phase(clouds.weather_scale);
        let mut shadow = [0.0; 4];
        if let Some(projection) = view.cloud_shadow {
            let corner = projection.origin_xz - Vec2::new(origin.x, origin.z);
            shadow = [corner.x, corner.y, projection.inv_extent.recip(), 0.0];
        }
        Self {
            view: VolumeView::new(
                view,
                volume_extent(view.view, clouds.resolution_scale),
                distance,
                clouds.temporal_blend,
            ),
            sun_direction: sun_direction.extend(0.0).to_array(),
            sun_radiance: sun_radiance.extend(0.0).to_array(),
            moon_direction: moon_direction.extend(0.0).to_array(),
            moon_radiance: moon_radiance.extend(0.0).to_array(),
            ambient: (rgb(clouds.ambient_tint) * ambient).extend(0.0).to_array(),
            wind: if layer.use_world_wind {
                VolumeWind::new(view)
            } else {
                VolumeWind::CALM
            },
            layer: [
                clouds.base_altitude,
                clouds.layer_thickness,
                clouds.coverage,
                clouds.density,
            ],
            noise: [noise.x, noise.y, clouds.cloud_scale, clouds.detail_erosion],
            weather: [
                weather.x,
                weather.y,
                clouds.weather_scale,
                clouds.weather_contrast,
            ],
            shape: [
                clouds.planet_radius,
                clouds.anvil_bias,
                clouds.forward_scattering,
                clouds.silver_lining,
            ],
            shadow,
            steps: [clouds.ray_steps, clouds.light_steps, altitude.to_bits(), 0],
        }
    }
}

struct ShadowBindings {
    image: wgpu::TextureView,
    residency: Weak<()>,
    wind_noise: wgpu::TextureView,
    wind_residency: Weak<()>,
    group: wgpu::BindGroup,
}

struct CloudGpu {
    pass: VolumePass,
    noise: wgpu::TextureView,
    weather: wgpu::TextureView,
    sampler: wgpu::Sampler,
    generate: wgpu::ComputePipeline,
    noise_bindings: wgpu::BindGroup,
    initialization: GpuInitialization,
    shadow: wgpu::ComputePipeline,
    shadow_bindings: Vec<ShadowBindings>,
}

impl CloudGpu {
    fn new(gpu: &mut RenderFeature3dPrepare<'_, '_>) -> Self {
        let device = gpu.device();
        let noise = gpu
            .create_texture(&wgpu::TextureDescriptor {
                label: Some(NOISE_LABEL),
                size: wgpu::Extent3d {
                    width: NOISE_SIZE,
                    height: NOISE_SIZE,
                    depth_or_array_layers: NOISE_SIZE,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D3,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            })
            .create_view(&Default::default());
        let weather = gpu
            .create_texture(&wgpu::TextureDescriptor {
                label: Some("nara_cloud_weather"),
                size: wgpu::Extent3d {
                    width: WEATHER_SIZE,
                    height: WEATHER_SIZE,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            })
            .create_view(&Default::default());
        let shader = shader_module(device, NOISE_LABEL, CLOUDS_NOISE_3D);
        let generate = compute_pipeline(device, &shader, None, "generate_noise");
        let noise_bindings = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some(NOISE_LABEL),
            layout: &generate.get_bind_group_layout(0),
            entries: &[texture_entry(0, &noise), texture_entry(1, &weather)],
        });
        let sampler = repeat_linear_sampler(device, NOISE_LABEL);
        let compute = wgpu::ShaderStages::COMPUTE;
        let shader = shader_module(device, CLOUD_LABEL, CLOUDS_3D);
        let shadow = compute_pipeline(device, &shader, None, "project_shadow");
        let pass = VolumePass::new::<CloudUniform>(
            gpu,
            CLOUD_LABEL,
            shader,
            wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING,
            [
                "nara.world3d.clouds.history",
                "nara.world3d.clouds.geometry",
            ],
            &[
                texture_layout(
                    4,
                    compute,
                    wgpu::TextureSampleType::Float { filterable: true },
                    wgpu::TextureViewDimension::D3,
                ),
                sampler_layout(5, compute, wgpu::SamplerBindingType::Filtering),
                texture_layout(
                    11,
                    compute,
                    wgpu::TextureSampleType::Float { filterable: true },
                    wgpu::TextureViewDimension::D2,
                ),
            ],
        );
        Self {
            pass,
            noise,
            weather,
            sampler,
            generate,
            noise_bindings,
            initialization: GpuInitialization::default(),
            shadow,
            shadow_bindings: Vec::new(),
        }
    }

    fn generate_noise(&self, gpu: &mut RenderFeature3dPrepare<'_, '_>) {
        self.initialization.run(gpu, |gpu| {
            let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some(NOISE_LABEL),
                timestamp_writes: None,
            });
            pass.set_pipeline(&self.generate);
            pass.set_bind_group(0, &self.noise_bindings, &[]);
            let groups = NOISE_SIZE.div_ceil(4);
            pass.dispatch_workgroups(groups, groups, groups);
        });
    }

    fn project_shadow(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        image: &wgpu::TextureView,
        residency: Weak<()>,
        wind: &WorldWind3dView<'_>,
        uniform: &CloudUniform,
    ) -> Result<(), WgpuRenderError> {
        self.generate_noise(gpu);
        self.shadow_bindings.retain(|entry| {
            entry.residency.strong_count() > 0 && entry.wind_residency.strong_count() > 0
        });
        let cached = self.shadow_bindings.iter().position(|entry| {
            entry.image == *image
                && entry.residency.ptr_eq(&residency)
                && entry.wind_noise == *wind.noise
                && entry.wind_residency.ptr_eq(&wind.noise_residency)
        });
        let bindings = if let Some(index) = cached {
            self.shadow_bindings.remove(index)
        } else {
            let group = gpu.device().create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some(CLOUD_SHADOW_LABEL),
                layout: &self.shadow.get_bind_group_layout(0),
                entries: &[
                    uniform_entry::<CloudUniform>(self.pass.uniform(), 0),
                    texture_entry(4, &self.noise),
                    sampler_entry(5, &self.sampler),
                    texture_entry(10, image),
                    texture_entry(11, &self.weather),
                    texture_entry(12, wind.noise),
                ],
            });
            ShadowBindings {
                image: image.clone(),
                residency,
                wind_noise: wind.noise.clone(),
                wind_residency: wind.noise_residency.clone(),
                group,
            }
        };
        copy_uniform(gpu, CLOUD_SHADOW_LABEL, self.pass.uniform(), uniform)?;
        let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some(CLOUD_SHADOW_LABEL),
            timestamp_writes: None,
        });
        pass.set_pipeline(&self.shadow);
        pass.set_bind_group(0, &bindings.group, &[]);
        pass.dispatch_workgroups(SHADOW_SIZE.div_ceil(8), SHADOW_SIZE.div_ceil(8), 1);
        if self.shadow_bindings.len() == 8 {
            self.shadow_bindings.remove(0);
        }
        self.shadow_bindings.push(bindings);
        Ok(())
    }
}

type DirectionalQuery = (
    EntityRef<'static>,
    &'static DirectionalLight,
    &'static GlobalTransform3d,
);

/// Captures the cloud shadow producer before the graph plans its shared texture receivers.
#[derive(Default)]
struct CloudShadowLights {
    query: Option<(WorldId, QueryState<DirectionalQuery>)>,
    directions: HashMap<RenderViewId, Vec3>,
}

impl CloudShadowLights {
    fn capture(&mut self, world: &World, frame: &RenderFramePacket, enabled: bool) {
        self.directions.clear();
        if !enabled {
            return;
        }
        match &mut self.query {
            Some((id, query)) if *id == world.id() => query.update_archetypes(world),
            slot => *slot = QueryState::try_new(world).map(|query| (world.id(), query)),
        }
        let Some((_, query)) = &self.query else {
            return;
        };
        for view in frame
            .views()
            .iter()
            .filter(|view| view.mapping_3d().is_some())
        {
            let mask = world
                .get::<RenderLayers>(view.camera_entity)
                .copied()
                .unwrap_or_default();
            let direction = query
                .iter_manual(world)
                .filter_map(|(entity, light, transform)| {
                    if entity
                        .get::<InheritedVisibility>()
                        .is_some_and(|visibility| !visibility.get())
                        || !mask
                            .intersects(entity.get::<RenderLayers>().copied().unwrap_or_default())
                        || !light.intensity.is_finite()
                        || light.intensity <= 0.0
                    {
                        return None;
                    }
                    let radiance = Vec3::new(light.color.r, light.color.g, light.color.b)
                        .max(Vec3::ZERO)
                        * light.intensity;
                    if !radiance.is_finite() || radiance.max_element() <= 0.0 {
                        return None;
                    }
                    let direction = transform
                        .affine()
                        .transform_vector3(Vec3::NEG_Z)
                        .try_normalize()?;
                    // Match CSM selection. If no light requests CSM, project the dominant light.
                    Some(((!light.shadows_enabled, entity.id().to_bits()), direction))
                })
                .min_by_key(|(key, _)| *key);
            if let Some((_, direction)) = direction {
                self.directions.insert(view.id, direction);
            }
        }
    }
}

/// Raymarches and composites [`VolumetricClouds3d`] after transparent draws.
#[derive(Default)]
pub struct VolumetricCloudsFeature3d {
    query: ComponentQuery<VolumetricClouds3d>,
    config: Option<CloudLayer>,
    atmospheres: VolumeAtmospheres,
    shadow_lights: CloudShadowLights,
    origin: WorldOriginOffset3d,
    elapsed: f64,
    gpu: Option<CloudGpu>,
}

impl RenderFeature3d for VolumetricCloudsFeature3d {
    fn is_active_for_view(&self, _: &ExtractedView) -> bool {
        self.config.is_some()
    }

    fn scratch_texture(
        &self,
        view: &ExtractedView,
    ) -> Option<nara_render_core::gpu::PooledTextureDescriptor> {
        self.config
            .map(|config| volume_texture(view, config.settings.resolution_scale))
    }

    fn shared_texture_outputs(
        &self,
        _: &ExtractedView,
    ) -> Vec<(&'static str, PooledTextureDescriptor)> {
        if self
            .config
            .is_some_and(|clouds| clouds.settings.shadow_strength > 0.0)
        {
            vec![(
                CLOUD_SHADOW_LABEL,
                PooledTextureDescriptor {
                    usage: wgpu::TextureUsages::STORAGE_BINDING
                        | wgpu::TextureUsages::TEXTURE_BINDING,
                    ..PooledTextureDescriptor::target(
                        SHADOW_EXTENT,
                        wgpu::TextureFormat::Rgba16Float,
                    )
                },
            )]
        } else {
            Vec::new()
        }
    }

    fn cloud_shadow_projection(&self, view: &ExtractedView) -> Option<CloudShadowProjection> {
        let clouds = self.config?.settings;
        if clouds.shadow_strength == 0.0 {
            return None;
        }
        let ViewMapping::ThreeD(mapping) = view.mapping else {
            return None;
        };
        let eye = mapping.clip_to_world_matrix().z_axis;
        let position = mapping.camera_world_position().or_else(|| {
            if eye.w != 0.0 {
                Some(eye.truncate() / eye.w)
            } else {
                mapping.ray(Vec2::ZERO).map(|ray| ray.origin())
            }
        })?;
        let [x, _, z] = self.origin.local_to_world_f64(position);
        let [offset_x, _, offset_z] = self.origin.accumulated_offset;
        let texel = f64::from(clouds.shadow_extent) / f64::from(SHADOW_SIZE);
        let corner = |coordinate: f64, offset| {
            ((coordinate / texel).round() * texel - offset - f64::from(clouds.shadow_extent) * 0.5)
                as f32
        };
        let origin_xz = Vec2::new(corner(x, offset_x), corner(z, offset_z));
        Some(CloudShadowProjection {
            origin_xz,
            inv_extent: clouds.shadow_extent.recip(),
            strength: clouds.shadow_strength,
            // CloudShadowProjection and stock PBR lights both encode direction of travel.
            light_direction: self
                .shadow_lights
                .directions
                .get(&view.id)
                .copied()
                .unwrap_or(Vec3::ZERO),
        })
    }

    fn prepare_shared_textures(
        &mut self,
        view: &RenderFeature3dView<'_>,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        if let (Some(clouds), Some((image, residency))) =
            (self.config, gpu.shared_texture(CLOUD_SHADOW_LABEL))
        {
            let mut uniform = CloudUniform::new(clouds, self.elapsed, view, None);
            if let Some(projection) = view.cloud_shadow {
                // The raymarch travels from the receiver toward the selected emitter.
                uniform.sun_direction = (-projection.light_direction).extend(0.0).to_array();
            }
            let state = self.gpu.get_or_insert_with(|| CloudGpu::new(gpu));
            state.project_shadow(gpu, image, residency, &view.wind, &uniform)?;
        }
        Ok(())
    }

    fn needs_opaque_depth(&self) -> bool {
        true
    }

    fn extract(&mut self, world: &World, frame: &RenderFramePacket) {
        self.origin = world
            .get_resource::<WorldOriginOffset3d>()
            .copied()
            .unwrap_or_default();
        self.config = self
            .query
            .first_enabled(world, |clouds| clouds.enabled)
            .map(|(entity, settings)| CloudLayer {
                settings: settings.sanitized(),
                use_world_wind: world
                    .get::<CloudWind3d>(entity)
                    .is_none_or(|wind| wind.use_world_wind),
            })
            .filter(|clouds| clouds.settings.coverage > 0.0 && clouds.settings.density > 0.0);
        self.atmospheres
            .capture(world, frame, self.config.is_some());
        self.shadow_lights.capture(
            world,
            frame,
            self.config
                .is_some_and(|clouds| clouds.settings.shadow_strength > 0.0),
        );
        if self.config.is_some() {
            self.elapsed = virtual_elapsed(world, frame);
        }
        if let Some(state) = &mut self.gpu {
            state.pass.prune_bindings(self.config.is_some());
            if self
                .config
                .is_none_or(|clouds| clouds.settings.shadow_strength == 0.0)
            {
                state.shadow_bindings.clear();
            }
        }
    }

    fn prepare(
        &mut self,
        view: &RenderFeature3dView<'_>,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        if let Some(state) = &mut self.gpu {
            state.pass.clear_draw();
        }
        let (Some(clouds), Some(depth)) = (self.config, view.opaque_depth) else {
            return Ok(());
        };
        let extent = volume_extent(view.view, clouds.settings.resolution_scale);
        let mut uniform = CloudUniform::new(clouds, self.elapsed, view, self.atmospheres.get(view));
        let state = self.gpu.get_or_insert_with(|| CloudGpu::new(gpu));
        state.generate_noise(gpu);
        state.pass.prepare(
            view,
            gpu,
            VolumeInputs {
                extent,
                depth,
                source: &state.noise,
                sampler: &state.sampler,
                weather: Some(&state.weather),
                wind_sampler: None,
            },
            |valid| {
                uniform.view = uniform.view.with_history(valid);
                uniform
            },
        )
    }

    fn record(
        &mut self,
        _: &RenderFeature3dView<'_>,
        pass: &mut wgpu::RenderPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        if let Some(state) = &self.gpu {
            state.pass.record(pass);
        }
        Ok(())
    }

    fn clear_caches(&mut self) {
        self.gpu = None;
    }
}
