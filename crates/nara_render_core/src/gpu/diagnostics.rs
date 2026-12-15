use std::sync::Arc;

use nara_ecs::Resource;

use crate::{RenderFramePacket, RenderFrameSourceGeneration, RenderTarget, graph::PassId};

use super::{GpuPassTimings, RenderReport, Renderer, SubmissionTicket, WgpuNativeWorkStats};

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
    /// Work for the whole submission shared by this frame's presented targets.
    pub native_work: WgpuNativeWorkStats,
}

/// Opt-in diagnostics for the game's presenter and developer tools.
#[derive(Debug, Default, Resource)]
pub struct RenderDiagnostics {
    enabled: bool,
    frames: Vec<RenderFrameDiagnostics>,
    presented_ticket: Option<SubmissionTicket>,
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
        self.frames.as_slice().last()
    }

    /// Returns the diagnostics for this target in the most recently published frame.
    pub fn frame_for_target(&self, target: RenderTarget) -> Option<&RenderFrameDiagnostics> {
        self.frames.iter().find(|frame| frame.target == target)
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
            let source = packet.source_generation();
            let frame_index = packet.frame_index();
            let target = packet.target().logical_id();
            if self
                .latest_frame()
                .is_some_and(|frame| frame.source != source || frame.frame_index != frame_index)
            {
                self.frames.clear();
            } else if let Some(index) = self.frames.iter().position(|frame| frame.target == target)
            {
                self.frames.remove(index);
            }
            self.frames.push(RenderFrameDiagnostics {
                source,
                frame_index,
                target,
                passes: Arc::clone(passes),
                draw_calls: report.draw_calls(packet.target()),
                world_instances: report.world_instances(packet.target()),
                idle_texture_bytes: renderer.estimated_idle_texture_bytes(),
                native_work: report.work,
            });
            self.presented_ticket = Some(report.ticket.ticket());
            self.collect_timings(renderer);
        }
    }

    /// Publishes timing readbacks after the host polls the renderer.
    pub fn collect_timings(&mut self, renderer: &Renderer) {
        self.gpu = self.latest_frame().and_then(|frame| {
            self.presented_ticket
                .and_then(|ticket| renderer.gpu_timings_for_submission(ticket)?.1)
                .or_else(|| {
                    renderer.latest_gpu_pass_timings().filter(|timings| {
                        timings.frame.source == frame.source
                            && timings.frame.frame_index < frame.frame_index
                    })
                })
                .cloned()
        });
        self.retain_presented_timings();
    }

    /// Withdraws one target's observations and keeps the other presented targets available.
    pub fn revoke_target(&mut self, target: RenderTarget) {
        self.frames.retain(|frame| frame.target != target);
        if self.frames.is_empty() {
            self.clear();
        } else {
            self.retain_presented_timings();
        }
    }

    fn retain_presented_timings(&mut self) {
        if let Some(gpu) = &mut self.gpu {
            gpu.retain_targets(|target| self.frames.iter().any(|frame| frame.target == target));
        }
    }

    /// Withdraws all presented observations.
    pub fn clear(&mut self) {
        self.frames.clear();
        self.presented_ticket = None;
        self.gpu = None;
    }
}
