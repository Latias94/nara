use std::sync::Arc;

use crate::{
    Extent2d, ViewLoadOp,
    graph::{CompiledPass, CompiledRenderGraph, PassId, PassIndex, RenderGraph, ResourceId},
};

use super::{
    PooledTextureDescriptor, RenderInput, RenderPassRegistry, RenderTargetView, TextureLease,
    WgpuImageOutput, WgpuRenderError,
    post_process::{HdrSettings, PostProcessPass, PostProcessStep},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FrameNode {
    Clear(Option<usize>),
    View {
        view: usize,
        step: u8,
    },
    ViewOverlay {
        view: usize,
        overlay: usize,
        depth: bool,
    },
    PostProcess(PostProcessStep),
    Canvas,
    Overlay(usize),
}

#[derive(PartialEq, Eq)]
pub(super) struct FrameDeclaration {
    graph: RenderGraph<PooledTextureDescriptor, FrameNode>,
    scene: ResourceId,
}

pub(super) struct FramePlan {
    pub declaration: FrameDeclaration,
    pub graph: CompiledRenderGraph<PooledTextureDescriptor, FrameNode>,
}

impl FrameDeclaration {
    pub fn new(
        frame: &RenderInput,
        device: &wgpu::Device,
        target_format: wgpu::TextureFormat,
        hdr: Option<HdrSettings>,
        passes: &RenderPassRegistry,
    ) -> Result<Self, WgpuRenderError> {
        let packet = frame.packet();
        let target_extent = packet.target().extent();
        let canvas = packet.world_canvas();
        let extent = canvas.map_or(target_extent, |canvas| canvas.extent());
        let scene_format = if hdr.is_some() {
            PostProcessPass::FORMAT
        } else if canvas.is_some() {
            WgpuImageOutput::FORMAT
        } else {
            target_format
        };
        let mut graph = RenderGraph::new();
        let output = graph.import("target.color");
        let scene = if hdr.is_some() || canvas.is_some() {
            graph.transient(
                "scene.color",
                PooledTextureDescriptor::target(extent, scene_format),
            )
        } else {
            output
        };
        let mut color = scene;
        let mut last = None;
        if packet.views().is_empty() {
            color = graph.next_version(color);
            last = Some(graph.add_pass(
                PassId("nara.clear"),
                FrameNode::Clear(None),
                &[],
                &[color],
                &[],
            ));
        }
        for (index, view) in packet.views().iter().enumerate() {
            let mut view_graph = ViewGraph {
                graph: &mut graph,
                device,
                extent,
                format: scene_format,
                view: index,
                color,
                depth: None,
                last,
                has_overlays: passes.view_overlays(view.dimension()).next().is_some(),
            };
            if let Some(pass) = passes.view_renderer(view.dimension()) {
                pass.plan(&mut view_graph, view)?;
            } else if matches!(view.load, ViewLoadOp::Clear(_)) {
                view_graph.clear();
            }
            for (overlay, id, pass) in passes.view_overlays(view.dimension()) {
                let scratch = pass.scratch_textures(extent, scene_format);
                view_graph.overlay(overlay, id, &scratch);
            }
            color = view_graph.color;
            last = view_graph.last;
        }

        if let Some(hdr) = hdr {
            let effects = frame.post_process();
            PostProcessPass::declare(
                &mut graph,
                color,
                output,
                extent,
                last.as_slice(),
                effects
                    .bloom
                    .filter(|_| effects.has_bloom())
                    .map(|bloom| (hdr.bloom, bloom.radius)),
            );
            color = output;
            last = None;
        } else if canvas.is_some() {
            graph.add_pass(
                PassId("nara.canvas"),
                FrameNode::Canvas,
                &[color],
                &[output],
                last.as_slice(),
            );
            color = output;
            last = None;
        }

        for (index, id, pass) in passes.screen_overlays() {
            let next = graph.next_version(color);
            let mut writes = vec![next];
            append_overlay_scratch(
                &mut graph,
                &mut writes,
                &pass.scratch_textures(target_extent, target_format),
            );
            last = Some(graph.add_pass(
                id,
                FrameNode::Overlay(index),
                &[color],
                &writes,
                last.as_slice(),
            ));
            color = next;
        }
        Ok(Self { graph, scene })
    }

    pub fn compile(self) -> Result<FramePlan, WgpuRenderError> {
        let graph = self
            .graph
            .compile_with_reuse(PooledTextureDescriptor::can_alias)?;
        Ok(FramePlan {
            declaration: self,
            graph,
        })
    }
}

impl FramePlan {
    pub fn scene_target<'a>(&self, bindings: GraphBindings<'a>) -> RenderTargetView<'a> {
        bindings.bind(self.declaration.scene).target
    }
}

/// Declares one view's graph nodes and the final attachments passed to its overlays.
pub struct ViewGraph<'a> {
    graph: &'a mut RenderGraph<PooledTextureDescriptor, FrameNode>,
    device: &'a wgpu::Device,
    extent: Extent2d,
    format: wgpu::TextureFormat,
    view: usize,
    color: ResourceId,
    depth: Option<ResourceId>,
    last: Option<PassIndex>,
    has_overlays: bool,
}

impl ViewGraph<'_> {
    pub const fn device(&self) -> &wgpu::Device {
        self.device
    }

    pub const fn extent(&self) -> Extent2d {
        self.extent
    }

    pub const fn format(&self) -> wgpu::TextureFormat {
        self.format
    }

    pub const fn view_index(&self) -> usize {
        self.view
    }

    pub const fn has_view_overlays(&self) -> bool {
        self.has_overlays
    }

    pub const fn scene_color(&self) -> ResourceId {
        self.color
    }

    /// Publishes the latest version of the shared scene color attachment.
    pub fn set_scene_color(&mut self, color: ResourceId) {
        self.color = color;
    }

    /// Supplies the version of view depth read by subsequent overlays.
    pub fn set_view_depth(&mut self, depth: ResourceId) {
        self.depth = Some(depth);
    }

    pub fn transient(
        &mut self,
        label: &'static str,
        descriptor: PooledTextureDescriptor,
    ) -> ResourceId {
        self.graph.transient(label, descriptor.normalized())
    }

    pub fn next_version(&mut self, resource: ResourceId) -> ResourceId {
        self.graph.next_version(resource)
    }

    /// A view records its steps in declaration order within the destination's graph.
    pub fn add_pass(&mut self, id: PassId, step: u8, reads: &[ResourceId], writes: &[ResourceId]) {
        self.append(
            id,
            FrameNode::View {
                view: self.view,
                step,
            },
            reads,
            writes,
        );
    }

    fn append(&mut self, id: PassId, node: FrameNode, reads: &[ResourceId], writes: &[ResourceId]) {
        self.last = Some(
            self.graph
                .add_pass(id, node, reads, writes, self.last.as_slice()),
        );
    }

    fn clear(&mut self) {
        let next = self.graph.next_version(self.color);
        self.append(
            PassId("nara.view.clear"),
            FrameNode::Clear(Some(self.view)),
            &[],
            &[next],
        );
        self.color = next;
    }

    fn overlay(&mut self, overlay: usize, id: PassId, scratch: &[PooledTextureDescriptor]) {
        let next = self.graph.next_version(self.color);
        let mut writes = vec![next];
        let reads = [self.color, self.depth.unwrap_or(self.color)];
        append_overlay_scratch(self.graph, &mut writes, scratch);
        self.append(
            id,
            FrameNode::ViewOverlay {
                view: self.view,
                overlay,
                depth: self.depth.is_some(),
            },
            &reads[..1 + usize::from(self.depth.is_some())],
            &writes,
        );
        self.color = next;
    }
}

fn append_overlay_scratch(
    graph: &mut RenderGraph<PooledTextureDescriptor, FrameNode>,
    writes: &mut Vec<ResourceId>,
    descriptors: &[PooledTextureDescriptor],
) {
    writes.extend(
        descriptors
            .iter()
            .map(|descriptor| graph.transient("overlay.scratch", descriptor.normalized())),
    );
}

#[derive(Clone, Copy)]
pub(super) struct GraphBindings<'a> {
    pub graph: &'a CompiledRenderGraph<PooledTextureDescriptor, FrameNode>,
    pub slots: &'a [Arc<TextureLease>],
    pub output: RenderTargetView<'a>,
}

impl<'a> GraphBindings<'a> {
    fn bind(self, id: ResourceId) -> GraphTexture<'a> {
        if let Some(slot) = self.graph.slot(id) {
            let lease = &self.slots[slot];
            GraphTexture {
                target: lease.target(),
                texture: lease.texture(),
            }
        } else {
            GraphTexture {
                target: self.output,
                texture: Some(self.output.view.texture()),
            }
        }
    }

    pub fn pass(self, node: &'a CompiledPass<FrameNode>) -> GraphPass<'a> {
        GraphPass {
            bindings: self,
            reads: &node.reads,
            writes: &node.writes,
        }
    }
}

/// The native texture and default attachment view bound to a pass's declared resource.
#[derive(Clone, Copy)]
pub struct GraphTexture<'a> {
    pub target: RenderTargetView<'a>,
    pub texture: Option<&'a wgpu::Texture>,
}

/// Attachments in the same order as the pass declaration's read and write lists.
#[derive(Clone, Copy)]
pub struct GraphPass<'a> {
    bindings: GraphBindings<'a>,
    reads: &'a [ResourceId],
    writes: &'a [ResourceId],
}

impl<'a> GraphPass<'a> {
    pub fn read(self, index: usize) -> Result<GraphTexture<'a>, WgpuRenderError> {
        self.reads
            .get(index)
            .map(|&id| self.bindings.bind(id))
            .ok_or(WgpuRenderError::InvalidTarget(
                "render graph pass did not declare this read",
            ))
    }

    pub fn write(self, index: usize) -> Result<GraphTexture<'a>, WgpuRenderError> {
        self.writes
            .get(index)
            .map(|&id| self.bindings.bind(id))
            .ok_or(WgpuRenderError::InvalidTarget(
                "render graph pass did not declare this write",
            ))
    }
}
