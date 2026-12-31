//! Only installed epochs can be lost. The host supplies monotonic time.
use nara_app::Instant;
use nara_render_core::gpu::GpuDeviceRequirements;
use nara_render_settings::GpuShaderContract;
use std::time::Duration;
const WINDOW: Duration = Duration::from_secs(10);
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum GpuBreakerState {
    #[default]
    Healthy,
    Degraded,
    Open,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum GpuRecoveryFault {
    #[error(
        "GPU recovery stopped after {losses} device losses in {window_ms} ms (last epoch {last_epoch})"
    )]
    RepeatedDeviceLoss {
        losses: u32,
        window_ms: u64,
        last_epoch: u64,
    },
    #[error("GPU recovery cannot satisfy the mandatory device contract in degraded mode")]
    IncompatibleRequirements,
}
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, nara_ecs::Resource)]
pub struct GpuRecoveryStats {
    pub device_losses: u64,
    pub device_recoveries: u64,
    pub recent_device_losses: u32,
    pub breaker: GpuBreakerState,
    pub fault: Option<GpuRecoveryFault>,
}
#[cfg(any(
    feature = "render-diagnostics",
    all(
        feature = "dev-runtime",
        any(windows, target_os = "linux", target_os = "macos")
    )
))]
pub(crate) fn publish_health(
    world: &mut nara_ecs::World,
    effective: Option<nara_render_core::gpu::RenderMemoryPressure>,
) {
    #[cfg(feature = "render-diagnostics")]
    use nara_render_core::gpu::RenderDiagnostics;
    #[cfg(feature = "render-diagnostics")]
    let mut health = {
        world.init_resource::<RenderDiagnostics>();
        RenderDiagnostics::sample_health(world, effective)
    };
    #[cfg(not(feature = "render-diagnostics"))]
    let mut health = sample_live(world, effective).0;
    if let Some(stats) = world.get_resource::<GpuRecoveryStats>() {
        health.set_device_counts(
            stats.device_losses,
            stats.device_recoveries,
            stats.recent_device_losses,
        );
        match stats.breaker {
            GpuBreakerState::Healthy => health.gpu_breaker.set_healthy(),
            GpuBreakerState::Degraded => health.gpu_breaker.set_degraded(),
            GpuBreakerState::Open => health.gpu_breaker.set_open(),
        }
    }
    #[cfg(feature = "winit")]
    if let Some(frame) = world.get_resource::<crate::desktop::DesktopGpuHealth>() {
        use nara_render_settings::ResolutionTimingSource;
        health.set_pacing(frame.frames_in_flight, frame.frame_limit);
        if let Some(scale) = frame.drs_scale {
            health.set_drs_scale(scale);
            match frame.timing_source {
                ResolutionTimingSource::GpuTimestamp => health.drs_timing_source.set_timestamp(),
                ResolutionTimingSource::CompletionEstimate => {
                    health.drs_timing_source.set_estimate()
                }
                ResolutionTimingSource::Unavailable => health.drs_timing_source.set_unavailable(),
            }
        }
    }
    #[cfg(all(
        feature = "dev-runtime",
        any(windows, target_os = "linux", target_os = "macos")
    ))]
    {
        health = nara_dev_runtime::ObservedEngineHealth::sample(world, health).0;
        nara_dev_runtime::ObservedEngineHealth::publish(world, health, |world| {
            #[cfg(feature = "render-diagnostics")]
            {
                nara_dev_runtime::ObservedEngineHealth(RenderDiagnostics::sample_health(
                    world, None,
                ))
            }
            #[cfg(not(feature = "render-diagnostics"))]
            {
                sample_live(world, None)
            }
        });
    }
    #[cfg(feature = "render-diagnostics")]
    RenderDiagnostics::publish_health(world, health);
}

#[cfg(all(
    not(feature = "render-diagnostics"),
    feature = "dev-runtime",
    any(windows, target_os = "linux", target_os = "macos")
))]
fn sample_live(
    world: &nara_ecs::World,
    effective: Option<nara_render_core::gpu::RenderMemoryPressure>,
) -> nara_dev_runtime::ObservedEngineHealth {
    let cpu = world
        .get_resource::<nara_asset::MemoryLedgerResource>()
        .map(|l| l.pressure(nara_core::MemoryDomainClass::CpuLinear));
    let gpu = effective.map(|p| {
        p.0.max(
            world
                .get_resource::<nara_render_core::gpu::RenderMemoryPressure>()
                .map_or(p.0, |floor| floor.0),
        )
    });
    let mut live = nara_dev_runtime::ObservedEngineHealth::from_pressure(world, cpu, gpu);
    if let Some(server) = world.get_resource::<nara_asset::AssetServer>() {
        let io = server.io_scheduler_stats();
        live.0
            .backfill_io(io.queued_requests, io.in_flight_reads, io.rejected_requests);
    }
    live
}

#[derive(Default)]
pub(crate) struct DeviceLossHistory {
    ring: [Option<Instant>; 3],
    next: usize,
    live: Option<u64>,
    recovering: bool,
    healthy_since: Option<Instant>,
    pub stats: GpuRecoveryStats,
}
impl DeviceLossHistory {
    pub fn is_live(&self, epoch: u64) -> bool {
        self.live == Some(epoch)
    }
    pub fn install(&mut self, epoch: u64, now: Instant) {
        if self.recovering {
            self.stats.device_recoveries = self.stats.device_recoveries.saturating_add(1);
            self.recovering = false;
        }
        self.live = Some(epoch);
        self.healthy_since = Some(now);
    }
    pub fn interrupt(&mut self) {
        self.healthy_since = None;
    }
    pub fn tick(&mut self, now: Instant, active: bool) {
        self.stats.recent_device_losses = self
            .ring
            .iter()
            .flatten()
            .filter(|&&t| now.saturating_duration_since(t) <= WINDOW)
            .count() as u32;
        if !active || self.live.is_none() {
            self.interrupt();
            return;
        }
        let since = *self.healthy_since.get_or_insert(now);
        if self.stats.breaker == GpuBreakerState::Degraded
            && now.saturating_duration_since(since) >= Duration::from_secs(60)
        {
            self.stats.breaker = GpuBreakerState::Healthy;
        }
    }
    pub fn lose(&mut self, epoch: u64, now: Instant) {
        if !self.is_live(epoch) {
            return;
        }
        self.live = None;
        self.recovering = true;
        self.ring[self.next] = Some(now);
        self.next = (self.next + 1) % self.ring.len();
        self.tick(now, false);
        let s = &mut self.stats;
        s.device_losses = s.device_losses.saturating_add(1);
        match s.recent_device_losses {
            3 => {
                s.breaker = GpuBreakerState::Open;
                s.fault = Some(GpuRecoveryFault::RepeatedDeviceLoss {
                    losses: 3,
                    window_ms: WINDOW.as_millis() as u64,
                    last_epoch: epoch,
                });
            }
            2 => s.breaker = GpuBreakerState::Degraded,
            _ => {}
        }
    }
    pub fn requirements(
        &mut self,
        mut req: GpuDeviceRequirements,
    ) -> Result<GpuDeviceRequirements, GpuRecoveryFault> {
        if let Some(f) = self.stats.fault {
            return Err(f);
        }
        if self.stats.breaker == GpuBreakerState::Degraded {
            if req.contract == GpuShaderContract::Native {
                req.contract = GpuShaderContract::PortableWebGpu;
            }
            if req
                .required_features
                .intersects(wgpu::Features::EXPERIMENTAL_RAY_QUERY | wgpu::Features::SHADER_F16)
            {
                return Err(self.incompatible());
            }
            req.allow_auto_optional_features = false;
            req.experimental_ray_query = false;
            req.optional_features = wgpu::Features::empty();
            req.optional_immediate_size = 0;
        }
        Ok(req)
    }
    pub fn fail_request(
        &self,
        world: &mut nara_ecs::World,
        ticket: Option<nara_window::RecoveryTicket>,
    ) -> Result<(), nara_window::LifecycleError> {
        use nara_window::{LifecycleEvent as Event, LifecycleStateMachine, RecoveryResult};
        let event = ticket.map_or(Event::DeviceRequestFailed, |ticket| {
            Event::RecoveryFinished {
                ticket,
                result: RecoveryResult::Failed,
            }
        });
        world.insert_resource(self.stats);
        #[cfg(any(
            feature = "render-diagnostics",
            all(
                feature = "dev-runtime",
                any(windows, target_os = "linux", target_os = "macos")
            )
        ))]
        publish_health(world, None);
        world.resource::<LifecycleStateMachine>().record(event)?;
        Ok(())
    }
    pub fn incompatible(&mut self) -> GpuRecoveryFault {
        let fault = GpuRecoveryFault::IncompatibleRequirements;
        self.stats.fault = Some(fault);
        fault
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use GpuBreakerState::*;
    fn losses(times: &[u64]) -> (DeviceLossHistory, Instant) {
        let start = Instant::now();
        let mut h = DeviceLossHistory::default();
        for (i, ms) in times.iter().enumerate() {
            let now = start + Duration::from_millis(*ms);
            h.install(i as u64 + 1, now);
            h.lose(i as u64 + 1, now);
        }
        (h, start)
    }
    #[test]
    fn g01_first_loss() {
        let (h, _) = losses(&[0]);
        assert_eq!(h.stats.breaker, Healthy);
        assert_eq!(h.stats.device_losses, 1);
    }
    #[test]
    fn g02_backoff() {
        use nara_window::{
            LifecycleEvent as Event, LifecycleStateMachine, RecoveryPhase, RecoveryResult,
        };
        let m = LifecycleStateMachine::default();
        m.record(Event::ApplicationResumed).unwrap();
        m.record(Event::DeviceRequestFailed).unwrap();
        let mut now = 0;
        for delay in [100, 250, 500, 1000] {
            now += delay;
            let (deadline, ticket) = m.next_retry().unwrap();
            assert_eq!(deadline, now);
            m.record_at(Event::RetryDue { ticket }, now).unwrap();
            m.record(Event::RecoveryFinished {
                ticket,
                result: RecoveryResult::Failed,
            })
            .unwrap();
        }
        assert_eq!(m.gpu().phase, RecoveryPhase::Exhausted);
    }
    #[test]
    fn g03_across_installs() {
        let (h, _) = losses(&[0, 2000, 4000]);
        assert_eq!(h.stats.breaker, Open);
        assert_eq!(h.stats.device_recoveries, 2);
        assert_eq!(
            h.stats.fault,
            Some(GpuRecoveryFault::RepeatedDeviceLoss {
                losses: 3,
                window_ms: 10000,
                last_epoch: 3
            })
        );
    }
    #[test]
    fn g04_window_edge() {
        for (t, count) in [(10000, 2), (10001, 1)] {
            let (h, _) = losses(&[0, t]);
            assert_eq!(h.stats.recent_device_losses, count);
        }
    }
    #[test]
    fn g05_duplicate() {
        let (mut h, t) = losses(&[0]);
        h.lose(1, t);
        assert_eq!(h.stats.device_losses, 1);
    }
    #[test]
    fn g06_stale() {
        let (mut h, t) = losses(&[0]);
        h.install(2, t);
        h.lose(1, t);
        assert_eq!(h.live, Some(2));
        assert_eq!(h.stats.breaker, Healthy);
    }
    #[test]
    fn g07_suspend_without_loss() {
        let (mut h, t) = losses(&[]);
        h.install(1, t);
        h.tick(t, false);
        h.tick(t, true);
        assert_eq!(h.stats, Default::default());
    }
    #[test]
    fn g08_preserves_mandatory() {
        let (mut h, _) = losses(&[0, 2]);
        let req = GpuDeviceRequirements {
            contract: GpuShaderContract::Native,
            experimental_ray_query: true,
            optional_immediate_size: 32,
            optional_features: wgpu::Features::SHADER_F16,
            required_features: wgpu::Features::IMMEDIATES,
            required_limits: wgpu::Limits {
                max_immediate_size: 16,
                ..Default::default()
            },
            ..Default::default()
        };
        let r = h.requirements(req.clone()).unwrap();
        assert_eq!(r.required_limits, req.required_limits);
        assert_eq!(r.required_features, req.required_features);
        assert_eq!(r.contract, GpuShaderContract::PortableWebGpu);
        assert!(!r.experimental_ray_query && r.optional_features.is_empty());
        assert_eq!(r.optional_immediate_size, 0);
        assert!(!r.allow_auto_optional_features);
    }
    #[test]
    fn g09_strict() {
        let (mut h, _) = losses(&[0, 1]);
        let r = h
            .requirements(GpuDeviceRequirements {
                strict_contract: true,
                contract: GpuShaderContract::Native,
                ..Default::default()
            })
            .unwrap();
        assert!(r.strict_contract);
        assert_eq!(r.contract, GpuShaderContract::PortableWebGpu);
    }
    #[test]
    fn degraded_rejects_mandatory_f16_without_silently_downgrading() {
        let req = GpuDeviceRequirements {
            required_features: wgpu::Features::SHADER_F16,
            ..Default::default()
        };
        let (mut healthy, _) = losses(&[0]);
        assert_eq!(
            healthy.requirements(req.clone()).unwrap().required_features,
            req.required_features
        );
        let (mut degraded, _) = losses(&[0, 1]);
        assert_eq!(
            degraded.requirements(req).unwrap_err(),
            GpuRecoveryFault::IncompatibleRequirements
        );
        assert_eq!(
            degraded.stats.fault,
            Some(GpuRecoveryFault::IncompatibleRequirements)
        );
    }
    #[test]
    fn degraded_rejects_mandatory_ray_queries() {
        let (mut h, _) = losses(&[0, 1]);
        assert_eq!(
            h.requirements(GpuDeviceRequirements {
                required_features: wgpu::Features::EXPERIMENTAL_RAY_QUERY,
                experimental_ray_query: true,
                ..Default::default()
            })
            .unwrap_err(),
            GpuRecoveryFault::IncompatibleRequirements
        );
    }
    #[test]
    fn g10_latched_open() {
        let (mut h, t) = losses(&[0, 1, 2]);
        h.tick(t + Duration::from_secs(100), true);
        assert!(h.requirements(Default::default()).is_err());
        assert_eq!(h.stats.breaker, Open);
        assert!(h.live.is_none());
    }
    #[test]
    fn g11_continuous() {
        let (mut h, t) = losses(&[0, 1]);
        h.install(3, t + Duration::from_secs(1));
        for seconds in [60, 61] {
            h.tick(t + Duration::from_secs(seconds), true);
            assert_eq!(
                h.stats.breaker,
                if seconds == 60 { Degraded } else { Healthy }
            );
        }
        assert_eq!((h.stats.device_losses, h.stats.device_recoveries), (2, 2));
    }
    #[test]
    fn g11_suspension_interrupts_the_healthy_interval() {
        let (mut h, t) = losses(&[0, 1]);
        h.install(3, t + Duration::from_secs(1));
        h.interrupt();
        h.tick(t + Duration::from_secs(120), true);
        assert_eq!(h.stats.breaker, Degraded);
        h.tick(t + Duration::from_secs(180), true);
        assert_eq!(h.stats.breaker, Healthy);
        assert_eq!(h.stats.recent_device_losses, 0);
    }
    #[test]
    fn g12_no_double_retirement() {
        let (mut h, t) = losses(&[0, 1]);
        h.lose(2, t);
        h.install(3, t);
        h.lose(2, t);
        assert_eq!((h.stats.device_losses, h.stats.device_recoveries), (2, 2));
    }
    #[test]
    fn g13_shared_window_policy() {
        let (h, _) = losses(&[0, 11000, 22000, 22001, 22002]);
        assert_eq!(h.stats.breaker, Open);
        assert_eq!(h.stats.device_losses, 5);
    }
}
