use std::{
    cell::RefCell, collections::HashMap, mem::size_of, num::NonZeroU64, ops::Range, sync::Weak,
};

use bytemuck::{Pod, Zeroable};
use nara_asset::image::{AddressMode, SamplerDescriptor};
use nara_core::Mat4;
use nara_ecs::bevy_ecs::world::WorldId;
use nara_render_core::{
    RenderViewId,
    gpu::{RenderPassContext, WgpuRenderError},
    material::Material3dBindingKind,
};
use nara_scene::spatial::Frustum;

use crate::{
    Material3d, Material3dResourceError,
    material::{CustomResource, binding_kind_name},
};

use super::{
    batch::ViewDraws,
    clusters::{ClusterGrid, ClusterLists},
    ibl::IblBindings,
    instances::{DrawData, InstanceTable},
    lighting::{LightData, ViewLights},
    local_shadows::{AtlasLayout, LocalShadows, MAX_TILES, TileData},
    material::{ImageBindings, SurfaceData},
    pipeline::Pipelines,
    reflections::Probe,
    scene::Scene,
    shadows::{self, CASCADE_COUNT},
};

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
}

struct GeometryBinding {
    buffer: wgpu::Buffer,
    residency: Weak<()>,
    ranges: [Binding; 4],
    group: wgpu::BindGroup,
}

impl GeometryBindings {
    pub(super) fn prune(&mut self) {
        self.entries
            .retain(|entry| entry.residency.strong_count() != 0);
    }

    fn get(
        &mut self,
        context: &mut RenderPassContext<'_>,
        layout: &wgpu::BindGroupLayout,
        draws: &wgpu::Buffer,
        (buffer, residency): (&wgpu::Buffer, Weak<()>),
        ranges: [Binding; 4],
    ) -> wgpu::BindGroup {
        if self.draws.as_ref() != Some(draws) {
            self.entries.clear();
            self.draws = Some(draws.clone());
        } else {
            self.prune();
        }
        let slot = self
            .entries
            .iter()
            .position(|entry| entry.buffer == *buffer);
        if let Some(slot) = slot {
            let entry = &self.entries[slot];
            if entry.ranges == ranges {
                return entry.group.clone();
            }
            self.entries.swap_remove(slot);
        }
        let [joints, instances, surfaces, morph] = ranges;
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
                ],
            });
        context.record_geometry_bind_group_creation();
        if residency.strong_count() != 0 {
            self.entries.push(GeometryBinding {
                buffer: buffer.clone(),
                residency,
                ranges,
                group: group.clone(),
            });
        }
        group
    }
}

pub(super) struct FrameData {
    buffer: wgpu::Buffer,
    views: HashMap<RenderViewId, ViewBindings>,
    uniforms: HashMap<u64, Binding>,
    custom_groups: RefCell<CustomGroups>,
    shadow_views: Vec<ShadowCamera>,
    pub(super) shadow_camera: Option<wgpu::BindGroup>,
    pub(super) geometry: wgpu::BindGroup,
}

type CustomGroups =
    HashMap<(u64, wgpu::BindGroupLayout, Option<wgpu::TextureView>), wgpu::BindGroup>;

struct ViewBindings {
    main: Binding,
    cluster_words: Binding,
    first_cascade: Option<usize>,
    lighting: LightBindings,
}

#[derive(Clone)]
struct LightBindings {
    data: Binding,
    tiles: Binding,
    atlas: Option<(AtlasLayout, Range<usize>)>,
}

pub(super) struct ShadowCamera {
    pub(super) frustum: Frustum,
    pub(super) offset: u32,
    #[cfg(feature = "debug-draw")]
    pub(super) world_to_clip: Mat4,
}

impl ShadowCamera {
    fn append(
        bytes: &mut Vec<u8>,
        matrix: Mat4,
        alignment: usize,
        invalid_frustum: &'static str,
    ) -> Result<Self, WgpuRenderError> {
        let frustum = Frustum::from_clip_matrix(matrix)
            .ok_or(WgpuRenderError::InvalidTarget(invalid_frustum))?;
        let binding = append(
            bytes,
            bytemuck::bytes_of(&matrix.to_cols_array_2d()),
            alignment,
        )?;
        let offset = u32::try_from(binding.offset)
            .map_err(|_| WgpuRenderError::Capacity("3D shadow camera offset"))?;
        Ok(Self {
            frustum,
            offset,
            #[cfg(feature = "debug-draw")]
            world_to_clip: matrix,
        })
    }
}

impl FrameData {
    pub(super) fn upload(
        context: &mut RenderPassContext<'_>,
        pipelines: &Pipelines,
        scene: &Scene,
        view_draws: &ViewDraws,
        cluster_lists: &mut ClusterLists,
        bytes: &mut Vec<u8>,
        (draws, geometry): (&wgpu::Buffer, &mut GeometryBindings),
    ) -> Result<Self, WgpuRenderError> {
        bytes.clear();
        if scene.instances.morph.capacity_exceeded {
            return Err(WgpuRenderError::Capacity("3D morph streams"));
        }
        let limits = context.device.limits();
        let uniform_alignment = limits.min_uniform_buffer_offset_alignment as usize;
        let storage_alignment = limits.min_storage_buffer_offset_alignment as usize;
        let environments = scene.environments(context.device);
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
            let key = (
                batches.layers,
                local_shadows.map(|_| shared_atlas.unwrap_or(view.id)),
            );
            let lighting = match lighting_cache.entry(key) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => entry.insert(append_lighting(
                    bytes,
                    &limits,
                    lights,
                    local_shadows,
                    empty_tiles,
                    &mut shadow_views,
                )?),
            };
            let mut data = scene.view_data(view, camera);
            data.set_scene_color_viewport(view.viewport, extent);
            data.reflection_view[0] = view_index as u32;
            let probes = environments.probes(scene);
            let has_lights = !local_lights.is_empty();
            let has_probes = probes.len() != 0;
            let cluster_words = if batches.needs_lighting() && (has_lights || has_probes) {
                let grid = ClusterGrid::new(camera, view.viewport);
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
            let first_cascade = if let Some(cascades) = batches.cascades(
                scene,
                shadows::resolution(scene.shadow_config, context.device),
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
                        uniform_alignment,
                        "3D shadow cascade requires a valid light frustum",
                    )?);
                }
                Some(first)
            } else {
                None
            };
            let main = append(bytes, bytemuck::bytes_of(&data), uniform_alignment)?;
            views.insert(
                view.id,
                ViewBindings {
                    main,
                    cluster_words,
                    first_cascade,
                    lighting: lighting.clone(),
                },
            );
        }

        let mut uniforms = HashMap::new();
        for draw in &scene.instances.draws {
            let Some(material) = pipelines.selected_material(draw.entity) else {
                continue;
            };
            if let Some(data) = material.uniform_data()
                && let std::collections::hash_map::Entry::Vacant(entry) =
                    uniforms.entry(material.material_gen())
            {
                let size = data.len() as u64;
                let limit = limits.max_uniform_buffer_binding_size;
                if size > limit {
                    return Err(Material3dResourceError::BufferLimit {
                        binding: 0,
                        size,
                        limit,
                    }
                    .into());
                }
                entry.insert(append(bytes, data, uniform_alignment)?);
            }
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
            wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::STORAGE,
            bytes,
        )?;
        let geometry = geometry.get(
            context,
            &pipelines.geometry_layout,
            draws,
            (&buffer, residency),
            [joints, instances, surfaces, morph],
        );
        let shadow_camera = (!shadow_views.is_empty()).then(|| {
            context
                .device
                .create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("nara_3d_shadow_camera"),
                    layout: &pipelines.shadow_camera_layout,
                    entries: &[wgpu::BindGroupEntry {
                        binding: 6,
                        resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                            buffer: &buffer,
                            offset: 0,
                            size: wgpu::BufferSize::new(size_of::<[[f32; 4]; 4]>() as u64),
                        }),
                    }],
                })
        });
        Ok(Self {
            buffer,
            views,
            uniforms,
            custom_groups: RefCell::default(),
            shadow_views,
            shadow_camera,
            geometry,
        })
    }

    pub(super) fn view(
        &self,
        device: &wgpu::Device,
        pipeline: &Pipelines,
        id: RenderViewId,
        [shadow_map, local_atlas]: [&wgpu::TextureView; 2],
        (ibl, ambient_visibility, reflections): (&IblBindings, &wgpu::TextureView, &wgpu::Buffer),
    ) -> Result<wgpu::BindGroup, WgpuRenderError> {
        let view = self.view_bindings(id)?;
        let [irradiance, specular, brdf, ibl_sampler] = ibl.entries();
        Ok(device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("nara_3d_view"),
            layout: &pipeline.view_layout,
            entries: &[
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
                    binding: 14,
                    resource: wgpu::BindingResource::TextureView(ambient_visibility),
                },
                wgpu::BindGroupEntry {
                    binding: 16,
                    resource: reflections.as_entire_binding(),
                },
            ],
        }))
    }

    pub(super) fn sky_view(
        &self,
        context: &mut RenderPassContext<'_>,
        pipeline: &Pipelines,
        images: &mut ImageBindings,
        (id, sky): (RenderViewId, Option<&nara_asset::image::ImageAsset>),
        ibl: &IblBindings,
        reflections: &wgpu::Buffer,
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
                        resource: reflections.as_entire_binding(),
                    },
                ],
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

    fn view_bindings(&self, id: RenderViewId) -> Result<&ViewBindings, WgpuRenderError> {
        self.views.get(&id).ok_or(WgpuRenderError::InvalidTarget(
            "3D view is missing from the frame packet",
        ))
    }

    pub(super) fn custom_group(
        &self,
        context: &mut RenderPassContext<'_>,
        images: &mut ImageBindings,
        material: &Material3d,
        (layout, scene_color): (&wgpu::BindGroupLayout, Option<&wgpu::TextureView>),
        frame: u64,
    ) -> Result<wgpu::BindGroup, WgpuRenderError> {
        let scene_color = scene_color.filter(|_| material.options().uses_scene_color);
        let generation = material.material_gen();
        let key = (generation, layout.clone(), scene_color.cloned());
        if let Some(group) = self.custom_groups.borrow().get(&key) {
            return Ok(group.clone());
        }
        material.validate_resources()?;
        let resources = material
            .resource_layout()
            .bindings()
            .iter()
            .map(|entry| {
                let binding = entry.binding;
                let missing = || Material3dResourceError::Missing {
                    binding,
                    kind: binding_kind_name(entry.kind),
                };
                let resource = match entry.kind {
                    Material3dBindingKind::Uniform { .. } => BoundResource::Uniform(
                        self.uniforms
                            .get(&generation)
                            .copied()
                            .ok_or_else(missing)?,
                    ),
                    Material3dBindingKind::SceneColorImage => {
                        BoundResource::Texture(match scene_color {
                            Some(view) => view.clone(),
                            // Coverage passes can precede the scene snapshot. They bind a
                            // placeholder for the fragment-only slot in the shared layout.
                            None => context.white_image()?,
                        })
                    }
                    Material3dBindingKind::SceneColorSampler => BoundResource::Sampler(
                        context.image_sampler(SamplerDescriptor::LINEAR_CLAMP),
                    ),
                    _ => match material.resource(binding).ok_or_else(missing)? {
                        CustomResource::Storage { bytes, digest } => BoundResource::Storage(
                            images.custom_storage(context, (bytes, *digest), frame)?,
                        ),
                        CustomResource::Image(image) => {
                            check_texture_extent(&context.device.limits(), binding, image, 1)?;
                            BoundResource::Texture(images.view(context, Some(image))?)
                        }
                        CustomResource::ImageArray(layers) => {
                            let first = layers
                                .first()
                                .ok_or(Material3dResourceError::ArrayLayers { binding })?;
                            check_texture_extent(
                                &context.device.limits(),
                                binding,
                                first,
                                layers.len(),
                            )?;
                            BoundResource::Texture(context.sampled_image_array(layers)?)
                        }
                        CustomResource::Sampler(sampler) => {
                            BoundResource::Sampler(context.image_sampler(*sampler))
                        }
                        CustomResource::Uniform(_) => return Err(missing().into()),
                    },
                };
                Ok((binding, resource))
            })
            .collect::<Result<Vec<_>, WgpuRenderError>>()?;
        let entries = resources
            .iter()
            .map(|(binding, resource)| resource.entry(*binding, &self.buffer))
            .collect::<Vec<_>>();
        let group = context
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("nara_3d_material_custom"),
                layout,
                entries: &entries,
            });
        self.custom_groups.borrow_mut().insert(key, group.clone());
        Ok(group)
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

enum BoundResource {
    Uniform(Binding),
    Storage(wgpu::Buffer),
    Texture(wgpu::TextureView),
    Sampler(wgpu::Sampler),
}

impl BoundResource {
    fn entry<'a>(
        &'a self,
        binding: u32,
        frame_buffer: &'a wgpu::Buffer,
    ) -> wgpu::BindGroupEntry<'a> {
        let resource = match self {
            Self::Uniform(uniform) => return uniform.entry(binding, frame_buffer),
            Self::Storage(buffer) => buffer.as_entire_binding(),
            Self::Texture(view) => wgpu::BindingResource::TextureView(view),
            Self::Sampler(sampler) => wgpu::BindingResource::Sampler(sampler),
        };
        wgpu::BindGroupEntry { binding, resource }
    }
}

pub(super) fn validate_material_resources(
    material: &Material3d,
    limits: &wgpu::Limits,
) -> Result<(), Material3dResourceError> {
    material.validate_resources()?;
    if let Some(bytes) = material.uniform_data() {
        let size = bytes.len() as u64;
        let limit = limits
            .max_uniform_buffer_binding_size
            .min(limits.max_buffer_size);
        if size > limit {
            return Err(Material3dResourceError::BufferLimit {
                binding: 0,
                size,
                limit,
            });
        }
    }
    for entry in material.resource_layout().bindings() {
        let binding = entry.binding;
        match material.resource(binding) {
            Some(CustomResource::Storage { bytes, .. }) => {
                let size = bytes.len() as u64;
                let limit = limits
                    .max_storage_buffer_binding_size
                    .min(limits.max_buffer_size);
                if size > limit {
                    return Err(Material3dResourceError::BufferLimit {
                        binding,
                        size,
                        limit,
                    });
                }
            }
            Some(CustomResource::Image(image)) => check_texture_extent(limits, binding, image, 1)?,
            Some(CustomResource::ImageArray(layers)) => {
                let first = layers
                    .first()
                    .ok_or(Material3dResourceError::ArrayLayers { binding })?;
                check_texture_extent(limits, binding, first, layers.len())?;
            }
            _ => {}
        }
    }
    Ok(())
}

fn check_texture_extent(
    limits: &wgpu::Limits,
    binding: u32,
    image: &nara_asset::image::ImageAsset,
    layers: usize,
) -> Result<(), Material3dResourceError> {
    let extent = image.extent();
    if extent.width.max(extent.height) > limits.max_texture_dimension_2d
        || layers > limits.max_texture_array_layers as usize
    {
        return Err(Material3dResourceError::TextureLimit {
            binding,
            width: extent.width,
            height: extent.height,
            layers,
        });
    }
    Ok(())
}

fn append_lighting(
    bytes: &mut Vec<u8>,
    limits: &wgpu::Limits,
    lights: &ViewLights,
    plan: Option<&LocalShadows>,
    empty_tiles: Binding,
    shadow_views: &mut Vec<ShadowCamera>,
) -> Result<LightBindings, WgpuRenderError> {
    let Some(plan) = plan else {
        return Ok(LightBindings {
            data: append_storage(bytes, nonempty(&lights.data, &LightData::zeroed()), limits)?,
            tiles: empty_tiles,
            atlas: None,
        });
    };
    let mut data = Vec::new();
    data.try_reserve_exact(lights.data.len())
        .map_err(|_| WgpuRenderError::Capacity("3D light data"))?;
    data.extend_from_slice(&lights.data);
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
        tiles[index] = TileData::new(matrix, plan.layout.tile(index as u32));
        shadow_views.push(ShadowCamera::append(
            bytes,
            matrix,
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

fn append_storage(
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
struct Binding {
    offset: u64,
    size: NonZeroU64,
}

impl Binding {
    fn entry<'a>(self, binding: u32, buffer: &'a wgpu::Buffer) -> wgpu::BindGroupEntry<'a> {
        wgpu::BindGroupEntry {
            binding,
            resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                buffer,
                offset: self.offset,
                size: Some(self.size),
            }),
        }
    }
}

fn nonempty<'a, T: Pod>(values: &'a [T], fallback: &'a T) -> &'a [u8] {
    if values.is_empty() {
        bytemuck::bytes_of(fallback)
    } else {
        bytemuck::cast_slice(values)
    }
}

fn append(bytes: &mut Vec<u8>, data: &[u8], alignment: usize) -> Result<Binding, WgpuRenderError> {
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
