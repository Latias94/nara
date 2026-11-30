use std::sync::Arc;

use nara_ecs::Resource;

use crate::{RenderFramePacket, RenderFrameSourceGeneration, RenderTarget, graph::PassId};

use super::{GpuPassTimings, RenderReport, Renderer};

/// Measurements from a submitted and presented render target.
#[derive(Debug, Clone)]
pub struct RenderFrameDiagnostics {
    pub source: RenderFrameSourceGeneration,
    pub frame_index: u64,
    pub target: RenderTarget,
    pub passes: Arc<[PassId]>,
    pub draw_calls: usize,
    pub world_instances: usize,
    pub idle_texture_bytes: u64,
}

/// Opt-in diagnostics for the game's presenter and developer tools.
#[derive(Debug, Default, Resource)]
pub struct RenderDiagnostics {
    enabled: bool,
    frame: Option<RenderFrameDiagnostics>,
    gpu: Option<GpuPassTimings>,
}

impl RenderDiagnostics {
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            self.clear();
        }
    }

    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub const fn latest_frame(&self) -> Option<&RenderFrameDiagnostics> {
        self.frame.as_ref()
    }

    /// Returns asynchronous GPU timings with the frame identity that produced them.
    pub const fn latest_pass_timings(&self) -> Option<&GpuPassTimings> {
        self.gpu.as_ref()
    }

    /// Publishes this destination after the host presents it.
    pub fn presented(
        &mut self,
        renderer: &Renderer,
        packet: &RenderFramePacket,
        report: &RenderReport,
    ) {
        if self.enabled
            && let Some(passes) = report.active_passes(packet.target())
        {
            self.frame = Some(RenderFrameDiagnostics {
                source: packet.source_generation(),
                frame_index: packet.frame_index(),
                target: packet.target().logical_id(),
                passes: Arc::clone(passes),
                draw_calls: report.draw_calls(packet.target()),
                world_instances: report.world_instances(packet.target()),
                idle_texture_bytes: renderer.estimated_idle_texture_bytes(),
            });
            self.collect_timings(renderer);
        }
    }

    /// Publishes timing readbacks after the host polls the renderer.
    pub fn collect_timings(&mut self, renderer: &Renderer) {
        self.gpu = self.frame.as_ref().and_then(|frame| {
            renderer
                .latest_gpu_pass_timings()
                .filter(|timings| {
                    timings.frame.source == frame.source
                        && timings.frame.frame_index <= frame.frame_index
                })
                .cloned()
        });
    }

    /// Withdraws observations when the associated surface becomes invalid.
    pub fn clear(&mut self) {
        self.frame = None;
        self.gpu = None;
    }
}
