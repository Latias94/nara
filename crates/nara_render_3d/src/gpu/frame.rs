use std::{collections::HashMap, mem::size_of, num::NonZeroU64, ops::Range, sync::Weak};

use bytemuck::{Pod, Zeroable};
use nara_asset::image::{AddressMode, SamplerDescriptor};
use nara_core::{Aabb3d, Affine3A, Mat4, Vec3, Vec4};
use nara_ecs::bevy_ecs::world::WorldId;
use nara_render_core::{
    RenderViewId,
    gpu::{RenderPassContext, WgpuRenderError},
};
use nara_scene::spatial::Frustum;

use super::{
    batch::ViewDraws,
    clusters::{ClusterGrid, ClusterLists},
    fog::froxel_lut_entry,
    ibl::{IblBindings, IblCache},
    instances::{DrawData, InstanceTable},
    lighting::{LightData, ViewLights},
    lightmap::LightmapCache,
    local_shadows::{AtlasLayout, LocalShadows, MAX_TILES, TileData},
    material::{ImageBindings, SurfaceData},
    pipeline::Pipelines,
    reflections::{Probe, ProbeBinding},
    scene::{Background, Scene},
    shadows::{self, CASCADE_COUNT, ShadowProjection},
};

#[path = "probe_capture.rs"]
pub(super) mod probe_capture;

#[derive(Default)]
pub(super) struct InstanceBuffer {
    resident: Option<(WorldId, wgpu::Buffer)>,
    empty: Option<wgpu::Buffer>,
}

impl InstanceBuffer {
    pub(super) fn release_resident(&mut self) -> bool {
        self.resident.take().is_some()
    }

    pub(super) fn upload(
        &mut self,
        context: &mut RenderPassContext<'_>,
        table: &mut InstanceTable,
    ) -> Result<&wgpu::Buffer, WgpuRenderError> {
        const LABEL: &str = "3D draw buffer";
        const STRIDE: u64 = size_of::<DrawData>() as u64;
        let world = table
            .world()
            .ok_or(WgpuRenderError::InvalidTarget("missing 3D instance table"))?;
        let limits = context.device.limits();
        let max_slots = limits
            .max_buffer_size
            .min(limits.max_storage_buffer_binding_size)
            / STRIDE;
        let required = table.data.len().max(1) as u64;
        if required > max_slots {
            return Err(WgpuRenderError::Capacity(LABEL));
        }
        let mut create = |slots| {
            context.create_buffer(&wgpu::BufferDescriptor {
                label: Some(LABEL),
                size: slots * STRIDE,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        };
        if table.data.is_empty() {
            self.resident = None;
            return Ok(self.empty.get_or_insert_with(|| create(1)));
        }
        let replace = self
            .resident
            .as_ref()
            .is_none_or(|(resident_world, buffer)| {
                *resident_world != world || buffer.size() / STRIDE < required
            });
        if replace {
            let capacity = required.max(64).next_power_of_two().min(max_slots);
            self.resident = Some((world, create(capacity)));
        }
        let (_, buffer) = self.resident.as_ref().expect("resident draw buffer");
        if replace {
            let bytes = bytemuck::cast_slice(&table.data);
            if !bytes.is_empty() {
                context.write_buffer(buffer, 0, bytes);
                context.record_draw_data_upload(bytes.len(), table.data.len());
            }
        } else {
            let mut slots = table.dirty.iter().copied().peekable();
            let mut uploaded = 0;
            while let Some(start) = slots.next() {
                let mut end = start + 1;
                while let Some(slot) = slots.next_if(|&slot| slot <= end + 2) {
                    end = slot + 1;
                }
                let bytes = bytemuck::cast_slice(&table.data[start..end]);
                context.write_buffer(buffer, start as u64 * STRIDE, bytes);
                uploaded += bytes.len();
            }
            context.record_draw_data_upload(uploaded, table.dirty.len());
        }
        table.dirty.clear();
        Ok(buffer)
    }

    #[cfg(test)]
    pub(super) fn resident_size(&self) -> u64 {
        self.resident
            .as_ref()
            .map_or(0, |(_, buffer)| buffer.size())
    }
}

#[derive(Default)]
pub(super) struct GeometryBindings {
    draws: Option<wgpu::Buffer>,
    entries: Vec<GeometryBinding>,
    frame: u64,
}

struct GeometryBinding {
    buffer: wgpu::Buffer,
    residency: Weak<()>,
    wind_residency: Weak<()>,
    ranges: [Binding; 4],
    group: wgpu::BindGroup,
    used: u64,
}

impl GeometryBindings {
    pub(super) fn begin_frame(&mut self, frame: u64) {
        self.frame = frame;
        self.prune();
    }

    fn prune(&mut self) {
        self.entries.retain(|entry| {
            self.frame.saturating_sub(entry.used) <= 3
                && entry.residency.strong_count() != 0
                && entry.wind_residency.strong_count() != 0
        });
    }

    fn get(
        &mut self,
        context: &mut RenderPassContext<'_>,
        layout: &wgpu::BindGroupLayout,
        draws: &wgpu::Buffer,
        (buffer, residency): (&wgpu::Buffer, Weak<()>),
        ranges: [Binding; 4],
        wind: &crate::WorldWind3dView<'_>,
    ) -> wgpu::BindGroup {
        if self.draws.as_ref() != Some(draws) {
            self.entries.clear();
            self.draws = Some(draws.clone());
        } else {
            self.prune();
        }
        // A pooled buffer can alternate between render targets with different layouts.
        if let Some(entry) = self.entries.iter_mut().find(|entry| {
            entry.buffer == *buffer
                && entry.ranges == ranges
                && entry.wind_residency.ptr_eq(&wind.noise_residency)
        }) {
            entry.used = self.frame;
            return entry.group.clone();
        }
        let [joints, instances, surfaces, morph] = ranges;
        let wind_sampler = context.image_sampler(SamplerDescriptor {
            address_mode_u: AddressMode::Repeat,
            address_mode_v: AddressMode::Repeat,
            ..SamplerDescriptor::LINEAR_CLAMP
        });
        let group = context
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("nara_3d_geometry"),
                layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: draws.as_entire_binding(),
                    },
                    joints.entry(1, buffer),
                    instances.entry(2, buffer),
                    surfaces.entry(3, buffer),
                    morph.entry(4, buffer),
                    wgpu::BindGroupEntry {
                        binding: 5,
                        resource: wgpu::BindingResource::TextureView(wind.noise),
                    },
                    wgpu::BindGroupEntry {
                        binding: 6,
                        resource: wgpu::BindingResource::Sampler(&wind_sampler),
                    },
                ],
            });
        context.record_geometry_bind_group_creation();
        if residency.strong_count() != 0 && wind.noise_residency.strong_count() != 0 {
            self.entries.push(GeometryBinding {
                buffer: buffer.clone(),
                residency,
                wind_residency: wind.noise_residency.clone(),
                ranges,
                group: group.clone(),
                used: self.frame,
            });
        }
        group
    }
}

pub(super) struct FrameData {
    buffer: wgpu::Buffer,
    views: HashMap<RenderViewId, ViewBindings>,
    shadow_views: Vec<ShadowCamera>,
    pub(super) geometry: wgpu::BindGroup,
}

struct ViewBindings {
    main: Binding,
    surface: Binding,
    shadow_camera: Option<wgpu::BindGroup>,
    atmosphere: Option<Binding>,
    cluster_words: Binding,
    first_cascade: Option<usize>,
    lighting: LightBindings,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct SurfaceView {
    world_to_view_normal: [[f32; 4]; 3],
    fog_range: [f32; 4],
    viewport: [f32; 4],
}

pub(super) const SURFACE_VIEW_BINDING: u32 = 22;

#[derive(Clone)]
struct LightBindings {
    data: Binding,
    tiles: Binding,
    atlas: Option<(AtlasLayout, Range<usize>)>,
}

pub(super) const SHADOW_UNIFORM_SIZE: u64 = size_of::<[[f32; 4]; 6]>() as u64;

pub(super) struct ShadowCamera {
    pub(super) frustum: Frustum,
    origin: Vec3,
    pub(super) offset: u32,
    pub(super) world_to_clip: Mat4,
}

impl ShadowCamera {
    fn append(
        bytes: &mut Vec<u8>,
        projection: ShadowProjection,
        origin: Vec3,
        light_source: Vec4,
        alignment: usize,
        invalid_frustum: &'static str,
    ) -> Result<Self, WgpuRenderError> {
        let relative = projection.relative_to(origin);
        let frustum = Frustum::from_clip_matrix(relative)
            .ok_or(WgpuRenderError::InvalidTarget(invalid_frustum))?;
        let [x, y, z, w] = relative.to_cols_array_2d();
        let uniform = [
            x,
            y,
            z,
            w,
            origin.extend(0.0).to_array(),
            light_source.to_array(),
        ];
        let binding = append(bytes, bytemuck::bytes_of(&uniform), alignment)?;
        let offset = u32::try_from(binding.offset)
            .map_err(|_| WgpuRenderError::Capacity("3D shadow camera offset"))?;
        Ok(Self {
            frustum,
            origin,
            offset,
            world_to_clip: projection.world_to_clip(),
        })
    }

    pub(super) fn intersects(&self, bounds: Aabb3d) -> bool {
        bounds
            .transformed(Affine3A::from_translation(-self.origin))
            .is_none_or(|relative| self.frustum.intersects_aabb(relative))
    }
}

impl FrameData {
    pub(super) fn upload(
        context: &mut RenderPassContext<'_>,
        pipelines: &Pipelines,
        (scene, lightmaps, ibl): (&Scene, &LightmapCache, &IblCache),
        view_draws: &ViewDraws,
        cluster_lists: &mut ClusterLists,
        bytes: &mut Vec<u8>,
        (draws, geometry, wind, csm_consumer, cloud_projection, froxel_range): (
            &wgpu::Buffer,
            &mut GeometryBindings,
            crate::WorldWind3dView<'_>,
            impl Fn(&nara_render_core::ExtractedView) -> bool,
            impl Fn(&nara_render_core::ExtractedView, bool) -> Option<crate::CloudShadowProjection>,
            impl Fn(&nara_render_core::ExtractedView) -> [f32; 4],
        ),
    ) -> Result<Self, WgpuRenderError> {
        bytes.clear();
        if scene.instances.morph.capacity_exceeded {
            return Err(WgpuRenderError::Capacity("3D morph streams"));
        }
        let limits = context.device.limits();
        let uniform_alignment = limits.min_uniform_buffer_offset_alignment as usize;
        let storage_alignment = limits.min_storage_buffer_offset_alignment as usize;
        let environments = scene.environments(context.device, Some(ibl));
        let empty_clusters = append(bytes, bytemuck::bytes_of(&0u32), storage_alignment)?;
        let empty_tiles = append_storage(bytes, bytemuck::bytes_of(&TileData::zeroed()), &limits)?;
        let max_dimension = limits.max_texture_dimension_2d;
        let shared_atlas = view_draws.shared_atlas_owner(scene, max_dimension);
        let mut lighting_cache = HashMap::new();
        let mut shadow_views = Vec::new();

        let extent = context
            .frame
            .world_canvas()
            .map_or(context.frame.target().extent(), |canvas| canvas.extent());
        let mut views = HashMap::new();
        views
            .try_reserve(
                context
                    .frame
                    .views()
                    .iter()
                    .filter(|view| view.mapping_3d().is_some())
                    .count(),
            )
            .map_err(|_| WgpuRenderError::Capacity("3D view bindings"))?;
        for (view_index, view) in context
            .frame
            .views()
            .iter()
            .filter(|view| view.mapping_3d().is_some())
            .enumerate()
        {
            let batches = view_draws.view(view.id)?;
            let camera = batches.camera;
            let lights = scene.lighting(batches.layers);
            let local_lights = &lights.data[lights.directional_count..];
            let local_shadows = batches.local_shadows(scene, view.id, max_dimension);
            let settings = scene.views.get(&view.id);
            let origin = camera.relative_origin(settings);
            let key = (
                origin.to_array().map(f32::to_bits),
                batches.layers,
                local_shadows.map(|_| shared_atlas.unwrap_or(view.id)),
            );
            let lighting = match lighting_cache.entry(key) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => entry.insert(append_lighting(
                    bytes,
                    &limits,
                    (lights, origin, lightmaps),
                    local_shadows,
                    empty_tiles,
                    &mut shadow_views,
                )?),
            };
            let mut data = scene.view_data(view, camera);
            data.set_scene_color_viewport(view.viewport, extent);
            let surface = SurfaceView {
                world_to_view_normal: camera
                    .world_to_view_normal()
                    .to_cols_array_2d()
                    .map(|axis| Vec3::from_array(axis).extend(0.0).to_array()),
                fog_range: froxel_range(view),
                viewport: [
                    view.viewport.physical_x as f32,
                    view.viewport.physical_y as f32,
                    view.viewport.physical_width as f32,
                    view.viewport.physical_height as f32,
                ],
            };
            let clip = camera.relative_clip(origin);
            let temporal = camera.prepare_temporal(context, view, extent, settings);
            let jitter = crate::ViewJitter3d::sample(
                settings.and_then(|settings| settings.jitter),
                temporal.frame_index,
                view.viewport,
            );
            data.world_to_clip = jitter.raster_clip(clip).to_cols_array_2d();
            data.clip_to_world = jitter
                .raster_clip_inverse(clip.inverse())
                .to_cols_array_2d();
            // Preserve true world-space `data.eye` for custom materials reading `view.eye.xyz`;
            // stock PBR computes view vector directly from `-input.relative` in camera-relative space.
            data.set_relative_fog(origin);
            data.prev_world_to_clip = if temporal.history_reset {
                clip
            } else {
                let delta = origin.as_dvec3() - temporal.prev_origin.as_dvec3();
                let prev = temporal.prev_relative_world_to_clip;
                let translation = prev.as_dmat4() * delta.extend(1.0);
                Mat4::from_cols(prev.x_axis, prev.y_axis, prev.z_axis, translation.as_vec4())
            }
            .to_cols_array_2d();
            data.temporal = [
                temporal.time_seconds,
                temporal.delta_seconds,
                temporal.frame_index as f32,
                u32::from(temporal.history_reset) as f32,
            ];
            data.camera_world_origin = origin.extend(0.0).to_array();
            data.reflection_view[0] = view_index as u32;
            let probes = environments.ready_probes(scene, ibl);
            let has_lights = !local_lights.is_empty();
            let has_probes = probes.clone().next().is_some();
            let cluster_words = if batches.needs_lighting() && (has_lights || has_probes) {
                let grid = ClusterGrid::new(camera, view.viewport, jitter);
                data.cluster = grid.view;
                let (words, probe_offset) = cluster_lists.pack_view(
                    has_lights.then(|| {
                        grid.assign(
                            lights.directional_count,
                            local_lights.iter().map(LightData::sphere),
                        )
                    }),
                    has_probes.then(|| grid.assign(0, probes.map(Probe::bounds))),
                    limits.max_storage_buffer_binding_size,
                )?;
                data.reflection_view[1] = probe_offset;
                append(bytes, bytemuck::cast_slice(words), storage_alignment)?
            } else {
                empty_clusters
            };
            let first_cascade = if let Some(cascades) = batches.cascades_for(
                scene,
                shadows::resolution(scene.shadow_config, context.device),
                csm_consumer(view),
            ) {
                cascades.write_view(&mut data, camera);
                shadow_views
                    .try_reserve(CASCADE_COUNT)
                    .map_err(|_| WgpuRenderError::Capacity("3D shadow cascade cameras"))?;
                let first = shadow_views.len();
                for matrix in cascades.matrices {
                    shadow_views.push(ShadowCamera::append(
                        bytes,
                        matrix,
                        origin,
                        cascades.toward_light().extend(0.0),
                        uniform_alignment,
                        "3D shadow cascade requires a valid light frustum",
                    )?);
                }
                Some(first)
            } else {
                None
            };
            let (params, time) = (wind.params, wind.time_seconds);
            data.wind_params = [
                params.direction.x,
                params.direction.y,
                params.speed,
                params.gust_strength,
            ];
            data.wind_motion = [
                params.gust_frequency,
                params.noise_scale,
                time,
                params.turbulence,
            ];
            let phase = (nara_core::Vec2::new(origin.x, origin.z).as_dvec2()
                - params.direction.as_dvec2() * (f64::from(params.speed) * f64::from(time)))
                / f64::from(params.noise_scale);
            data.wind_uv_origin = [
                phase.x.rem_euclid(1.0) as f32,
                phase.y.rem_euclid(1.0) as f32,
                0.0,
                0.0,
            ];
            if let Some(projection) = cloud_projection(view, first_cascade.is_some()) {
                let projection = projection.with_default_direction(-lights.sun_direction());
                data.cloud_shadow_bounds = projection.uniform();
                data.cloud_shadow_direction = projection.light_direction.extend(0.0).to_array();
            }
            let main = append(bytes, bytemuck::bytes_of(&data), uniform_alignment)?;
            let atmosphere = match scene
                .views
                .get(&view.id)
                .and_then(|settings| settings.background.as_ref())
            {
                Some(Background::Atmosphere(sky)) => Some(append(
                    bytes,
                    bytemuck::bytes_of(&sky.params),
                    uniform_alignment,
                )?),
                _ => None,
            };
            views.insert(
                view.id,
                ViewBindings {
                    main,
                    surface: append(bytes, bytemuck::bytes_of(&surface), uniform_alignment)?,
                    shadow_camera: None,
                    atmosphere,
                    cluster_words,
                    first_cascade,
                    lighting: lighting.clone(),
                },
            );
        }

        let mut storage = |data: &[u8]| append_storage(bytes, data, &limits);
        let joints = storage(nonempty(&scene.instances.joints, &[[0.0f32; 4]; 4]))?;
        let instances = storage(nonempty(&view_draws.instances, &0))?;
        let surfaces = storage(nonempty(
            &scene.instances.materials.surfaces,
            &SurfaceData::zeroed(),
        ))?;
        let morph = storage(nonempty(&scene.instances.morph.words, &0))?;

        let (buffer, residency) = context.upload_buffer_with_residency(
            "nara_3d_frame",
            wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::VERTEX,
            bytes,
        )?;
        let geometry = geometry.get(
            context,
            &pipelines.geometry_layout,
            draws,
            (&buffer, residency),
            [joints, instances, surfaces, morph],
            &wind,
        );
        for bindings in views
            .values_mut()
            .filter(|view| view.first_cascade.is_some() || view.lighting.atlas.is_some())
        {
            bindings.shadow_camera = Some(context.device.create_bind_group(
                &wgpu::BindGroupDescriptor {
                    label: Some("nara_3d_shadow_camera"),
                    layout: &pipelines.shadow_camera_layout,
                    entries: &[
                        bindings.main.entry(0, &buffer),
                        wgpu::BindGroupEntry {
                            binding: 6,
                            resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                                buffer: &buffer,
                                offset: 0,
                                size: wgpu::BufferSize::new(SHADOW_UNIFORM_SIZE),
                            }),
                        },
                    ],
                },
            ));
        }
        Ok(Self {
            buffer,
            views,
            shadow_views,
            geometry,
        })
    }

    pub(super) fn shadow_camera(
        &self,
        id: RenderViewId,
    ) -> Result<&wgpu::BindGroup, WgpuRenderError> {
        self.view_bindings(id)?
            .shadow_camera
            .as_ref()
            .ok_or(WgpuRenderError::InvalidTarget(
                "3D shadow pass requires light camera bindings",
            ))
    }

    pub(super) fn feature_light_cookies<'a>(
        &'a self,
        id: RenderViewId,
        atlas: &'a wgpu::TextureView,
    ) -> Result<crate::RenderFeature3dLightCookies<'a>, WgpuRenderError> {
        let view = self.view_bindings(id)?;
        Ok(crate::RenderFeature3dLightCookies {
            atlas,
            view: view.main.buffer(&self.buffer),
            lights: view.lighting.data.buffer(&self.buffer),
        })
    }

    pub(super) fn view(
        &self,
        device: &wgpu::Device,
        pipeline: &Pipelines,
        id: RenderViewId,
        [shadow_map, local_atlas, froxel_lut]: [&wgpu::TextureView; 3],
        (ibl, ambient_visibility, lightmaps, probes, cloud_shadow): (
            &IblBindings,
            Option<&wgpu::TextureView>,
            &wgpu::TextureView,
            &ProbeBinding,
            Option<&wgpu::TextureView>,
        ),
    ) -> Result<wgpu::BindGroup, WgpuRenderError> {
        let view = self.view_bindings(id)?;
        let [irradiance, specular, brdf, ibl_sampler] = ibl.entries();
        let stock = [
            view.main.entry(0, &self.buffer),
            view.lighting.data.entry(1, &self.buffer),
            wgpu::BindGroupEntry {
                binding: 4,
                resource: wgpu::BindingResource::TextureView(shadow_map),
            },
            wgpu::BindGroupEntry {
                binding: 5,
                resource: wgpu::BindingResource::Sampler(&pipeline.shadow_sampler),
            },
            wgpu::BindGroupEntry {
                binding: 7,
                resource: wgpu::BindingResource::TextureView(local_atlas),
            },
            view.lighting.tiles.entry(8, &self.buffer),
            irradiance,
            specular,
            brdf,
            ibl_sampler,
            view.cluster_words.entry(13, &self.buffer),
            wgpu::BindGroupEntry {
                binding: 15,
                resource: wgpu::BindingResource::TextureView(lightmaps),
            },
            wgpu::BindGroupEntry {
                binding: 16,
                resource: probes.resource(),
            },
            froxel_lut_entry(21, froxel_lut),
            view.surface.entry(SURFACE_VIEW_BINDING, &self.buffer),
        ];
        let mut entries =
            std::array::from_fn::<_, 17, _>(|index| stock[index.min(stock.len() - 1)].clone());
        let mut count = stock.len();
        for (binding, view) in [(14, ambient_visibility), (17, cloud_shadow)] {
            if let Some(view) = view {
                entries[count] = wgpu::BindGroupEntry {
                    binding,
                    resource: wgpu::BindingResource::TextureView(view),
                };
                count += 1;
            }
        }
        Ok(device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("nara_3d_view"),
            layout: match (cloud_shadow, ambient_visibility) {
                (None, _) => &pipeline.view_layout,
                (Some(_), Some(_)) => &pipeline.full_view_layout,
                (Some(_), None) => &pipeline.transmission_view_layout,
            },
            entries: &entries[..count],
        }))
    }

    pub(super) fn sky_view(
        &self,
        context: &mut RenderPassContext<'_>,
        pipeline: &Pipelines,
        images: &mut ImageBindings,
        (id, sky): (RenderViewId, Option<&nara_asset::image::ImageAsset>),
        ibl: &IblBindings,
        probes: &ProbeBinding,
    ) -> Result<wgpu::BindGroup, WgpuRenderError> {
        let main = self.view_bindings(id)?.main;
        let sky = images.view(context, sky)?;
        let sampler = context.image_sampler(SamplerDescriptor {
            address_mode_u: AddressMode::Repeat,
            ..SamplerDescriptor::LINEAR_CLAMP
        });
        let [_, specular, _, ibl_sampler] = ibl.entries();
        Ok(context
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("nara_3d_sky_view"),
                layout: &pipeline.sky_view_layout,
                entries: &[
                    main.entry(0, &self.buffer),
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::TextureView(&sky),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: wgpu::BindingResource::Sampler(&sampler),
                    },
                    specular,
                    ibl_sampler,
                    wgpu::BindGroupEntry {
                        binding: 16,
                        resource: probes.resource(),
                    },
                ],
            }))
    }

    pub(super) fn atmospheric_sky_view(
        &self,
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        id: RenderViewId,
    ) -> Result<wgpu::BindGroup, WgpuRenderError> {
        let view = self.view_bindings(id)?;
        let sky = view
            .atmosphere
            .ok_or(WgpuRenderError::InvalidTarget("missing camera atmosphere"))?;
        Ok(device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("nara_3d_atmospheric_sky_view"),
            layout,
            entries: &[view.main.entry(0, &self.buffer), sky.entry(1, &self.buffer)],
        }))
    }

    pub(super) fn uniform_view(
        &self,
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        id: RenderViewId,
    ) -> Result<wgpu::BindGroup, WgpuRenderError> {
        Ok(device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("nara_3d_view_uniform"),
            layout,
            entries: &[self.view_bindings(id)?.main.entry(0, &self.buffer)],
        }))
    }

    pub(super) fn unlit_view(
        &self,
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        id: RenderViewId,
        froxel_lut: &wgpu::TextureView,
    ) -> Result<wgpu::BindGroup, WgpuRenderError> {
        let view = self.view_bindings(id)?;
        Ok(device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("nara_3d_unlit_view"),
            layout,
            entries: &[
                view.main.entry(0, &self.buffer),
                froxel_lut_entry(21, froxel_lut),
                view.surface.entry(SURFACE_VIEW_BINDING, &self.buffer),
            ],
        }))
    }

    pub(super) fn view_uniform_entry(
        &self,
        id: RenderViewId,
    ) -> Result<wgpu::BindGroupEntry<'_>, WgpuRenderError> {
        Ok(self.view_bindings(id)?.main.entry(0, &self.buffer))
    }

    fn view_bindings(&self, id: RenderViewId) -> Result<&ViewBindings, WgpuRenderError> {
        self.views.get(&id).ok_or(WgpuRenderError::InvalidTarget(
            "3D view is missing from the frame packet",
        ))
    }

    pub(super) fn cascades(&self, id: RenderViewId) -> &[ShadowCamera] {
        self.views
            .get(&id)
            .and_then(|view| view.first_cascade)
            .map_or(&[], |first| {
                &self.shadow_views[first..first + CASCADE_COUNT]
            })
    }

    pub(super) fn local_atlas(&self, id: RenderViewId) -> Option<(AtlasLayout, &[ShadowCamera])> {
        let (layout, cameras) = self.views.get(&id)?.lighting.atlas.as_ref()?;
        Some((*layout, &self.shadow_views[cameras.clone()]))
    }
}

fn append_lighting(
    bytes: &mut Vec<u8>,
    limits: &wgpu::Limits,
    (lights, origin, lightmaps): (&ViewLights, Vec3, &LightmapCache),
    plan: Option<&LocalShadows>,
    empty_tiles: Binding,
    shadow_views: &mut Vec<ShadowCamera>,
) -> Result<LightBindings, WgpuRenderError> {
    let mut data = Vec::new();
    data.try_reserve_exact(lights.data.len())
        .map_err(|_| WgpuRenderError::Capacity("3D light data"))?;
    data.extend(lights.data.iter().map(|light| light.relative_to(origin)));
    lights.apply_cookies(&mut data, lightmaps);
    let Some(plan) = plan else {
        return Ok(LightBindings {
            data: append_storage(bytes, nonempty(&data, &LightData::zeroed()), limits)?,
            tiles: empty_tiles,
            atlas: None,
        });
    };
    for &(index, base) in &plan.light_tiles {
        data[index].shadow_base = base;
    }
    let data = append_storage(bytes, bytemuck::cast_slice(&data), limits)?;
    let first = shadow_views.len();
    shadow_views
        .try_reserve(plan.matrices.len())
        .map_err(|_| WgpuRenderError::Capacity("3D local shadow cameras"))?;
    let mut tiles = [TileData::zeroed(); MAX_TILES as usize];
    for (index, &matrix) in plan.matrices.iter().enumerate() {
        tiles[index] = TileData::new(matrix.relative_to(origin), plan.layout.tile(index as u32));
        let light_position = (matrix.origin.as_dvec3() - origin.as_dvec3()).as_vec3();
        shadow_views.push(ShadowCamera::append(
            bytes,
            matrix,
            origin,
            light_position.extend(1.0),
            limits.min_uniform_buffer_offset_alignment as usize,
            "3D local shadow requires a valid light frustum",
        )?);
    }
    Ok(LightBindings {
        data,
        tiles: append_storage(
            bytes,
            bytemuck::cast_slice(&tiles[..plan.matrices.len()]),
            limits,
        )?,
        atlas: Some((plan.layout, first..shadow_views.len())),
    })
}

pub(super) fn append_storage(
    bytes: &mut Vec<u8>,
    data: &[u8],
    limits: &wgpu::Limits,
) -> Result<Binding, WgpuRenderError> {
    if data.len() as u64 > limits.max_storage_buffer_binding_size {
        return Err(WgpuRenderError::Capacity("3D storage buffer binding"));
    }
    append(
        bytes,
        data,
        limits.min_storage_buffer_offset_alignment as usize,
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Binding {
    offset: u64,
    size: NonZeroU64,
}

impl Binding {
    pub(super) fn entry(self, binding: u32, buffer: &wgpu::Buffer) -> wgpu::BindGroupEntry<'_> {
        wgpu::BindGroupEntry {
            binding,
            resource: wgpu::BindingResource::Buffer(self.buffer(buffer)),
        }
    }

    fn buffer(self, buffer: &wgpu::Buffer) -> wgpu::BufferBinding<'_> {
        wgpu::BufferBinding {
            buffer,
            offset: self.offset,
            size: Some(self.size),
        }
    }
}

pub(super) fn nonempty<'a, T: Pod>(values: &'a [T], fallback: &'a T) -> &'a [u8] {
    if values.is_empty() {
        bytemuck::bytes_of(fallback)
    } else {
        bytemuck::cast_slice(values)
    }
}

pub(super) fn append(
    bytes: &mut Vec<u8>,
    data: &[u8],
    alignment: usize,
) -> Result<Binding, WgpuRenderError> {
    const LABEL: &str = "3D frame upload";
    let offset = bytes
        .len()
        .checked_next_multiple_of(alignment)
        .ok_or(WgpuRenderError::Capacity(LABEL))?;
    let end = offset
        .checked_add(data.len())
        .ok_or(WgpuRenderError::Capacity(LABEL))?;
    let size = NonZeroU64::new(data.len() as u64).ok_or(WgpuRenderError::Capacity(LABEL))?;
    bytes
        .try_reserve(end - bytes.len())
        .map_err(|_| WgpuRenderError::Capacity(LABEL))?;
    bytes.resize(offset, 0);
    bytes.extend_from_slice(data);
    Ok(Binding {
        offset: offset as u64,
        size,
    })
}
