use std::{collections::HashMap, num::NonZeroU64};

use bytemuck::{Pod, Zeroable};
use nara_asset::image::{AddressMode, SamplerDescriptor};
use nara_core::Mat4;
use nara_render_core::{
    RenderViewId,
    gpu::{RenderPassContext, WgpuRenderError},
};

use super::{
    material::ImageBindings,
    pipeline::Pipelines,
    scene::{Camera, DrawData, LightData, Scene},
    shadows::{self, CASCADE_COUNT, Cascades},
};

pub(super) struct FrameData {
    buffer: wgpu::Buffer,
    views: HashMap<RenderViewId, ViewBindings>,
    lights: Binding,
    pub(super) geometry: wgpu::BindGroup,
}

struct ViewBindings {
    main: Binding,
    shadows: Vec<ShadowLayer>,
}

pub(super) struct ShadowLayer {
    pub(super) matrix: Mat4,
    binding: Binding,
}

impl FrameData {
    pub(super) fn upload(
        context: &mut RenderPassContext<'_>,
        pipelines: &Pipelines,
        scene: &Scene,
        bytes: &mut Vec<u8>,
    ) -> Result<Self, WgpuRenderError> {
        bytes.clear();
        let limits = context.device.limits();
        let uniform_alignment = limits.min_uniform_buffer_offset_alignment as usize;
        let mut views = HashMap::new();
        for view in context.frame.views() {
            if let Some(camera) = view.mapping_3d().and_then(Camera::new) {
                let mut data = scene.view_data(view, camera);
                let mut layers = Vec::new();
                if let Some(cascades) =
                    Cascades::new(scene, camera, shadows::resolution(context.device))
                {
                    cascades.write_view(&mut data, camera);
                    layers.reserve(CASCADE_COUNT);
                    for matrix in cascades.matrices {
                        let binding = append(
                            bytes,
                            bytemuck::bytes_of(&matrix.to_cols_array_2d()),
                            uniform_alignment,
                        )?;
                        layers.push(ShadowLayer { matrix, binding });
                    }
                }
                let main = append(bytes, bytemuck::bytes_of(&data), uniform_alignment)?;
                views.insert(
                    view.id,
                    ViewBindings {
                        main,
                        shadows: layers,
                    },
                );
            }
        }

        let storage_alignment = limits.min_storage_buffer_offset_alignment as usize;
        let mut storage = |data: &[u8]| {
            if data.len() as u64 > limits.max_storage_buffer_binding_size {
                return Err(WgpuRenderError::Capacity("3D storage buffer binding"));
            }
            append(bytes, data, storage_alignment)
        };
        let lights = storage(nonempty(&scene.lights, &LightData::zeroed()))?;
        let draws = storage(nonempty(&scene.draw_data, &DrawData::zeroed()))?;
        let joints = storage(nonempty(&scene.joints, &[[0.0f32; 4]; 4]))?;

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
                entries: &[draws.entry(0, &buffer), joints.entry(1, &buffer)],
            });
        Ok(Self {
            buffer,
            views,
            lights,
            geometry,
        })
    }

    pub(super) fn view(
        &self,
        context: &mut RenderPassContext<'_>,
        pipeline: &Pipelines,
        images: &mut ImageBindings,
        scene: &Scene,
        id: RenderViewId,
        shadow_map: &wgpu::TextureView,
    ) -> Result<wgpu::BindGroup, WgpuRenderError> {
        let binding = self.views.get(&id).ok_or(WgpuRenderError::InvalidTarget(
            "3D view is missing from the frame packet",
        ))?;
        let sky = images.view(
            context,
            scene.views.get(&id).and_then(|sky| sky.image.as_ref()),
        )?;
        let sampler = context.image_sampler(SamplerDescriptor {
            address_mode_u: AddressMode::Repeat,
            ..SamplerDescriptor::LINEAR_CLAMP
        });
        Ok(context
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("nara_3d_view"),
                layout: &pipeline.view_layout,
                entries: &[
                    binding.main.entry(0, &self.buffer),
                    self.lights.entry(1, &self.buffer),
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::TextureView(&sky),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: wgpu::BindingResource::Sampler(&sampler),
                    },
                    wgpu::BindGroupEntry {
                        binding: 4,
                        resource: wgpu::BindingResource::TextureView(shadow_map),
                    },
                    wgpu::BindGroupEntry {
                        binding: 5,
                        resource: wgpu::BindingResource::Sampler(&pipeline.shadow_sampler),
                    },
                ],
            }))
    }

    pub(super) fn shadows(&self, view: RenderViewId) -> &[ShadowLayer] {
        self.views.get(&view).map_or(&[], |view| &view.shadows)
    }

    pub(super) fn shadow_camera(
        &self,
        device: &wgpu::Device,
        pipelines: &Pipelines,
        layer: &ShadowLayer,
    ) -> wgpu::BindGroup {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("nara_3d_shadow_camera"),
            layout: &pipelines.shadow_camera_layout,
            entries: &[layer.binding.entry(6, &self.buffer)],
        })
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
