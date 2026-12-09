use crate::shader::builtin::GTAO;
use bytemuck::{Pod, Zeroable};
use nara_core::{Mat4, Vec3};
use nara_render_core::{
    Extent2d, ExtractedView, RenderViewId, ViewportRect,
    gpu::{
        GraphPass, PooledTextureDescriptor, RenderPassContext, RenderTargetView, WgpuRenderError,
        begin_color_pass,
    },
};

use crate::{GtaoSettings, ViewJitter3d};

use super::{
    DeviceData, DrawPass, ViewRecord, motion::MotionBindings, pipeline::DEPTH_FORMAT,
    scene::Camera, schedule, set_viewport, validate_viewport,
};

const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::R8Unorm;
pub(super) const NORMAL_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
const EVALUATE: &str = "nara_3d_gtao";
const BLUR: &str = "nara_3d_gtao_blur";
const NORMAL: &str = "nara_3d_view_normal";

/// Both attachments use target pixels, so the material can load by fragment position.
pub(super) const fn descriptor(extent: Extent2d) -> PooledTextureDescriptor {
    PooledTextureDescriptor::target(extent, FORMAT)
}

pub(super) const fn normal_descriptor(extent: Extent2d) -> PooledTextureDescriptor {
    PooledTextureDescriptor::target(extent, NORMAL_FORMAT)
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
            evaluate: create_pipeline(device, &shader, EVALUATE, "fs_gtao", FORMAT),
            blur: create_pipeline(device, &shader, BLUR, "fs_gtao_blur", FORMAT),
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
        (view, jitter): (&ExtractedView, ViewJitter3d),
        settings: GtaoSettings,
        depth: RenderTargetView<'_>,
        raw: RenderTargetView<'_>,
    ) -> Result<(), WgpuRenderError> {
        self.clear_pending();
        validate_attachments(view.viewport, depth, None, raw)?;
        let uniform = GtaoView::new(view, settings, jitter).ok_or(
            WgpuRenderError::InvalidTarget("3D GTAO requires a valid camera and active settings"),
        )?;
        let uniform = context.upload_buffer(
            "nara_3d_gtao_view",
            wgpu::BufferUsages::UNIFORM,
            bytemuck::bytes_of(&uniform),
        )?;
        record(
            context,
            (
                &self.evaluate,
                EVALUATE,
                wgpu::LoadOp::Clear(wgpu::Color::WHITE),
            ),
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
            (&self.blur, BLUR, wgpu::LoadOp::Clear(wgpu::Color::WHITE)),
            view.viewport,
            &uniform,
            depth,
            Some(raw),
            filtered,
        );
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct NormalPipelines {
    pipeline: [Option<(wgpu::RenderPipeline, wgpu::BindGroupLayout)>; 2],
    groups: MotionBindings,
}

impl NormalPipelines {
    pub(super) fn prune(&mut self, frame: u64) {
        self.groups.prune(frame);
    }

    pub(super) fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        (view, jitter): (&ExtractedView, ViewJitter3d),
        graph: GraphPass<'_>,
        step: u8,
        frame: u64,
    ) -> Result<(), WgpuRenderError> {
        let multisampled = matches!(step, schedule::NORMAL_MSAA | schedule::NORMAL_MSAA_LOAD);
        let preserve = matches!(step, schedule::NORMAL_LOAD | schedule::NORMAL_MSAA_LOAD);
        let settings = GtaoView::for_reconstruction(view, 0.0, 0.0, jitter).ok_or(
            WgpuRenderError::InvalidTarget("3D normal reconstruction requires a valid camera"),
        )?;
        let (uniform, residency) = context.upload_buffer_with_residency(
            NORMAL,
            wgpu::BufferUsages::UNIFORM,
            bytemuck::bytes_of(&settings),
        )?;
        let (pipeline, layout) =
            self.pipeline[usize::from(multisampled)].get_or_insert_with(|| {
                let shader = context
                    .device
                    .create_shader_module(wgpu::ShaderModuleDescriptor {
                        label: Some(NORMAL),
                        source: wgpu::ShaderSource::Wgsl(GTAO.into()),
                    });
                let fragment = if multisampled {
                    "fs_view_normal_msaa"
                } else {
                    "fs_view_normal"
                };
                let pipeline =
                    create_pipeline(context.device, &shader, NORMAL, fragment, NORMAL_FORMAT);
                let layout = pipeline.get_bind_group_layout(0);
                (pipeline, layout)
            });
        let texture = |binding, index| -> Result<_, WgpuRenderError> {
            Ok(wgpu::BindGroupEntry {
                binding,
                resource: wgpu::BindingResource::TextureView(graph.read(index)?.target.view),
            })
        };
        let mut entries = Vec::with_capacity(4);
        entries.push(wgpu::BindGroupEntry {
            binding: 0,
            resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                buffer: &uniform,
                offset: 0,
                size: wgpu::BufferSize::new(size_of::<GtaoView>() as u64),
            }),
        });
        entries.push(texture(1, 0)?);
        if multisampled {
            entries.extend([texture(3, 1)?, texture(4, 2)?]);
        }
        let binding = self.groups.group(
            context,
            layout,
            (NORMAL, &entries),
            [Some(residency), graph.read_residency(0)],
            frame,
        );
        let mut raster = begin_color_pass(
            context.encoder,
            graph.write(0)?.target.view,
            NORMAL,
            normal_load(preserve),
        );
        set_viewport(&mut raster, view.viewport);
        raster.set_pipeline(pipeline);
        raster.set_bind_group(0, &binding, &[]);
        raster.draw(0..3, 0..1);
        drop(raster);
        context.record_draw_calls(1);
        Ok(())
    }
}

impl DeviceData {
    pub(super) fn record_reflectance(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        graph: GraphPass<'_>,
        preserve: bool,
    ) -> Result<(), WgpuRenderError> {
        let batches = record.batches.all_opaque();
        let scene_color = (!record.batches.scene_color_opaque().is_empty())
            .then(|| {
                graph
                    .read(1 + usize::from(preserve))
                    .map(|read| read.target.view)
            })
            .transpose()?;
        self.prepare_commands(
            context,
            record,
            batches,
            DrawPass::Reflectance(record.samples),
            scene_color,
            false,
        )?;
        let binding = self.normal.groups.group(
            context,
            &self.pipelines.depth_view_layout,
            (
                "nara_3d_reflectance",
                &[record.data.view_uniform_entry(record.view.id)?],
            ),
            [Some(record.data.residency.clone()), None],
            record.frame,
        );
        let mut raster = context
            .encoder
            .begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("nara_3d_reflectance"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: graph.write(0)?.target.view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: normal_load(preserve),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: graph.read(0)?.target.view,
                    depth_ops: None,
                    stencil_ops: None,
                }),
                ..Default::default()
            });
        set_viewport(&mut raster, record.view.viewport);
        raster.set_bind_group(0, &binding, &[]);
        raster.set_bind_group(1, &record.data.geometry, &[]);
        let draws = self
            .commands
            .iter()
            .zip(batches)
            .map(|(command, batch)| {
                command.draw(&mut raster, record.scene, batch.instances.clone())
            })
            .sum();
        drop(raster);
        self.commands.clear();
        context.record_draw_calls(draws);
        Ok(())
    }
}

fn normal_load(preserve: bool) -> wgpu::LoadOp<wgpu::Color> {
    if preserve {
        wgpu::LoadOp::Load
    } else {
        wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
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
    world_to_view_normal: [[f32; 4]; 3],
}

impl GtaoView {
    fn new(view: &ExtractedView, settings: GtaoSettings, jitter: ViewJitter3d) -> Option<Self> {
        if !settings.is_active() {
            return None;
        }
        Self::for_reconstruction(view, settings.radius, settings.intensity, jitter)
    }

    fn for_reconstruction(
        view: &ExtractedView,
        radius: f32,
        intensity: f32,
        jitter: ViewJitter3d,
    ) -> Option<Self> {
        let camera = Camera::new(view.mapping_3d()?)?;
        let (origin, orthographic_view) = if camera.eye.w == 0.0 {
            (camera.near_center, -camera.forward)
        } else {
            (camera.eye.truncate(), Vec3::ZERO)
        };
        let clip_to_relative = jitter.raster_clip_inverse(
            Mat4::from_translation(-origin) * camera.mapping.clip_to_world_matrix(),
        );
        if !clip_to_relative.is_finite() {
            return None;
        }
        let world_to_view_normal = camera.world_to_view_normal();
        let viewport = view.viewport;
        Some(Self {
            clip_to_relative: clip_to_relative.to_cols_array_2d(),
            viewport: [
                viewport.physical_x,
                viewport.physical_y,
                viewport.physical_width,
                viewport.physical_height,
            ],
            orthographic_view_intensity: orthographic_view.extend(intensity).to_array(),
            radius,
            padding: [0.0; 3],
            world_to_view_normal: [
                world_to_view_normal.x_axis.extend(0.0).to_array(),
                world_to_view_normal.y_axis.extend(0.0).to_array(),
                world_to_view_normal.z_axis.extend(0.0).to_array(),
            ],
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
    (pipeline, label, load): (&wgpu::RenderPipeline, &str, wgpu::LoadOp<wgpu::Color>),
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
    let entries = if let Some(raw) = raw {
        blur = [
            shared[0].clone(),
            shared[1].clone(),
            wgpu::BindGroupEntry {
                binding: 2,
                resource: wgpu::BindingResource::TextureView(raw.view),
            },
        ];
        blur.as_slice()
    } else {
        shared.as_slice()
    };
    let binding = context
        .device
        .create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some(label),
            layout: &pipeline.get_bind_group_layout(0),
            entries,
        });
    {
        let mut pass = begin_color_pass(context.encoder, output.view, label, load);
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
    format: wgpu::TextureFormat,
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
                format,
                blend: None,
                write_mask: wgpu::ColorWrites::ALL,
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
#[path = "../../tests/unit/gpu/gtao/tests.rs"]
mod tests;
