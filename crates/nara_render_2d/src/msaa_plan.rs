//! Physical pass requirements for a 2D color attachment.
use nara_render_core::{
    Color, Extent2d, ViewLoadOp,
    gpu::{
        AttachmentIntent, AttachmentRole, PooledTextureDescriptor, multisampled_color_descriptor,
    },
    graph::PassId,
};

pub(crate) const MSAA_SAMPLES: u32 = 4;
pub(crate) const STENCIL_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Stencil8;

pub(crate) fn stencil_descriptor(
    extent: Extent2d,
    format: wgpu::TextureFormat,
) -> PooledTextureDescriptor {
    // The mask writer stores stencil for subsequent draw passes.
    PooledTextureDescriptor {
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        ..PooledTextureDescriptor::target(extent, format)
    }
}

/// Only the presence of both layout families can require a pass break.
/// Capture that before GPU preparation, independent of painter order.
#[derive(Default, Clone, Copy)]
pub(crate) struct ProjectionKinds {
    immediate: bool,
    ordinary: bool,
}

impl ProjectionKinds {
    pub(crate) fn include(&mut self, immediate: bool) {
        if immediate {
            self.immediate = true;
        } else {
            self.ordinary = true;
        }
    }

    pub(crate) fn splits_passes(self, backend: wgpu::Backend) -> bool {
        // The DX12 encoder carries dirty immediates across incompatible layouts.
        backend == wgpu::Backend::Dx12 && self.immediate && self.ordinary
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MsaaPlan2d {
    Off,
    MultiPass { prefill: bool },
    InlineResolve { memoryless: bool },
}

/// A camera-local Load blends with the preceding view only at composition.
/// Keep the original load policy for MSAA eligibility even when its raster starts clear.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ColorPlan2d {
    pub(crate) load: ViewLoadOp,
    pub(crate) msaa: MsaaPlan2d,
}

impl ColorPlan2d {
    pub(crate) fn select(
        samples: u32,
        load: ViewLoadOp,
        isolated: bool,
        canvas: bool,
        splits_passes: bool,
        transient_saves_memory: bool,
    ) -> Self {
        let clear = matches!(load, ViewLoadOp::Clear(_));
        let load = if isolated && matches!(load, ViewLoadOp::Load) {
            ViewLoadOp::Clear(Color::TRANSPARENT)
        } else {
            load
        };
        let msaa = if samples != MSAA_SAMPLES {
            MsaaPlan2d::Off
        } else if !clear || canvas || splits_passes {
            MsaaPlan2d::MultiPass {
                prefill: !matches!(load, ViewLoadOp::Clear(_)),
            }
        } else {
            MsaaPlan2d::InlineResolve {
                memoryless: transient_saves_memory,
            }
        };
        Self { load, msaa }
    }
}

impl MsaaPlan2d {
    pub(crate) fn scratch(
        self,
        extent: Extent2d,
        format: wgpu::TextureFormat,
    ) -> Option<(PooledTextureDescriptor, Option<AttachmentIntent>)> {
        if self == Self::Off {
            return None;
        }
        // Keep ordinary inline targets aliasable on adapters without tile savings.
        let memoryless = matches!(self, Self::InlineResolve { memoryless: true });
        let descriptor = multisampled_color_descriptor(extent, format, MSAA_SAMPLES)
            .with_transient_attachment(memoryless);
        let intent = memoryless.then_some(AttachmentIntent::single_clear_discard(
            AttachmentRole::Color,
        ));
        Some((descriptor, intent))
    }

    pub(crate) fn prefill_pass(self) -> Option<PassId> {
        matches!(self, Self::MultiPass { prefill: true }).then_some(PassId("nara.2d.msaa_prefill"))
    }

    pub(crate) fn resolve_pass(self) -> Option<PassId> {
        matches!(self, Self::MultiPass { .. }).then_some(PassId("nara.2d.msaa_resolve"))
    }
}

#[cfg(test)]
#[path = "../tests/unit/msaa_plan.rs"]
mod tests;
