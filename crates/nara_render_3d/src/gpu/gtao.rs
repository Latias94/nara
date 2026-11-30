use bytemuck::{Pod, Zeroable};
use nara_core::{Mat4, Vec3};
use nara_render_core::{
    Extent2d, ExtractedView, RenderViewId, ViewportRect,
    gpu::{
        PooledTextureDescriptor, RenderPassContext, RenderTargetView, WgpuRenderError,
        begin_color_pass,
    },
    shader::builtin::GTAO,
};

use crate::GtaoSettings;

use super::{pipeline::DEPTH_FORMAT, scene::Camera, set_viewport, validate_viewport};

const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::R8Unorm;
const EVALUATE: &str = "nara_3d_gtao";
const BLUR: &str = "nara_3d_gtao_blur";

/// Both attachments use target pixels, so the material can load by fragment position.
pub(super) const fn descriptor(extent: Extent2d) -> PooledTextureDescriptor {
    PooledTextureDescriptor::target(extent, FORMAT)
}

pub(super) struct GtaoPipelines {
    evaluate: wgpu::RenderPipeline,
    blur: wgpu::RenderPipeline,
    pending: Option<(RenderViewId, wgpu::Buffer)>,
}

impl GtaoPipelines {
    pub(super) fn new(device: &wgpu::Device) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some(EVALUATE),
            source: wgpu::ShaderSource::Wgsl(GTAO.into()),
        });
        Self {
            evaluate: create_pipeline(device, &shader, EVALUATE, "fs_gtao"),
            blur: create_pipeline(device, &shader, BLUR, "fs_gtao_blur"),
            pending: None,
        }
    }

    pub(super) fn clear_pending(&mut self) {
        self.pending = None;
    }

    /// Estimates ambient visibility from single-sample reverse-Z depth.
    pub(super) fn evaluate(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        settings: GtaoSettings,
        depth: RenderTargetView<'_>,
        raw: RenderTargetView<'_>,
    ) -> Result<(), WgpuRenderError> {
        self.clear_pending();
        validate_attachments(view.viewport, depth, None, raw)?;
        let uniform = GtaoView::new(view, settings).ok_or(WgpuRenderError::InvalidTarget(
            "3D GTAO requires a valid camera and active settings",
        ))?;
        let uniform = context.upload_buffer(
            "nara_3d_gtao_view",
            wgpu::BufferUsages::UNIFORM,
            bytemuck::bytes_of(&uniform),
        )?;
        record(
            context,
            &self.evaluate,
            view.viewport,
            &uniform,
            depth,
            None,
            raw,
        );
        // The graph records evaluate and then blur before advancing to the next view.
        self.pending = Some((view.id, uniform));
        Ok(())
    }

    /// Filters visibility against the same depth, writing the input for indirect PBR lighting.
    pub(super) fn blur(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        depth: RenderTargetView<'_>,
        raw: RenderTargetView<'_>,
        filtered: RenderTargetView<'_>,
    ) -> Result<(), WgpuRenderError> {
        let (_, uniform) = self.pending.take().filter(|(id, _)| *id == view.id).ok_or(
            WgpuRenderError::InvalidTarget("3D GTAO blur requires evaluation of the same view"),
        )?;
        validate_attachments(view.viewport, depth, Some(raw), filtered)?;
        record(
            context,
            &self.blur,
            view.viewport,
            &uniform,
            depth,
            Some(raw),
            filtered,
        );
        Ok(())
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct GtaoView {
    clip_to_relative: [[f32; 4]; 4],
    viewport: [u32; 4],
    orthographic_view_intensity: [f32; 4],
    radius: f32,
    padding: [f32; 3],
}

impl GtaoView {
    fn new(view: &ExtractedView, settings: GtaoSettings) -> Option<Self> {
        if !settings.is_active() {
            return None;
        }
        let camera = Camera::new(view.mapping_3d()?)?;
        let (origin, orthographic_view) = if camera.eye.w == 0.0 {
            (camera.near_center, -camera.forward)
        } else {
            (camera.eye.truncate(), Vec3::ZERO)
        };
        let clip_to_relative =
            Mat4::from_translation(-origin) * camera.mapping.clip_to_world_matrix();
        if !clip_to_relative.is_finite() {
            return None;
        }
        let viewport = view.viewport;
        Some(Self {
            clip_to_relative: clip_to_relative.to_cols_array_2d(),
            viewport: [
                viewport.physical_x,
                viewport.physical_y,
                viewport.physical_width,
                viewport.physical_height,
            ],
            orthographic_view_intensity: orthographic_view.extend(settings.intensity).to_array(),
            radius: settings.radius,
            padding: [0.0; 3],
        })
    }
}

fn validate_attachments(
    viewport: ViewportRect,
    depth: RenderTargetView<'_>,
    raw: Option<RenderTargetView<'_>>,
    output: RenderTargetView<'_>,
) -> Result<(), WgpuRenderError> {
    validate_viewport(viewport, output.extent)?;
    if output.format != FORMAT
        || depth.format != DEPTH_FORMAT
        || depth.extent != output.extent
        || raw.is_some_and(|source| source.format != FORMAT || source.extent != output.extent)
    {
        return Err(WgpuRenderError::InvalidTarget(
            "invalid 3D GTAO attachments",
        ));
    }
    Ok(())
}

fn record(
    context: &mut RenderPassContext<'_>,
    pipeline: &wgpu::RenderPipeline,
    viewport: ViewportRect,
    uniform: &wgpu::Buffer,
    depth: RenderTargetView<'_>,
    raw: Option<RenderTargetView<'_>>,
    output: RenderTargetView<'_>,
) {
    let shared = [
        wgpu::BindGroupEntry {
            binding: 0,
            resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                buffer: uniform,
                offset: 0,
                size: wgpu::BufferSize::new(size_of::<GtaoView>() as u64),
            }),
        },
        wgpu::BindGroupEntry {
            binding: 1,
            resource: wgpu::BindingResource::TextureView(depth.view),
        },
    ];
    let blur;
    let (entries, label) = if let Some(raw) = raw {
        blur = [
            shared[0].clone(),
            shared[1].clone(),
            wgpu::BindGroupEntry {
                binding: 2,
                resource: wgpu::BindingResource::TextureView(raw.view),
            },
        ];
        (blur.as_slice(), BLUR)
    } else {
        (shared.as_slice(), EVALUATE)
    };
    let binding = context
        .device
        .create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some(label),
            layout: &pipeline.get_bind_group_layout(0),
            entries,
        });
    {
        let mut pass = begin_color_pass(
            context.encoder,
            output.view,
            label,
            wgpu::LoadOp::Clear(wgpu::Color::WHITE),
        );
        set_viewport(&mut pass, viewport);
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &binding, &[]);
        pass.draw(0..3, 0..1);
    }
    context.record_draw_calls(1);
}

fn create_pipeline(
    device: &wgpu::Device,
    shader: &wgpu::ShaderModule,
    label: &str,
    fragment: &str,
) -> wgpu::RenderPipeline {
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(label),
        layout: None,
        vertex: wgpu::VertexState {
            module: shader,
            entry_point: Some("vs_fullscreen"),
            compilation_options: Default::default(),
            buffers: &[],
        },
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some(fragment),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format: FORMAT,
                blend: None,
                write_mask: wgpu::ColorWrites::RED,
            })],
        }),
        primitive: Default::default(),
        depth_stencil: None,
        multisample: Default::default(),
        multiview_mask: None,
        cache: None,
    })
}

#[cfg(test)]
mod tests;
