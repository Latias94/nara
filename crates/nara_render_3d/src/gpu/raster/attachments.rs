//! Attachment load, store and resolve policy for physical color passes.

use super::*;

pub(in crate::gpu) fn resolve_store(preserve: bool) -> wgpu::StoreOp {
    if preserve {
        wgpu::StoreOp::Store
    } else {
        wgpu::StoreOp::Discard
    }
}

pub(in crate::gpu) fn color_depth_store(depth_write: bool, discardable: bool) -> wgpu::StoreOp {
    if depth_write && discardable {
        wgpu::StoreOp::Discard
    } else {
        wgpu::StoreOp::Store
    }
}

// Graph liveness applies only after the last physical pass in the step.
pub(in crate::gpu) fn physical_depth_store(
    step_store: wgpu::StoreOp,
    final_pass: bool,
) -> wgpu::StoreOp {
    if final_pass {
        step_store
    } else {
        wgpu::StoreOp::Store
    }
}

#[derive(Clone, Copy)]
pub(super) struct ColorAttachments<'a> {
    pub(super) surfaces: SurfaceAttachments<'a>,
    pub(super) color: RenderTargetView<'a>,
    pub(super) resolve: Option<&'a wgpu::TextureView>,
    pub(super) depth: &'a wgpu::TextureView,
    pub(super) depth_write: bool,
    pub(super) depth_store: wgpu::StoreOp,
    pub(super) resolve_store: wgpu::StoreOp,
    pub(super) load: wgpu::LoadOp<wgpu::Color>,
}

impl<'a> ColorAttachments<'a> {
    pub(super) fn new(
        graph: ViewPassResources<'a>,
        resolve: bool,
        load: wgpu::LoadOp<wgpu::Color>,
        depth_write: bool,
        mrt: OpaqueMrt,
    ) -> GpuResult<Self> {
        let attachment = |enabled: bool, key| {
            if !enabled {
                return Ok(None);
            }
            if !graph.has_write(key) {
                return Err(WgpuRenderError::InvalidTarget(
                    "missing planned opaque MRT attachment",
                ));
            }
            Ok(Some(graph.write(key)?.target.view))
        };
        Ok(Self {
            surfaces: SurfaceAttachments {
                normal: attachment(mrt.normal, texture::NORMAL)?,
                velocity: attachment(mrt.velocity, texture::VELOCITY)?,
                load_normal: graph.has_read(texture::NORMAL),
            },
            color: graph.write(texture::COLOR)?.target,
            resolve: resolve
                .then(|| graph.write(texture::RESOLVE_COLOR))
                .transpose()?
                .map(|texture| texture.target.view),
            depth: if depth_write {
                graph.write(texture::DEPTH)?
            } else {
                graph.read(texture::DEPTH)?
            }
            .target
            .view,
            depth_write,
            depth_store: color_depth_store(depth_write, graph.write_is_discardable(texture::DEPTH)),
            resolve_store: wgpu::StoreOp::Discard,
            load,
        })
    }

    pub(super) fn read_only_depth(self) -> Self {
        Self {
            depth_write: false,
            depth_store: wgpu::StoreOp::Store,
            ..self.color_only()
        }
    }

    /// Intermediate glass draws must retain depth and defer the scene resolve.
    pub(super) fn for_layer(self, last: bool) -> Self {
        Self {
            resolve: self.resolve.filter(|_| last),
            depth_store: physical_depth_store(self.depth_store, last && self.depth_write),
            ..self
        }
    }

    pub(super) fn color_only(mut self) -> Self {
        self.surfaces = Default::default();
        self
    }

    pub(super) fn begin<'encoder>(
        self,
        encoder: &'encoder mut (impl nara_render_core::gpu::PassEncoder + ?Sized),
        label: &str,
    ) -> wgpu::RenderPass<'encoder> {
        let color = color_attachment(
            self.color.view,
            self.load,
            self.resolve.map(|view| (view, self.resolve_store)),
        );
        let mut targets = [color, None, None];
        let surfaces = self.surfaces;
        if let Some(view) = surfaces.normal {
            let load = if surfaces.load_normal {
                wgpu::LoadOp::Load
            } else {
                wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
            };
            targets[1] = color_attachment(view, load, None);
        }
        let count = surfaces.mrt().count();
        if let Some(view) = surfaces.velocity {
            targets[count - 1] = color_attachment(view, wgpu::LoadOp::Load, None);
        }
        begin_raster_pass(
            encoder,
            label,
            &targets[..count],
            Some(depth_attachment(
                self.depth,
                self.depth_write.then_some(wgpu::LoadOp::Load),
                self.depth_store,
            )),
        )
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct SurfaceAttachments<'a> {
    pub(super) normal: Option<&'a wgpu::TextureView>,
    pub(super) velocity: Option<&'a wgpu::TextureView>,
    pub(super) load_normal: bool,
}

impl SurfaceAttachments<'_> {
    pub(super) fn mrt(self) -> OpaqueMrt {
        OpaqueMrt {
            normal: self.normal.is_some(),
            velocity: self.velocity.is_some(),
        }
    }
}
