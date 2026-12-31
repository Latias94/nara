use std::sync::Arc;

use nara_ecs::Resource;
use nara_telemetry::EngineHealthSnapshot;

use crate::{RenderFramePacket, RenderFrameSourceGeneration, RenderTarget, graph::PassId};

use super::{
    GpuPassTimings, GpuResidencySnapshot, RenderReport, Renderer, SubmissionTicket,
    WgpuNativeWorkStats,
};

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
    /// Device-wide allocator totals at presentation, when reported by the backend.
    pub residency: Option<GpuResidencySnapshot>,
    /// Work for the whole submission shared by this frame's presented targets.
    pub native_work: WgpuNativeWorkStats,
}

/// Opt-in diagnostics for the game's presenter and developer tools.
#[derive(Debug, Default, Resource)]
pub struct RenderDiagnostics {
    enabled: bool,
    health: Option<EngineHealthSnapshot>,
    health_epoch: Option<std::num::NonZeroU64>,
    pressure: nara_telemetry::PressureCursor<
        nara_ecs::bevy_ecs::world::WorldId,
        nara_window::MemoryPressureLevel,
    >,
    health_providers: Vec<fn(&nara_ecs::World, &mut EngineHealthSnapshot)>,
    frames: Vec<RenderFrameDiagnostics>,
    presented_ticket: Option<SubmissionTicket>,
    gpu: Option<GpuPassTimings>,
}

impl RenderDiagnostics {
    /// Sample the providers available to the renderer even when no surface was presented.
    pub fn sample_health(
        world: &nara_ecs::World,
        effective: Option<super::RenderMemoryPressure>,
    ) -> EngineHealthSnapshot {
        use nara_core::{MemoryDomainClass, MemoryPressureLevel as Level};
        use nara_telemetry::{HealthPressureLevel as Pressure, Measurement::Measured};
        use nara_window::{
            LifecycleStateMachine, MemoryPressureLevel as Platform, PlatformServiceState,
        };

        let pressure = |level| {
            Measured(match level {
                Level::Nominal => Pressure::Nominal,
                Level::Elevated => Pressure::Elevated,
                Level::Critical => Pressure::Critical,
            })
        };
        let fallback = Default::default();
        let cursor = world
            .get_resource::<Self>()
            .map_or(&fallback, |s| &s.pressure);
        let service = world
            .get_resource::<PlatformServiceState>()
            .zip(world.get_resource_change_ticks::<PlatformServiceState>())
            .map(|(s, t)| (s.memory_pressure, t.changed.get()));
        let platform = cursor
            .observe(world.id(), service, |last| {
                world
                    .get_resource::<LifecycleStateMachine>()
                    .map(|m| {
                        let (serial, level, _) = m.cache_trims_since(last);
                        (serial, level)
                    })
                    .unwrap_or_default()
            })
            .map(|p| match p {
                Platform::Normal => Level::Nominal,
                Platform::Warning => Level::Elevated,
                Platform::Critical => Level::Critical,
            });
        let ledger = world.get_resource::<nara_asset::MemoryLedgerResource>();
        let cpu = ledger
            .map(|l| l.pressure(MemoryDomainClass::CpuLinear))
            .max(platform);
        let gpu = effective.map(|p| {
            p.0.max(
                world
                    .get_resource::<super::RenderMemoryPressure>()
                    .map_or(p.0, |floor| floor.0),
            )
        });
        let mut sample = EngineHealthSnapshot {
            cpu_pressure: cpu.map(pressure).unwrap_or_default(),
            gpu_pressure: gpu.map(pressure).unwrap_or_default(),
            ..Default::default()
        };
        if let Some(diagnostics) = world.get_resource::<Self>() {
            for provide in &diagnostics.health_providers {
                provide(world, &mut sample);
            }
        }
        if let Some(server) = world.get_resource::<nara_asset::AssetServer>() {
            let io = server.io_scheduler_stats();
            sample.backfill_io(io.queued_requests, io.in_flight_reads, io.rejected_requests);
        }
        sample
    }

    fn epoch(world: &nara_ecs::World) -> Option<std::num::NonZeroU64> {
        world
            .get_resource::<nara_window::LifecycleStateMachine>()
            .and_then(|m| m.snapshot(None).gpu_epoch)
    }

    pub fn publish_health(world: &mut nara_ecs::World, sample: EngineHealthSnapshot) {
        let epoch = Self::epoch(world);
        let mut diagnostics = world.get_resource_or_init::<Self>();
        diagnostics.health_epoch = epoch;
        diagnostics.set_health(sample);
    }

    pub fn refresh_health(world: &mut nara_ecs::World) {
        let diagnostics = world.resource::<Self>();
        if !diagnostics.enabled {
            return;
        }
        let mut live = diagnostics
            .health
            .unwrap_or_default()
            .with_live_providers(Self::sample_health(world, None));
        if diagnostics.health_epoch != Self::epoch(world) {
            live.invalidate_gpu();
        }
        world.resource_mut::<Self>().set_health(live);
    }

    /// Register a sampler for a subsystem such as storage. Providers should read only
    /// their own live counters. Each host update starts with a fresh sample.
    pub fn add_health_provider(
        &mut self,
        provider: fn(&nara_ecs::World, &mut EngineHealthSnapshot),
    ) {
        self.health_providers.push(provider);
    }

    /// Host health remains observable across surface retirement and F3 toggles.
    pub const fn health(&self) -> Option<&EngineHealthSnapshot> {
        self.health.as_ref()
    }

    pub fn set_health(&mut self, snapshot: EngineHealthSnapshot) {
        self.health = Some(snapshot);
    }

    /// For optional providers contributing to the current host sample.
    pub fn health_mut(&mut self) -> &mut EngineHealthSnapshot {
        self.health.get_or_insert_default()
    }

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
                residency: renderer.residency_snapshot(),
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
                .filter(|t| {
                    t.frame.source == frame.source && t.frame.frame_index == frame.frame_index
                })
                .cloned()
        });
        self.retain_presented_timings();
    }

    /// Withdraws one target's observations and keeps the other presented targets available.
    pub fn revoke_target(&mut self, target: RenderTarget) {
        self.frames.retain(|frame| frame.target != target);
        if self.frames.is_empty() {
            if let Some(health) = &mut self.health {
                health.invalidate_gpu();
            }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn providers_sample_fresh_values_without_carrying_data_across_frames() {
        #[derive(Resource)]
        struct Storage(u64);
        let mut world = nara_ecs::World::new();
        let mut diagnostics = RenderDiagnostics::default();
        diagnostics.add_health_provider(|w, sample| {
            if let Some(storage) = w.get_resource::<Storage>() {
                sample.set_storage(Some(storage.0), None);
            }
        });
        world.insert_resource(diagnostics);
        world.insert_resource(Storage(123));
        let sample = RenderDiagnostics::sample_health(&world, None);
        assert_eq!(sample.storage_free_bytes.value(), Some(&123));
        world.resource_mut::<RenderDiagnostics>().set_health(sample);
        world.remove_resource::<Storage>();
        assert_eq!(
            RenderDiagnostics::sample_health(&world, None),
            EngineHealthSnapshot::default()
        );
    }

    #[test]
    fn pressure_event_does_not_pin_a_later_service_write() {
        use nara_window::{
            LifecycleEvent, LifecycleStateMachine, MemoryPressureLevel as Level,
            PlatformServiceState,
        };
        let mut world = nara_ecs::World::new();
        world.init_resource::<RenderDiagnostics>();
        world.init_resource::<PlatformServiceState>();
        world.init_resource::<LifecycleStateMachine>();
        world
            .resource::<LifecycleStateMachine>()
            .record(LifecycleEvent::MemoryPressure {
                level: Level::Warning,
            })
            .unwrap();
        let pressure = |w: &nara_ecs::World| {
            RenderDiagnostics::sample_health(w, None)
                .cpu_pressure
                .value()
                .unwrap()
                .to_string()
        };
        assert_eq!(pressure(&world), "Elevated");
        for (level, expected) in [(Level::Critical, "Critical"), (Level::Normal, "Nominal")] {
            world.resource_mut::<PlatformServiceState>().memory_pressure = level;
            assert_eq!(pressure(&world), expected);
        }
    }

    #[test]
    fn breaker_survives_frame_revocation_and_closed_hud() {
        let mut d = RenderDiagnostics::default();
        assert!(d.health().is_none());
        let mut health = EngineHealthSnapshot::default();
        health.gpu_breaker.set_open();
        d.set_health(health);
        d.revoke_target(RenderTarget::PrimaryWindow);
        d.set_enabled(false);
        assert_eq!(d.health(), Some(&health));
    }

    #[test]
    fn frame_lookup_preserves_optional_device_residency() {
        let mut diagnostics = RenderDiagnostics::default();
        diagnostics.set_enabled(true);
        let snapshot = GpuResidencySnapshot {
            active_bytes: 1024,
            reserved_bytes: 4096,
        };
        let target = RenderTarget::PrimaryWindow;
        for residency in [Some(snapshot), None] {
            diagnostics.frames.push(RenderFrameDiagnostics {
                source: RenderFrameSourceGeneration::try_acquire().unwrap(),
                frame_index: 1,
                target,
                passes: Arc::default(),
                draw_calls: 0,
                world_instances: 0,
                idle_texture_bytes: 0,
                residency,
                native_work: WgpuNativeWorkStats::default(),
            });
            assert_eq!(diagnostics.latest_frame().unwrap().residency, residency);
            let frame = diagnostics.frame_for_target(target).unwrap();
            assert_eq!(frame.residency, residency);
            diagnostics.revoke_target(target);
        }
    }
}
