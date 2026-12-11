use std::mem::size_of;

use crate::{
    gpu::{GraphPass, RenderPassContext, View3dMetadata, WgpuRenderError, texture_layout_entry},
    shader::{POST_VIEW_BINDING, POST_VIEW_SIZE, PostProcessSceneInputs, PostProcessSceneTexture},
};

use super::{LABEL, binding, buffer_layout};
use crate::gpu::post_process::{DEPTH_LABEL, NORMAL_LABEL, VELOCITY_LABEL};

const VIEW_SIZE: Option<wgpu::BufferSize> = wgpu::BufferSize::new(POST_VIEW_SIZE as u64);

#[derive(Default)]
pub(super) struct SceneInputs {
    pub(super) inputs: PostProcessSceneInputs,
    pub(super) labels: Vec<&'static str>,
}

impl SceneInputs {
    pub(super) fn enable_texture(&mut self, texture: PostProcessSceneTexture) {
        self.inputs.textures[texture as usize] = true;
        self.labels.clear();
        self.labels
            .extend(self.inputs.textures().map(|texture| match texture {
                PostProcessSceneTexture::Depth => DEPTH_LABEL,
                PostProcessSceneTexture::Normals => NORMAL_LABEL,
                PostProcessSceneTexture::Velocity => VELOCITY_LABEL,
            }));
    }

    pub(super) fn validate(
        &self,
        declared: PostProcessSceneInputs,
        device: &wgpu::Device,
    ) -> Result<(), WgpuRenderError> {
        if declared != self.inputs {
            return Err(WgpuRenderError::Validation(format!(
                "custom post-process shader declares scene inputs {:?}, pass enables {:?} (textures ordered depth, normals, velocity)",
                declared, self.inputs,
            )));
        }
        let limits = device.limits();
        if self.inputs.view_uniform
            && (limits.max_bindings_per_bind_group <= POST_VIEW_BINDING
                || limits.max_uniform_buffer_binding_size < u64::from(POST_VIEW_SIZE)
                || limits.max_uniform_buffers_per_shader_stage == 0)
        {
            return Err(WgpuRenderError::Capacity(
                "custom post-process view uniform",
            ));
        }
        if self
            .inputs
            .textures()
            .any(|texture| texture.binding() >= limits.max_bindings_per_bind_group)
            || self.inputs.textures().count() as u32 + 1
                > limits.max_sampled_textures_per_shader_stage
        {
            return Err(WgpuRenderError::Capacity(
                "custom post-process scene textures",
            ));
        }
        Ok(())
    }

    pub(super) fn bindings(
        &self,
        context: &mut RenderPassContext<'_>,
        pass: GraphPass<'_>,
    ) -> Result<Option<SceneBindings>, WgpuRenderError> {
        let mut bindings = SceneBindings::default();
        if self.inputs.view_uniform {
            let Some(metadata) = context
                .active_view_id()
                .and_then(|view| context.view_3d_metadata(view))
            else {
                return Ok(None);
            };
            let uniform = ViewUniform::from(metadata);
            // The frame ring records an ordered copy and keeps inputs distinct across views.
            bindings.view_uniform = Some(context.upload_buffer(
                LABEL,
                wgpu::BufferUsages::UNIFORM,
                bytemuck::bytes_of(&uniform),
            )?);
        }
        for (index, texture) in self.inputs.textures().enumerate() {
            bindings.textures[texture as usize] = Some(pass.read(index + 1)?.target.view.clone());
        }
        Ok(Some(bindings))
    }
}

pub(super) fn append_layout(
    entries: &mut Vec<wgpu::BindGroupLayoutEntry>,
    inputs: PostProcessSceneInputs,
) {
    for texture in inputs.textures() {
        let entry = texture_layout_entry(texture.binding());
        entries.push(match texture {
            PostProcessSceneTexture::Depth => wgpu::BindGroupLayoutEntry {
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Depth,
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                ..entry
            },
            PostProcessSceneTexture::Normals | PostProcessSceneTexture::Velocity => entry,
        });
    }
    if inputs.view_uniform {
        entries.push(buffer_layout(
            POST_VIEW_BINDING,
            wgpu::BufferBindingType::Uniform,
            VIEW_SIZE,
        ));
    }
}

#[derive(Clone, Default, PartialEq, Eq, Hash)]
pub(super) struct SceneBindings {
    textures: [Option<wgpu::TextureView>; 3],
    view_uniform: Option<wgpu::Buffer>,
}

impl SceneBindings {
    pub(super) fn append_entries<'a>(&'a self, entries: &mut Vec<wgpu::BindGroupEntry<'a>>) {
        for (texture, view) in PostProcessSceneTexture::ALL.into_iter().zip(&self.textures) {
            if let Some(view) = view {
                entries.push(binding(
                    texture.binding(),
                    wgpu::BindingResource::TextureView(view),
                ));
            }
        }
        if let Some(buffer) = &self.view_uniform {
            entries.push(binding(
                POST_VIEW_BINDING,
                wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer,
                    offset: 0,
                    size: VIEW_SIZE,
                }),
            ));
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct ViewUniform {
    inv_view_proj: [[f32; 4]; 4],
    projection_params: [f32; 4],
    camera_position: [f32; 3],
    time_seconds: f32,
    sun_direction: [f32; 3],
    _padding: f32,
    viewport_rect: [u32; 4],
}

const _: () = assert!(size_of::<ViewUniform>() == POST_VIEW_SIZE as usize);

impl From<&View3dMetadata> for ViewUniform {
    fn from(metadata: &View3dMetadata) -> Self {
        let projection = metadata.projection;
        let viewport = metadata.viewport;
        Self {
            inv_view_proj: metadata.inv_view_proj.to_cols_array_2d(),
            projection_params: [
                projection.z_axis.z,
                projection.w_axis.z,
                projection.z_axis.w,
                projection.w_axis.w,
            ],
            camera_position: metadata.camera_position.to_array(),
            time_seconds: metadata.temporal.time_seconds,
            sun_direction: metadata.sun_direction.to_array(),
            _padding: 0.0,
            viewport_rect: [
                viewport.physical_x,
                viewport.physical_y,
                viewport.physical_width,
                viewport.physical_height,
            ],
        }
    }
}
