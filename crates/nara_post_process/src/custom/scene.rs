use std::{mem::size_of, sync::OnceLock};

use nara_app::VirtualTime;
use nara_asset::image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat};
use nara_core::{Mat4, Vec4};

use nara_render_core::{
    ViewMapping2d, ViewportRect,
    gpu::{
        GpuAllocationId, GraphPass, ImageMipDemand, PhysicalImageRevision, RenderPassContext,
        ViewFrameContext3d, WgpuRenderError,
        post_process::{DEPTH_LABEL, NORMAL_LABEL, VELOCITY_LABEL},
        texture_layout_entry,
    },
    shader::{POST_VIEW_BINDING, POST_VIEW_SIZE, PostProcessSceneInputs, PostProcessSceneTexture},
};

use super::{LABEL, binding, buffer_layout};

const VIEW_SIZE: Option<wgpu::BufferSize> = wgpu::BufferSize::new(POST_VIEW_SIZE as u64);

pub(super) fn labels(inputs: PostProcessSceneInputs) -> &'static [&'static str] {
    match inputs.textures {
        [false, false, false] => &[],
        [true, false, false] => &[DEPTH_LABEL],
        [false, true, false] => &[NORMAL_LABEL],
        [false, false, true] => &[VELOCITY_LABEL],
        [true, true, false] => &[DEPTH_LABEL, NORMAL_LABEL],
        [true, false, true] => &[DEPTH_LABEL, VELOCITY_LABEL],
        [false, true, true] => &[NORMAL_LABEL, VELOCITY_LABEL],
        [true, true, true] => &[DEPTH_LABEL, NORMAL_LABEL, VELOCITY_LABEL],
    }
}

pub(super) fn validate(
    inputs: PostProcessSceneInputs,
    device: &wgpu::Device,
) -> Result<(), WgpuRenderError> {
    let limits = device.limits();
    if inputs.view_uniform
        && (limits.max_bindings_per_bind_group <= POST_VIEW_BINDING
            || limits.max_uniform_buffer_binding_size < u64::from(POST_VIEW_SIZE)
            || limits.max_uniform_buffers_per_shader_stage == 0)
    {
        return Err(WgpuRenderError::Capacity(
            "custom post-process view uniform",
        ));
    }
    let scene_texture_count = inputs.textures().count() as u32;
    let user_texture_count = inputs.user_texture_slots().count() as u32;
    if inputs
        .textures()
        .any(|texture| texture.binding() >= limits.max_bindings_per_bind_group)
        || scene_texture_count + 1 > limits.max_sampled_textures_per_shader_stage
    {
        return Err(WgpuRenderError::Capacity(
            "custom post-process scene textures",
        ));
    }
    if inputs
        .user_texture_slots()
        .any(|(_, binding)| binding >= limits.max_bindings_per_bind_group)
        || scene_texture_count + user_texture_count + 1
            > limits.max_sampled_textures_per_shader_stage
    {
        return Err(WgpuRenderError::Capacity(
            "custom post-process user textures",
        ));
    }
    Ok(())
}

pub(super) fn fallback_white_image() -> &'static ImageAsset {
    static WHITE: OnceLock<ImageAsset> = OnceLock::new();
    WHITE.get_or_init(|| {
        ImageAsset::new(
            ImageExtent::new(1, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            vec![255, 255, 255, 255],
        )
        .expect("1x1 linear RGBA8 white fallback image is valid")
    })
}

pub(super) fn bindings(
    inputs: PostProcessSceneInputs,
    user_images: &[Option<ImageAsset>; 2],
    context: &mut RenderPassContext<'_>,
    pass: GraphPass<'_>,
) -> Result<SceneBindings, WgpuRenderError> {
    let mut bindings = SceneBindings::default();
    if inputs.view_uniform {
        let view = context.active_view().ok_or(WgpuRenderError::InvalidTarget(
            "fullscreen view uniform requires a camera-scoped pass",
        ))?;
        let uniform = if let Some(mapping) = view.mapping_2d() {
            ViewUniform::from_2d(mapping, view.viewport, context.frame.virtual_time())
        } else {
            let metadata =
                context
                    .view_frame_context_3d(view.id)
                    .ok_or(WgpuRenderError::InvalidTarget(
                        "3D view pass did not publish fullscreen view metadata",
                    ))?;
            ViewUniform::from(metadata)
        };
        // The frame ring records an ordered copy and keeps inputs distinct across views.
        bindings.view_uniform = Some(context.upload_buffer_with_allocation(
            LABEL,
            wgpu::BufferUsages::UNIFORM,
            bytemuck::bytes_of(&uniform),
        )?);
    }
    for (index, texture) in inputs.textures().enumerate() {
        let resource = pass.read(index + 1)?;
        let allocation = resource
            .allocation_id
            .ok_or(WgpuRenderError::InvalidTarget(
                "fullscreen scene input is not pooled",
            ))?;
        bindings.textures[texture as usize] = Some((resource.target.view.clone(), allocation));
    }
    for (slot, _) in inputs.user_texture_slots() {
        let image = if let Some(image) = user_images[slot].as_ref() {
            context.submit_mip_demand(ImageMipDemand::pinned(image.content_hash()));
            image
        } else {
            fallback_white_image()
        };
        bindings.user_textures[slot] = Some(context.sampled_image_with_residency(image)?);
    }
    Ok(bindings)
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
    for (_, binding) in inputs.user_texture_slots() {
        entries.push(texture_layout_entry(binding));
    }
}

#[derive(Default)]
pub(super) struct SceneBindings {
    textures: [Option<(wgpu::TextureView, GpuAllocationId)>; 3],
    view_uniform: Option<(wgpu::Buffer, GpuAllocationId)>,
    user_textures: [Option<(wgpu::TextureView, GpuAllocationId, PhysicalImageRevision)>; 2],
}

impl SceneBindings {
    pub(super) fn allocations(&self) -> [Option<GpuAllocationId>; 4] {
        let [depth, normal, velocity] = self
            .textures
            .each_ref()
            .map(|texture| texture.as_ref().map(|(_, id)| *id));
        [
            depth,
            normal,
            velocity,
            self.view_uniform.as_ref().map(|(_, id)| *id),
        ]
    }

    pub(super) fn user_residency(
        &self,
    ) -> [(Option<GpuAllocationId>, Option<PhysicalImageRevision>); 2] {
        self.user_textures.each_ref().map(|slot| {
            slot.as_ref()
                .map_or((None, None), |(_, id, rev)| (Some(*id), Some(*rev)))
        })
    }

    pub(super) fn append_entries<'a>(&'a self, entries: &mut Vec<wgpu::BindGroupEntry<'a>>) {
        for (texture, view) in PostProcessSceneTexture::ALL.into_iter().zip(&self.textures) {
            if let Some((view, _)) = view {
                entries.push(binding(
                    texture.binding(),
                    wgpu::BindingResource::TextureView(view),
                ));
            }
        }
        if let Some((buffer, _)) = &self.view_uniform {
            entries.push(binding(
                POST_VIEW_BINDING,
                wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer,
                    offset: 0,
                    size: VIEW_SIZE,
                }),
            ));
        }
        for (binding_index, slot) in PostProcessSceneInputs::USER_TEXTURE_BINDINGS
            .into_iter()
            .zip(&self.user_textures)
        {
            if let Some((view, _, _)) = slot {
                entries.push(binding(
                    binding_index,
                    wgpu::BindingResource::TextureView(view),
                ));
            }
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

impl ViewUniform {
    fn from_2d(mapping: ViewMapping2d, viewport: ViewportRect, time: Option<VirtualTime>) -> Self {
        let inverse = mapping.clip_to_world_matrix();
        let affine_xy = |column: nara_core::Vec3, w| column.truncate().extend(0.0).extend(w);
        let inv_view_proj = Mat4::from_cols(
            affine_xy(inverse.x_axis, 0.0),
            affine_xy(inverse.y_axis, 0.0),
            Vec4::Z,
            affine_xy(inverse.z_axis, 1.0),
        );
        Self {
            inv_view_proj: inv_view_proj.to_cols_array_2d(),
            projection_params: [1.0, 0.0, 0.0, 1.0],
            camera_position: inverse.z_axis.truncate().extend(0.0).to_array(),
            time_seconds: time.map_or(0.0, |time| time.elapsed_seconds() as f32),
            sun_direction: [0.0; 3],
            _padding: 0.0,
            viewport_rect: physical_rect(viewport),
        }
    }
}

fn physical_rect(viewport: ViewportRect) -> [u32; 4] {
    [
        viewport.physical_x,
        viewport.physical_y,
        viewport.physical_width,
        viewport.physical_height,
    ]
}

impl From<&ViewFrameContext3d> for ViewUniform {
    fn from(metadata: &ViewFrameContext3d) -> Self {
        let projection = metadata.projection;
        Self {
            inv_view_proj: metadata.inv_view_proj.to_cols_array_2d(),
            projection_params: [
                projection.z_axis.z,
                projection.w_axis.z,
                projection.z_axis.w,
                projection.w_axis.w,
            ],
            camera_position: metadata.camera_position.to_array(),
            time_seconds: metadata.temporal.time_seconds as f32,
            sun_direction: metadata.sun_direction.to_array(),
            _padding: 0.0,
            viewport_rect: physical_rect(metadata.viewport),
        }
    }
}
