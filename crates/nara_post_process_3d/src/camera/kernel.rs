mod ssr;
#[cfg(test)]
#[path = "../../tests/unit/webgpu_layouts.rs"]
mod webgpu_layouts;

use std::mem::size_of;

use bytemuck::{Pod, Zeroable};

use nara_render_core::gpu::{
    GpuEpoch, RasterPipeline, RenderPassContext, ViewFrameContext3d, WgpuRenderError,
    begin_color_pass, begin_raster_pass, bind_group, binding, color_attachment,
    sampler_layout_entry, texture_layout_entry,
};

use nara_render_core::gpu::post_process::{BindingCache, HDR_SCENE_FORMAT};

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct CameraUniform {
    projection: [[f32; 4]; 4],
    inverse_projection: [[f32; 4]; 4],
    view_to_prev_clip: [[f32; 4]; 4],
    viewport: [f32; 4],
    bounds: [f32; 4],
    parameters: [f32; 4],
    extra: [f32; 4],
    pub(super) tilt: [f32; 4],
}

impl CameraUniform {
    pub(super) fn new(view: ViewFrameContext3d, parameters: [f32; 4], extra: [f32; 4]) -> Self {
        let rect = view.viewport;
        Self {
            projection: view.projection.to_cols_array_2d(),
            inverse_projection: view.projection.inverse().to_cols_array_2d(),
            view_to_prev_clip: view.view_to_prev_clip.to_cols_array_2d(),
            viewport: [
                rect.physical_x,
                rect.physical_y,
                rect.physical_width,
                rect.physical_height,
            ]
            .map(|pixel| pixel as f32),
            bounds: view.scene_color_bounds.to_array(),
            parameters,
            extra,
            tilt: [0.0; 4],
        }
    }

    // Keep the portable group 0 ABI. SSR leaves tilt and extra.zw unused. A
    // stereographic quaternion fits in three lanes without losing precision at 180°.
    pub(super) fn set_ssr_pose(&mut self, pose: nara_core::Mat4, origin: nara_core::Vec3) {
        let (scale, rotation, _) = pose.to_scale_rotation_translation();
        let rotation = rotation.normalize();
        let q = if rotation.w < 0.0 {
            -rotation
        } else {
            rotation
        };
        let p = q.xyz() / (1.0 + q.w);
        self.tilt = origin.extend(p.z).to_array();
        self.extra[2..].copy_from_slice(&[p.x, p.y]);
        // Both signs of zero disable virtual history in the portable march.
        self.extra[1] = self.extra[1].copysign(scale.x);
    }

    pub(super) fn scissor(&self) -> [u32; 4] {
        self.viewport.map(|pixel| pixel as u32)
    }
}

#[derive(Clone, Copy)]
pub(super) enum Kernel {
    Taa,
    MotionBlur,
    DepthOfField,
    Ssr,
}

impl Kernel {
    const fn entries(self) -> (&'static str, Option<(&'static str, wgpu::TextureFormat)>) {
        match self {
            Self::Taa => ("fs_taa", Some(("fs_sharpen", HDR_SCENE_FORMAT))),
            Self::MotionBlur => (
                "fs_motion_blur",
                Some(("fs_motion_tiles", wgpu::TextureFormat::Rg16Float)),
            ),
            Self::DepthOfField => ("fs_depth_of_field", None),
            Self::Ssr => ("fs_ssr", None),
        }
    }
}

pub(super) struct NativeKernel {
    kind: Kernel,
    device: Option<DeviceKernel>,
    frame: u64,
    used: u64,
}

impl NativeKernel {
    pub(super) const fn new(kind: Kernel) -> Self {
        Self {
            kind,
            device: None,
            frame: 0,
            used: 0,
        }
    }

    pub(super) fn begin_frame(&mut self) {
        self.frame = self.frame.saturating_add(1);
        self.used = 0;
        if let Some(device) = &mut self.device {
            device.bindings.prune(self.frame);
            if let Some(ssr) = &mut device.ssr {
                ssr.begin_frame(self.frame);
            }
        }
    }

    pub(super) fn clear(&mut self) {
        self.device = None;
    }

    pub(super) fn upload(
        &mut self,
        context: &mut RenderPassContext<'_>,
        uniform: &CameraUniform,
    ) -> Result<CameraDraw<'_>, WgpuRenderError> {
        if self
            .device
            .as_ref()
            .is_some_and(|device| device.epoch != context.epoch)
        {
            self.clear();
        }
        if self.device.is_none() {
            self.device = Some(DeviceKernel::new(context, self.kind)?);
        }
        let device = self.device.as_mut().expect("initialized camera kernel");
        // Queue writes precede every encoded pass. Give each invocation, including those on
        // later image targets, its own aligned range until the renderer submits the frame.
        let offset = self.used * device.stride;
        let end = offset + device.stride;
        let limits = context.device.limits();
        let dynamic_offset = u32::try_from(offset)
            .map_err(|_| WgpuRenderError::Capacity("camera post uniform offsets"))?;
        if end > limits.max_buffer_size {
            return Err(WgpuRenderError::Capacity("camera post uniform buffer"));
        }
        let stamp = context.frame.presentation_stamp();
        if device
            .uniforms
            .stage_capacity(&mut context.uploads(), stamp, end, None)?
        {
            // Scratch offsets belong to this recording only. Recorded groups retain earlier pages.
            device.uniforms.finish_staged(stamp, true, None, |_| {});
            device.bindings.clear();
            if let Some(ssr) = &mut device.ssr {
                ssr.clear_bindings();
            }
        }
        context.uploads().write_buffer(
            device
                .uniforms
                .buffer()
                .ok_or(WgpuRenderError::Capacity("camera uniforms"))?,
            offset,
            bytemuck::bytes_of(uniform),
        );
        self.used += 1;
        Ok(CameraDraw {
            device,
            frame: self.frame,
            dynamic_offset,
        })
    }
}

struct DeviceKernel {
    epoch: GpuEpoch,
    stride: u64,
    uniforms: nara_render_core::gpu::ResidentBuffer,
    sampler: wgpu::Sampler,
    layout: wgpu::BindGroupLayout,
    pipeline: wgpu::RenderPipeline,
    secondary: Option<wgpu::RenderPipeline>,
    dof: Option<[wgpu::RenderPipeline; 2]>,
    bindings: BindingCache<[Option<wgpu::TextureView>; 6], wgpu::BindGroup>,
    ssr: Option<ssr::SsrKernel>,
}

const UNIFORM_SIZE: Option<wgpu::BufferSize> =
    wgpu::BufferSize::new(size_of::<CameraUniform>() as u64);

fn input_layout(stages: wgpu::ShaderStages) -> [wgpu::BindGroupLayoutEntry; 7] {
    [
        wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: stages,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: true,
                min_binding_size: UNIFORM_SIZE,
            },
            count: None,
        },
        texture_layout_entry(1),
        sampler_layout_entry(2),
        wgpu::BindGroupLayoutEntry {
            binding: 3,
            visibility: stages,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Depth,
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        },
        texture_layout_entry(4),
        texture_layout_entry(5),
        texture_layout_entry(6),
    ]
    .map(|mut entry| {
        entry.visibility = stages;
        entry
    })
}

const DOF_FORMATS: [wgpu::TextureFormat; 3] = [
    HDR_SCENE_FORMAT,
    HDR_SCENE_FORMAT,
    wgpu::TextureFormat::Rg16Float,
];

fn raster_entries(kind: Kernel) -> Vec<wgpu::BindGroupLayoutEntry> {
    let mut entries = input_layout(wgpu::ShaderStages::FRAGMENT).to_vec();
    if matches!(kind, Kernel::Ssr) {
        entries.push(texture_layout_entry(7));
    }
    entries
}

impl DeviceKernel {
    fn new(context: &mut RenderPassContext<'_>, kind: Kernel) -> Result<Self, WgpuRenderError> {
        let device = context.device;
        let stride = (size_of::<CameraUniform>() as u64).next_multiple_of(u64::from(
            device.limits().min_uniform_buffer_offset_alignment,
        ));
        let uniforms = nara_render_core::gpu::ResidentBuffer::new(
            "nara_camera_post_uniforms",
            wgpu::BufferUsages::UNIFORM,
        )?;
        let entries = raster_entries(kind);
        let (entry, secondary) = kind.entries();
        let admit = |label, colors: &[wgpu::TextureFormat]| {
            nara_render_core::gpu::PipelineTarget::Raster {
                colors,
                samples: 1,
                depth: None,
                vertex_buffers: 0,
            }
            .admit(context.gpu_context(), label, &[&entries])
        };
        admit(entry, &[HDR_SCENE_FORMAT])?;
        if let Some((label, format)) = secondary {
            admit(label, &[format])?;
        }
        if matches!(kind, Kernel::DepthOfField) {
            admit("fs_dof_prefilter", &DOF_FORMATS)?;
            admit("fs_dof_gather", &DOF_FORMATS[..2])?;
        }
        if matches!(kind, Kernel::Ssr) {
            nara_render_core::gpu::PipelineTarget::admit_compute(
                context.gpu_context(),
                "nara_ssr",
                &[&ssr::ssr_layout_entries()],
                crate::builtin::SSR_CS_SSR_WORKGROUP_SIZE,
                16,
            )?;
        }
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_camera_post"),
            entries: &entries,
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("nara_camera_post"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline_cache = context.pipeline_cache();
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nara_camera_post"),
            source: wgpu::ShaderSource::Wgsl(crate::builtin::CAMERA_POST().into()),
        });
        let pipeline = |entry, format: wgpu::TextureFormat| {
            RasterPipeline {
                vertex: (&shader, "vs_main"),
                layout: Some(&pipeline_layout),
                cache: pipeline_cache,
                ..RasterPipeline::fullscreen(entry, &shader, entry, &[Some(format.into())])
            }
            .create(device)
        };
        Ok(Self {
            epoch: context.epoch,
            stride,
            uniforms,
            sampler: device.create_sampler(&wgpu::SamplerDescriptor {
                label: Some("nara_camera_post_linear"),
                min_filter: wgpu::FilterMode::Linear,
                mag_filter: wgpu::FilterMode::Linear,
                ..Default::default()
            }),
            layout,
            pipeline: pipeline(entry, HDR_SCENE_FORMAT),
            secondary: secondary.map(|(entry, format)| pipeline(entry, format)),
            dof: matches!(kind, Kernel::DepthOfField).then(|| {
                let targets = DOF_FORMATS.map(|format| Some(format.into()));
                [("fs_dof_prefilter", 3), ("fs_dof_gather", 2)].map(|(entry, count)| {
                    RasterPipeline {
                        vertex: (&shader, "vs_main"),
                        layout: Some(&pipeline_layout),
                        cache: pipeline_cache,
                        ..RasterPipeline::fullscreen(entry, &shader, entry, &targets[..count])
                    }
                    .create(device)
                })
            }),
            bindings: BindingCache::default(),
            ssr: matches!(kind, Kernel::Ssr).then(|| ssr::SsrKernel::new(device, pipeline_cache)),
        })
    }
}

pub(super) struct CameraDraw<'a> {
    device: &'a mut DeviceKernel,
    frame: u64,
    dynamic_offset: u32,
}

impl CameraDraw<'_> {
    fn bindings<const N: usize>(
        &mut self,
        context: &mut RenderPassContext<'_>,
        textures: [&wgpu::TextureView; N],
    ) -> wgpu::BindGroup {
        let device = &mut self.device;
        debug_assert_eq!(N, if device.ssr.is_some() { 6 } else { 5 });
        let key = std::array::from_fn(|i| textures.get(i).copied().cloned());
        device
            .bindings
            .get_or_create(&key, self.frame, || {
                context.record_post_process_bind_group_creation();
                bind_group(
                    context.device,
                    "nara_camera_post",
                    &device.layout,
                    &[
                        binding(
                            0,
                            wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                                buffer: device.uniforms.buffer().expect("uploaded camera uniform"),
                                offset: 0,
                                size: UNIFORM_SIZE,
                            }),
                        ),
                        binding(1, wgpu::BindingResource::TextureView(textures[0])),
                        binding(2, wgpu::BindingResource::Sampler(&device.sampler)),
                        binding(3, wgpu::BindingResource::TextureView(textures[1])),
                        binding(4, wgpu::BindingResource::TextureView(textures[2])),
                        binding(5, wgpu::BindingResource::TextureView(textures[3])),
                        binding(6, wgpu::BindingResource::TextureView(textures[4])),
                        binding(7, wgpu::BindingResource::TextureView(textures[N - 1])),
                    ][..N + 2],
                )
            })
            .clone()
    }

    pub(super) fn draw_layers<const N: usize>(
        &mut self,
        context: &mut RenderPassContext<'_>,
        targets: [&wgpu::TextureView; N],
        textures: [&wgpu::TextureView; 5],
    ) {
        let group = self.bindings(context, textures);
        let attachments = targets.map(|target| {
            color_attachment(target, wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT), None)
        });
        let mut pass = begin_raster_pass(context.encoder, "nara_dof_layers", &attachments, None);
        pass.set_pipeline(&self.device.dof.as_ref().expect("DoF layers")[3 - N]);
        pass.set_bind_group(0, &group, &[self.dynamic_offset]);
        pass.draw(0..3, 0..1);
        drop(pass);
        context.record_draw_calls(1);
    }

    pub(super) fn draw<const N: usize>(
        &mut self,
        context: &mut RenderPassContext<'_>,
        secondary: bool,
        (target, [x, y, width, height], coverage): (&wgpu::TextureView, [u32; 4], crate::Coverage),
        textures: [&wgpu::TextureView; N],
    ) {
        let group = self.bindings(context, textures);
        let device = &self.device;
        let pipeline = if secondary {
            device.secondary.as_ref().expect("secondary camera kernel")
        } else {
            &device.pipeline
        };
        let mut pass =
            begin_color_pass(context.encoder, target, "nara_camera_post", coverage.load());
        pass.set_scissor_rect(x, y, width, height);
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &group, &[self.dynamic_offset]);
        pass.draw(0..3, 0..1);
        drop(pass);
        context.record_draw_calls(1);
    }
}
