use std::{collections::HashMap, ops::Range};

use bytemuck::{Pod, Zeroable};
use nara_core::Vec4;
use nara_ecs::World;

use crate::{
    RenderFramePacket, ViewLoadOp, ViewMapping, ViewportRect,
    gpu::{
        DeveloperDebugGeometry, RenderPass, RenderPassContext, RenderPassRegistry, WgpuRenderError,
        wgpu,
    },
    graph::{GraphError, PassId},
    shader::builtin::DEBUG_LINES,
    view::ViewEntityTransform2d,
};

use super::{
    DebugDraw2d, DebugDraw3d, Line,
    projection::{OverlayViewport, clip_line},
};

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Pod, Zeroable)]
pub(super) struct Vertex {
    pub(super) position: [f32; 2],
    pub(super) color: [f32; 4],
}

#[derive(Debug, PartialEq)]
pub(super) struct ViewDraw {
    pub(super) scissor: ViewportRect,
    pub(super) vertices: Range<usize>,
}

/// Draws one-pixel world outlines over the composited color in camera and insertion order.
/// The host calls [`RenderPass::prepare`] with the current world for each destination and
/// supplies a blendable, single-sampled color attachment. The pass ignores scene depth.
/// A capture survives [`RenderPass::begin_frame`] and is consumed when the overlay executes.
#[derive(Default)]
pub struct DebugDrawPass {
    prepared_for: Option<RenderFramePacket>,
    pub(super) vertices: Vec<Vertex>,
    pub(super) draws: Vec<ViewDraw>,
    device: Option<wgpu::Device>,
    pipelines: HashMap<wgpu::TextureFormat, wgpu::RenderPipeline>,
}

impl DebugDrawPass {
    const ID: PassId = PassId("nara.debug_draw");

    /// Registers the pass in the host's post-composite overlay order.
    pub fn register(self, passes: &mut RenderPassRegistry) -> Result<(), GraphError> {
        passes.register_overlay(Self::ID, self)
    }
}

impl RenderPass for DebugDrawPass {
    fn prepare(&mut self, world: &World, frame: &RenderFramePacket) {
        self.prepared_for = None;
        self.vertices.clear();
        self.draws.clear();
        let lines_2d = world
            .get_resource::<DebugDraw2d>()
            .map_or(&[][..], |draw| draw.lines.as_slice());
        let lines_3d = world
            .get_resource::<DebugDraw3d>()
            .map_or(&[][..], |draw| draw.lines.as_slice());
        self.project(Some(world), frame, lines_2d, lines_3d);
        if let Some(generated) = world.get_resource::<DeveloperDebugGeometry>() {
            self.project(
                Some(world),
                frame,
                &generated.two_d.lines,
                &generated.three_d.lines,
            );
        }
        if !self.draws.is_empty() {
            self.prepared_for = Some(frame.clone());
        }
    }

    fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
        if !self
            .prepared_for
            .take()
            .is_some_and(|prepared| prepared.matches_prepared(context.frame))
        {
            self.vertices.clear();
            self.draws.clear();
        }
        if let Some(draw) = context.shadow_debug.as_ref() {
            self.project(None, context.frame, &[], &draw.lines);
        }
        if self.draws.is_empty() {
            return Ok(());
        }
        u32::try_from(self.vertices.len())
            .map_err(|_| WgpuRenderError::Capacity("debug draw vertices"))?;
        let buffer = context.upload_buffer(
            "nara_debug_draw_vertices",
            wgpu::BufferUsages::VERTEX,
            bytemuck::cast_slice(&self.vertices),
        )?;
        if self.device.as_ref() != Some(context.device) {
            self.clear_caches();
            self.device = Some(context.device.clone());
        }
        let pipeline = self
            .pipelines
            .entry(context.target.format)
            .or_insert_with(|| create_pipeline(context.device, context.target.format));
        let mut pass = context.begin_color_pass("nara_debug_draw", wgpu::LoadOp::Load);
        pass.set_pipeline(pipeline);
        pass.set_vertex_buffer(0, buffer.slice(..));
        for draw in &self.draws {
            let viewport = draw.scissor;
            pass.set_scissor_rect(
                viewport.physical_x,
                viewport.physical_y,
                viewport.physical_width,
                viewport.physical_height,
            );
            pass.draw(draw.vertices.start as u32..draw.vertices.end as u32, 0..1);
        }
        drop(pass);
        context.record_draw_calls(self.draws.len());
        Ok(())
    }

    fn clear_caches(&mut self) {
        self.pipelines.clear();
        self.device = None;
    }
}

impl DebugDrawPass {
    fn project(
        &mut self,
        world: Option<&World>,
        frame: &RenderFramePacket,
        lines_2d: &[Line<nara_core::Vec2>],
        lines_3d: &[Line<nara_core::Vec3>],
    ) {
        if lines_2d.is_empty() && lines_3d.is_empty() {
            return;
        }
        let attachments =
            world.and_then(|world| Some((world, world.get_resource::<ViewEntityTransform2d>()?)));
        let views = frame.views();
        let first = views
            .iter()
            .rposition(|view| matches!(view.load, ViewLoadOp::Clear(_)))
            .unwrap_or(0);
        for view in &views[first..] {
            let Some(viewport) =
                OverlayViewport::new(view.viewport, frame.world_canvas(), frame.target().extent())
            else {
                continue;
            };
            let start = self.vertices.len();
            match view.mapping {
                ViewMapping::TwoD(mapping) => {
                    project_lines(lines_2d, &viewport, &mut self.vertices, |line| {
                        let mut points = line.points;
                        if let Some(entity) = line.entity {
                            let (world, resolver) = attachments?;
                            let transform = resolver.0(world, entity, view)?;
                            points = points.map(|point| transform.transform_point2(point));
                        }
                        Some(
                            points
                                .map(|point| mapping.world_to_clip(point).extend(0.0).extend(1.0)),
                        )
                    })
                }
                ViewMapping::ThreeD(mapping) => {
                    let matrix = mapping.world_to_clip_matrix();
                    project_lines(lines_3d, &viewport, &mut self.vertices, |line| {
                        Some(line.points.map(|point| matrix * point.extend(1.0)))
                    });
                }
            }
            let end = self.vertices.len();
            if start != end {
                self.draws.push(ViewDraw {
                    scissor: viewport.scissor,
                    vertices: start..end,
                });
            }
        }
    }
}

fn project_lines<Point: Copy>(
    lines: &[Line<Point>],
    viewport: &OverlayViewport,
    vertices: &mut Vec<Vertex>,
    project: impl Fn(&Line<Point>) -> Option<[Vec4; 2]>,
) {
    for line in lines {
        if let Some(positions) = project(line).and_then(clip_line) {
            vertices.extend(positions.map(|position| Vertex {
                position: viewport.to_target_clip(position).to_array(),
                color: line.color,
            }));
        }
    }
}

fn create_pipeline(device: &wgpu::Device, format: wgpu::TextureFormat) -> wgpu::RenderPipeline {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("nara_debug_draw_shader"),
        source: wgpu::ShaderSource::Wgsl(DEBUG_LINES.into()),
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("nara_debug_draw_pipeline"),
        layout: None,
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vs_main"),
            compilation_options: Default::default(),
            buffers: &[Some(wgpu::VertexBufferLayout {
                array_stride: size_of::<Vertex>() as u64,
                step_mode: wgpu::VertexStepMode::Vertex,
                attributes: &wgpu::vertex_attr_array![0 => Float32x2, 1 => Float32x4],
            })],
        },
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::LineList,
            ..Default::default()
        },
        depth_stencil: None,
        multisample: Default::default(),
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("fs_main"),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        multiview_mask: None,
        cache: None,
    })
}
