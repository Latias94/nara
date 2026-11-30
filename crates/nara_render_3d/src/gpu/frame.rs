use std::{collections::HashMap, mem::size_of, num::NonZeroU64};

use bytemuck::{Pod, Zeroable};
use nara_asset::image::{AddressMode, SamplerDescriptor};
use nara_core::Mat4;
use nara_render_core::{
    RenderViewId,
    gpu::{RenderPassContext, WgpuRenderError},
};
use nara_scene::spatial::Frustum;

use crate::{Material3d, material::MATERIAL_UNIFORM_BINDING};

use super::{
    batch::ViewDraws,
    clusters::{ClusterGrid, ClusterLists},
    ibl::IblBindings,
    local_shadows::{AtlasLayout, MAX_TILES, TileData},
    material::{ImageBindings, SurfaceData},
    pipeline::Pipelines,
    reflections::Probe,
    scene::{DrawData, LightData, Scene},
    shadows::{self, CASCADE_COUNT},
};

pub(super) struct FrameData {
    buffer: wgpu::Buffer,
    views: HashMap<RenderViewId, ViewBindings>,
    lights: Binding,
    local_shadow_tiles: Binding,
    pub(super) local_atlas: Option<AtlasLayout>,
    local_tile_count: usize,
    parameters: Vec<Option<wgpu::BindGroup>>,
    shadow_views: Vec<ShadowCamera>,
    pub(super) shadow_camera: Option<wgpu::BindGroup>,
    pub(super) geometry: wgpu::BindGroup,
}

struct ViewBindings {
    main: Binding,
    light_clusters: Binding,
    probe_clusters: Binding,
    first_cascade: Option<usize>,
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
    ) -> Result<Self, WgpuRenderError> {
        bytes.clear();
        if scene.morph.capacity_exceeded {
            return Err(WgpuRenderError::Capacity("3D morph streams"));
        }
        let limits = context.device.limits();
        let uniform_alignment = limits.min_uniform_buffer_offset_alignment as usize;
        let storage_alignment = limits.min_storage_buffer_offset_alignment as usize;
        let environments = scene.environments(context.device);
        let local_lights = &scene.lights[scene.directional_count..];
        let empty_clusters = append(bytes, bytemuck::bytes_of(&0u32), storage_alignment)?;
        let local_atlas = AtlasLayout::for_scene(scene, context.device)?;
        let mut shadow_views = Vec::new();
        let mut tiles = [TileData::zeroed(); MAX_TILES as usize];
        if let Some(atlas) = local_atlas {
            shadow_views
                .try_reserve_exact(scene.local_shadow_tile_count as usize)
                .map_err(|_| WgpuRenderError::Capacity("3D local shadow cameras"))?;
            for light in scene.lights.iter().filter_map(LightData::local_shadow) {
                for matrix in light.projections()? {
                    let index = shadow_views.len();
                    tiles[index] = TileData::new(matrix, atlas.tile(index as u32));
                    shadow_views.push(ShadowCamera::append(
                        bytes,
                        matrix,
                        uniform_alignment,
                        "3D local shadow requires a valid light frustum",
                    )?);
                }
            }
        }
        let local_tile_count = shadow_views.len();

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
            let mut data = scene.view_data(view, camera);
            data.reflection_view[0] = view_index as u32;
            let mut light_clusters = empty_clusters;
            let mut probe_clusters = empty_clusters;
            let probes = environments.probes(scene);
            let has_probes = probes.len() != 0;
            if !batches.is_empty() && (!local_lights.is_empty() || has_probes) {
                let grid = ClusterGrid::new(camera, view.viewport);
                data.cluster = grid.view;
                if !local_lights.is_empty() {
                    let spheres = local_lights.iter().map(LightData::sphere);
                    let entries = grid.assign(scene.directional_count, spheres);
                    let packed =
                        cluster_lists.pack(entries, limits.max_storage_buffer_binding_size)?;
                    light_clusters =
                        append(bytes, bytemuck::cast_slice(packed), storage_alignment)?;
                }
                if has_probes {
                    let entries = grid.assign(0, probes.map(Probe::bounds));
                    let packed =
                        cluster_lists.pack(entries, limits.max_storage_buffer_binding_size)?;
                    probe_clusters =
                        append(bytes, bytemuck::cast_slice(packed), storage_alignment)?;
                }
            }
            let first_cascade = if let Some(cascades) =
                batches.cascades(scene, shadows::resolution(context.device))
            {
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
                    light_clusters,
                    probe_clusters,
                    first_cascade,
                },
            );
        }

        let parameters = scene
            .materials
            .iter()
            .map(|material| {
                material
                    .custom
                    .as_ref()
                    .and_then(Material3d::uniform_data)
                    .map(|data| {
                        if data.len() as u64 > limits.max_uniform_buffer_binding_size {
                            return Err(WgpuRenderError::Capacity("3D material uniform binding"));
                        }
                        append(bytes, data, uniform_alignment)
                    })
                    .transpose()
            })
            .collect::<Result<Vec<_>, _>>()?;

        let mut storage = |data: &[u8]| {
            if data.len() as u64 > limits.max_storage_buffer_binding_size {
                return Err(WgpuRenderError::Capacity("3D storage buffer binding"));
            }
            append(bytes, data, storage_alignment)
        };
        let lights = storage(nonempty(&scene.lights, &LightData::zeroed()))?;
        let draws = storage(nonempty(&scene.draw_data, &DrawData::zeroed()))?;
        let joints = storage(nonempty(&scene.joints, &[[0.0f32; 4]; 4]))?;
        let local_shadow_tiles = storage(bytemuck::cast_slice(&tiles[..local_tile_count.max(1)]))?;
        let instances = storage(nonempty(&view_draws.instances, &0))?;
        let surfaces = storage(nonempty(&scene.surface_data, &SurfaceData::zeroed()))?;
        let morph = storage(nonempty(&scene.morph.words, &0))?;

        let buffer = context.upload_buffer(
            "nara_3d_frame",
            wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::STORAGE,
            bytes,
        )?;
        let geometry = context
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("nara_3d_geometry"),
                layout: &pipelines.geometry_layout,
                entries: &[
                    draws.entry(0, &buffer),
                    joints.entry(1, &buffer),
                    instances.entry(2, &buffer),
                    surfaces.entry(3, &buffer),
                    morph.entry(4, &buffer),
                ],
            });
        let parameters = parameters
            .into_iter()
            .map(|binding| {
                binding.map(|binding| {
                    context
                        .device
                        .create_bind_group(&wgpu::BindGroupDescriptor {
                            label: Some("nara_3d_material_parameters"),
                            layout: &pipelines.parameter_layout,
                            entries: &[binding.entry(MATERIAL_UNIFORM_BINDING, &buffer)],
                        })
                })
            })
            .collect();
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
            lights,
            local_shadow_tiles,
            local_atlas,
            local_tile_count,
            parameters,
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
                self.lights.entry(1, &self.buffer),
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
                self.local_shadow_tiles.entry(8, &self.buffer),
                irradiance,
                specular,
                brdf,
                ibl_sampler,
                view.light_clusters.entry(13, &self.buffer),
                wgpu::BindGroupEntry {
                    binding: 14,
                    resource: wgpu::BindingResource::TextureView(ambient_visibility),
                },
                view.probe_clusters.entry(15, &self.buffer),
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

    pub(super) fn depth_view(
        &self,
        device: &wgpu::Device,
        pipelines: &Pipelines,
        id: RenderViewId,
    ) -> Result<wgpu::BindGroup, WgpuRenderError> {
        Ok(device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("nara_3d_depth_view"),
            layout: &pipelines.depth_view_layout,
            entries: &[self.view_bindings(id)?.main.entry(0, &self.buffer)],
        }))
    }

    fn view_bindings(&self, id: RenderViewId) -> Result<&ViewBindings, WgpuRenderError> {
        self.views.get(&id).ok_or(WgpuRenderError::InvalidTarget(
            "3D view is missing from the frame packet",
        ))
    }

    pub(super) fn parameters(&self, material: usize) -> Option<&wgpu::BindGroup> {
        self.parameters[material].as_ref()
    }

    pub(super) fn cascades(&self, id: RenderViewId) -> &[ShadowCamera] {
        self.views
            .get(&id)
            .and_then(|view| view.first_cascade)
            .map_or(&[], |first| {
                &self.shadow_views[first..first + CASCADE_COUNT]
            })
    }

    pub(super) fn local_shadows(&self) -> &[ShadowCamera] {
        &self.shadow_views[..self.local_tile_count]
    }
}

#[derive(Clone, Copy)]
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
