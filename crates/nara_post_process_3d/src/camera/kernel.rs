pub(super) mod reconstruction;
mod ssr;
#[cfg(test)]
#[path = "../../tests/unit/webgpu_layouts.rs"]
mod webgpu_layouts;

use std::mem::size_of;

use bytemuck::{Pod, Zeroable};

use nara_render_core::gpu::{
    GpuAllocationId, GpuContext, GpuEpoch, MeteredAllocation, PipelineTarget, RasterPipeline,
    RenderPassContext, ViewFrameContext3d, WgpuRenderError, begin_color_pass, begin_raster_pass,
    bind_group, binding, color_attachment, post_process::HDR_SCENE_FORMAT, sampler_layout_entry,
    texture_layout_entry,
};

pub(super) use crate::multi_pass::TextureBinding as CameraTexture;
use crate::multi_pass::{TextureBindings, texture_group};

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
    pub(super) geometry: nara_render_core::gpu::RegionUniform,
    pub(super) previous: nara_render_core::gpu::RegionUniform,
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
            geometry: Zeroable::zeroed(),
            previous: Zeroable::zeroed(),
        }
    }

    // Keep the portable group 0 ABI. SSR leaves tilt and extra.zw unused. A
    // stereographic quaternion fits in three lanes without losing precision at 180°.
    #[must_use]
    pub(super) fn set_ssr_pose(&mut self, pose: nara_core::Mat4, origin: nara_core::Vec3) -> bool {
        // Decomposition asserts on projective, singular and degenerate inputs. Validate
        // the normalized basis before converting it, including mirrored camera parity.
        if !origin.is_finite()
            || !pose.is_finite()
            || !pose.row(3).abs_diff_eq(nara_core::Vec4::W, 1e-6)
        {
            return false;
        }
        let determinant = pose.determinant();
        if !determinant.is_finite() || determinant == 0.0 {
            return false;
        }
        let [x, y, z] =
            [pose.x_axis, pose.y_axis, pose.z_axis].map(|axis| axis.truncate().normalize_or_zero());
        let parity = x.cross(y).dot(z);
        if !x.is_normalized()
            || !y.is_normalized()
            || !z.is_normalized()
            || (parity.abs() - 1.0).abs() > 1e-5
        {
            return false;
        }
        let rotation = nara_core::Quat::from_rotation_axes(x * parity.signum(), y, z).normalize();
        let q = if rotation.w < 0.0 {
            -rotation
        } else {
            rotation
        };
        let p = q.xyz() / (1.0 + q.w);
        self.tilt = origin.extend(p.z).to_array();
        self.extra[2..].copy_from_slice(&[p.x, p.y]);
        // Both signs of zero disable virtual history in the portable march.
        self.extra[1] = self.extra[1].copysign(parity);
        true
    }

    pub(super) fn map_geometry(
        &mut self,
        context: &RenderPassContext<'_>,
        view: &ViewFrameContext3d,
    ) -> Result<(), WgpuRenderError> {
        self.geometry = crate::geometry_uniform(context, view)?;
        Ok(())
    }
    pub(super) fn scissor(&self) -> [u32; 4] {
        self.viewport.map(|pixel| pixel as u32)
    }
}

#[derive(Clone, Copy)]
pub(super) enum Kernel {
    Rcas,
    MotionBlur,
    DepthOfField,
    Ssr,
}

impl Kernel {
    const fn entries(self) -> (&'static str, Option<(&'static str, wgpu::TextureFormat)>) {
        match self {
            Self::Rcas => ("fs_sharpen", None),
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
    uniforms: UniformPages,
}

// Queue writes precede every encoded pass. Each invocation gets a distinct aligned
// range, and growth keeps all earlier allocation owners alive until frame settlement.
struct UniformPages<T = MeteredAllocation<wgpu::Buffer>> {
    current: Option<T>,
    earlier: Vec<T>,
    offset: u64,
}

impl<T> UniformPages<T> {
    const EMPTY: Self = Self {
        current: None,
        earlier: Vec::new(),
        offset: 0,
    };

    fn grow(&mut self, page: T) {
        if let Some(old) = self.current.replace(page) {
            self.earlier.push(old);
        }
    }

    fn reset(&mut self) {
        self.earlier.clear();
        self.offset = 0;
    }
}

impl UniformPages {
    fn upload(
        &mut self,
        context: &mut RenderPassContext<'_>,
        stride: u64,
        uniform: &CameraUniform,
    ) -> Result<UniformSlice<'_>, WgpuRenderError> {
        let dynamic_offset = u32::try_from(self.offset)
            .map_err(|_| WgpuRenderError::Capacity("camera post uniform offsets"))?;
        let end = self.offset + stride;
        let limit = context.device.limits().max_buffer_size;
        if end > limit {
            return Err(WgpuRenderError::Capacity("camera post uniform buffer"));
        }
        if self.current.as_ref().is_none_or(|page| page.bytes() < end) {
            let page = context.uploads().create_buffer(
                &wgpu::BufferDescriptor {
                    label: Some("nara_camera_post_uniforms"),
                    size: end.next_power_of_two().min(limit),
                    usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                },
                None,
            )?;
            self.grow(page);
        }
        let page = self
            .current
            .as_ref()
            .ok_or(WgpuRenderError::Capacity("camera uniforms"))?;
        let buffer = page.get(context.epoch)?;
        context
            .uploads()
            .write_buffer(buffer, self.offset, bytemuck::bytes_of(uniform));
        self.offset = end;
        Ok(UniformSlice {
            buffer,
            id: page.id(),
            dynamic_offset,
        })
    }
}

struct UniformSlice<'a> {
    buffer: &'a wgpu::Buffer,
    id: GpuAllocationId,
    dynamic_offset: u32,
}

impl NativeKernel {
    pub(super) const fn new(kind: Kernel) -> Self {
        Self {
            kind,
            device: None,
            uniforms: UniformPages::EMPTY,
        }
    }

    pub(super) fn begin_planning(&mut self) {
        if let Some(device) = &mut self.device
            && let Some(ssr) = &mut device.ssr
        {
            ssr.begin_planning();
        }
    }

    pub(super) fn begin_frame(&mut self) {
        self.uniforms.reset();
        if let Some(device) = &mut self.device {
            device.bindings.begin_frame();
            if let Some(ssr) = &mut device.ssr {
                ssr.begin_frame();
            }
        }
    }

    pub(super) fn abort_frame(&mut self) {
        self.uniforms.reset();
        if let Some(device) = &mut self.device {
            device.bindings.clear();
            if let Some(ssr) = &mut device.ssr {
                ssr.abort_frame();
            }
        }
    }

    pub(super) fn clear(&mut self) {
        self.device = None;
        self.uniforms = UniformPages::EMPTY;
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
        let device = match &mut self.device {
            Some(device) => device,
            slot @ None => slot.insert(DeviceKernel::new(context, self.kind)?),
        };
        let uniform = self.uniforms.upload(context, device.stride, uniform)?;
        Ok(CameraDraw { device, uniform })
    }
}

struct DeviceKernel {
    epoch: GpuEpoch,
    stride: u64,
    sampler: wgpu::Sampler,
    layout: wgpu::BindGroupLayout,
    pipeline: wgpu::RenderPipeline,
    secondary: Option<wgpu::RenderPipeline>,
    dof: Option<[wgpu::RenderPipeline; 2]>,
    bindings: TextureBindings,
    ssr: Option<ssr::SsrKernel>,
}

const UNIFORM_SIZE: Option<wgpu::BufferSize> =
    wgpu::BufferSize::new(size_of::<CameraUniform>() as u64);

// Group 0 has seven shared bindings. SSR adds the history or reflection texture at 7.
const RASTER_LAYOUT: [wgpu::BindGroupLayoutEntry; 8] = [
    wgpu::BindGroupLayoutEntry {
        binding: 0,
        visibility: wgpu::ShaderStages::FRAGMENT,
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
        visibility: wgpu::ShaderStages::FRAGMENT,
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
    texture_layout_entry(7),
];

const DOF_FORMATS: [wgpu::TextureFormat; 3] = [
    HDR_SCENE_FORMAT,
    HDR_SCENE_FORMAT,
    wgpu::TextureFormat::Rg16Float,
];

fn raster_entries(kind: Kernel) -> &'static [wgpu::BindGroupLayoutEntry] {
    match kind {
        Kernel::Ssr => &RASTER_LAYOUT,
        Kernel::Rcas => &RASTER_LAYOUT[..3],
        _ => &RASTER_LAYOUT[..7],
    }
}

impl Kernel {
    pub(super) fn supports(self, gpu: &GpuContext) -> bool {
        self.admit(gpu).is_ok()
    }

    fn admit(self, gpu: &GpuContext) -> Result<(), WgpuRenderError> {
        let (entry, secondary) = self.entries();
        let admit = |label, colors: &[wgpu::TextureFormat]| {
            PipelineTarget::Raster {
                colors,
                samples: 1,
                depth: None,
                vertex_buffers: 0,
            }
            .admit(gpu, label, &[raster_entries(self)])
        };
        admit(entry, &[HDR_SCENE_FORMAT])?;
        if let Some((label, format)) = secondary {
            admit(label, &[format])?;
        }
        if matches!(self, Kernel::DepthOfField) {
            admit("fs_dof_prefilter", &DOF_FORMATS)?;
            admit("fs_dof_gather", &DOF_FORMATS[..2])?;
        }
        if matches!(self, Kernel::Ssr) {
            PipelineTarget::admit_compute(
                gpu,
                "nara_ssr",
                &[&ssr::ssr_layout_entries()],
                crate::builtin::SSR_CS_SSR_WORKGROUP_SIZE,
                16,
            )?;
        }
        Ok(())
    }
}

impl DeviceKernel {
    fn new(context: &mut RenderPassContext<'_>, kind: Kernel) -> Result<Self, WgpuRenderError> {
        kind.admit(context.gpu_context())?;
        let device = context.device;
        let stride = (size_of::<CameraUniform>() as u64).next_multiple_of(u64::from(
            device.limits().min_uniform_buffer_offset_alignment,
        ));
        let (entry, secondary) = kind.entries();
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_camera_post"),
            entries: raster_entries(kind),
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
            bindings: TextureBindings::default(),
            ssr: matches!(kind, Kernel::Ssr).then(|| ssr::SsrKernel::new(device, pipeline_cache)),
        })
    }
}

pub(super) struct CameraDraw<'a> {
    device: &'a mut DeviceKernel,
    uniform: UniformSlice<'a>,
}

impl UniformSlice<'_> {
    fn group(
        &self,
        context: &mut RenderPassContext<'_>,
        cache: &mut TextureBindings,
        label: &'static str,
        layout: &wgpu::BindGroupLayout,
        sampler: &wgpu::Sampler,
        textures: &[CameraTexture<'_>],
    ) -> wgpu::BindGroup {
        texture_group(cache, self.id, textures, || {
            use wgpu::BindingResource::{Buffer, Sampler, TextureView};
            let entries = std::array::from_fn::<_, 9, _>(|i| {
                binding(
                    i as u32,
                    match i {
                        0 => Buffer(wgpu::BufferBinding {
                            buffer: self.buffer,
                            offset: 0,
                            size: UNIFORM_SIZE,
                        }),
                        1 => TextureView(textures[0].view),
                        2 => Sampler(sampler),
                        _ => TextureView(textures.get(i - 2).unwrap_or(&textures[0]).view),
                    },
                )
            });
            context.record_post_process_bind_group_creation();
            bind_group(
                context.device,
                label,
                layout,
                &entries[..textures.len() + 2],
            )
        })
    }
}

impl CameraDraw<'_> {
    fn bindings<const N: usize>(
        &mut self,
        context: &mut RenderPassContext<'_>,
        textures: [CameraTexture<'_>; N],
    ) -> wgpu::BindGroup {
        let device = &mut self.device;
        debug_assert!(matches!(N, 1 | 5 | 6));
        self.uniform.group(
            context,
            &mut device.bindings,
            "nara_camera_post",
            &device.layout,
            &device.sampler,
            &textures,
        )
    }

    pub(super) fn draw_layers<const N: usize>(
        &mut self,
        context: &mut RenderPassContext<'_>,
        targets: [&wgpu::TextureView; N],
        textures: [CameraTexture<'_>; 5],
    ) {
        let group = self.bindings(context, textures);
        let attachments = targets.map(|target| {
            color_attachment(target, wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT), None)
        });
        let mut pass = begin_raster_pass(context, "nara_dof_layers", &attachments, None);
        pass.set_pipeline(&self.device.dof.as_ref().expect("DoF layers")[3 - N]);
        pass.set_bind_group(0, &group, &[self.uniform.dynamic_offset]);
        pass.draw(0..3, 0..1);
        drop(pass);
        context.record_draw_calls(1);
    }

    pub(super) fn draw<const N: usize>(
        &mut self,
        context: &mut RenderPassContext<'_>,
        secondary: bool,
        (target, [x, y, width, height], coverage): (&wgpu::TextureView, [u32; 4], crate::Coverage),
        textures: [CameraTexture<'_>; N],
    ) {
        let group = self.bindings(context, textures);
        let device = &self.device;
        let pipeline = if secondary {
            device.secondary.as_ref().expect("secondary camera kernel")
        } else {
            &device.pipeline
        };
        let mut pass = begin_color_pass(context, target, "nara_camera_post", coverage.load());
        pass.set_scissor_rect(x, y, width, height);
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &group, &[self.uniform.dynamic_offset]);
        pass.draw(0..3, 0..1);
        drop(pass);
        context.record_draw_calls(1);
    }
}
