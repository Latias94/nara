use super::{DevRuntimeProviders, view::*};
use nara_telemetry::{EngineHealthSnapshot, HealthPressureLevel, Measurement::Measured};
use std::sync::Arc;

/// The presentation host publishes the same sample it supplies to its diagnostics.
#[derive(nara_ecs::Resource, Default, Clone, Copy, Debug)]
pub struct ObservedEngineHealth(pub EngineHealthSnapshot);

impl ObservedEngineHealth {
    /// Build the pressure readings for development hosts without render diagnostics.
    pub fn from_pressure(
        w: &World,
        cpu: Option<nara_core::MemoryPressureLevel>,
        gpu: Option<nara_core::MemoryPressureLevel>,
    ) -> Self {
        use nara_core::MemoryPressureLevel as Level;
        use nara_window::{MemoryPressureLevel as Platform, PlatformServiceState};
        let platform = super::lifecycle::machine(w)
            .and_then(|m| m.cache_trims_since(0).1)
            .or_else(|| {
                w.get_resource::<PlatformServiceState>()
                    .map(|s| s.memory_pressure)
            })
            .map(|p| match p {
                Platform::Normal => Level::Nominal,
                Platform::Warning => Level::Elevated,
                Platform::Critical => Level::Critical,
            });
        let pressure = |level| {
            Measured(match level {
                Level::Nominal => HealthPressureLevel::Nominal,
                Level::Elevated => HealthPressureLevel::Elevated,
                Level::Critical => HealthPressureLevel::Critical,
            })
        };
        Self(EngineHealthSnapshot {
            cpu_pressure: cpu.max(platform).map(pressure).unwrap_or_default(),
            gpu_pressure: gpu.map(pressure).unwrap_or_default(),
            ..Default::default()
        })
    }

    /// Fill only missing domains. Preserve the host frame when observing it later.
    pub fn sample(w: &World, mut health: EngineHealthSnapshot) -> Self {
        if health.cpu_pressure == Default::default() {
            #[cfg(feature = "asset")]
            let cpu = w
                .get_resource::<nara_asset::MemoryLedgerResource>()
                .map(|l| l.pressure(nara_core::MemoryDomainClass::CpuLinear));
            #[cfg(not(feature = "asset"))]
            let cpu = None;
            health.cpu_pressure = Self::from_pressure(w, cpu, None).0.cpu_pressure;
        }
        #[cfg(feature = "asset")]
        if health.io_queued == Default::default()
            && let Some(server) = w.get_resource::<nara_asset::AssetServer>()
        {
            let io = server.io_scheduler_stats();
            health.set_io(io.queued_requests, io.in_flight_reads, io.rejected_requests);
        }
        #[cfg(feature = "audio")]
        if health.audio_underruns == Default::default()
            && health.audio_reopens == Default::default()
            && health.audio_reopen_failures == Default::default()
            && let Some(mixer) = w.get_resource::<nara_audio::AudioMixer>()
        {
            let d = mixer.backend_diagnostics();
            let underruns = (d.native_connected.is_some() || d.context_state.is_some())
                .then_some(d.underrun_count);
            health.set_audio(underruns, d.reopens, d.reopen_failures);
        }
        Self(health)
    }
}

pub(super) fn install(p: &mut DevRuntimeProviders) {
    p.register_observe_view(ObserveView::Perf, Arc::new(perf));
}

fn perf(w: &World, q: &ObserveRequest, s: SessionSampleStamp) -> Result<ObserveResponse, String> {
    #[cfg(not(feature = "render-data"))]
    let data = json!({});
    #[cfg(feature = "render-data")]
    let data = render_metrics(w, s);
    let mut data = data;
    let host = w
        .get_resource::<ObservedEngineHealth>()
        .copied()
        .unwrap_or_default();
    data["health"] = serde_json::to_value(ObservedEngineHealth::sample(w, host.0).0)
        .map_err(|e| e.to_string())?;
    if let Some(machine) = super::lifecycle::machine(w) {
        data["lifecycle_metrics"] = json!({"attempts":machine.gpu().attempts,"overwritten":machine.history().overwritten()});
    }
    if let Some(ledger) = w.get_resource::<nara_input::InputCorrelationLedger>() {
        data["input_metrics"] = json!({"overwritten":ledger.overwritten()});
    }
    #[cfg(feature = "net")]
    if let Some(ObservedNetworkTelemetry(sample)) = w.get_resource() {
        let mut data = data;
        let mut network = json!(sample.compact_summary());
        network["total_replay_steps"] = json!(sample.total_replay_steps);
        network["tx_bytes_per_sec"] = json!(sample.tx_bytes_per_sec);
        network["rx_bytes_per_sec"] = json!(sample.rx_bytes_per_sec);
        network["aoi_visible_entities"] = json!(sample.aoi_visible_entities);
        network["aoi_quarantined_entities"] = json!(sample.aoi_quarantined_entities);
        network["physics_soft_reconciles"] = json!(sample.physics_soft_reconciles);
        network["physics_hard_rollbacks"] = json!(sample.physics_hard_rollbacks);
        network["physics_wakes"] = json!(sample.physics_wakes);
        network["ai_settled_effects"] = json!(sample.ai_settled_effects);
        network["trace_frames_retained"] = json!(sample.trace_frames_retained);
        if serde_json::to_vec(&network)
            .map_err(|e| e.to_string())?
            .len()
            > nara_net::telemetry::NET_SUMMARY_MAX_BYTES
        {
            network = json!(sample.compact_summary());
        }
        let limit = q.filter.limit.unwrap_or_default();
        let (total, returned) = if limit > 0 {
            let (peers, peer_count, _) = sample.bounded_peers(limit);
            let (components, component_count, _) = sample.bounded_components(limit);
            network["peers"] = json!(peers);
            // Labels are arbitrary host strings. Only project numeric diagnostics.
            network["components"] = Value::Array(
                components
                    .iter()
                    .map(|c| {
                        json!({
                            "component_id": c.component_id, "updates_sent": c.updates_sent,
                            "updates_received": c.updates_received, "bytes_sent": c.bytes_sent,
                            "bytes_received": c.bytes_received
                        })
                    })
                    .collect(),
            );
            (peer_count + component_count, peers.len() + components.len())
        } else {
            (1, 1)
        };
        data["network"] = network;
        return Ok(response(q, s, total, returned, data));
    }
    #[cfg(feature = "net")]
    let data = {
        let mut data = data;
        data["network"] = Value::Null;
        data
    };
    Ok(response(q, s, 1, 1, data))
}

#[cfg(feature = "render-data")]
fn render_metrics(w: &World, s: SessionSampleStamp) -> Value {
    let fixed = w.get_resource::<nara_app::FixedTime>();
    let real = w.get_resource::<nara_app::RealTime>();
    let data = json!({
        "entity_count":w.entities().len(),"fixed_tick":s.fixed_tick,
        "fixed_dt":fixed.map(|f|f.timestep().as_secs_f64()),
        "frame":real.map(|t|t.frame),"real_dt":real.map(|t|t.delta_seconds())
    });
    #[cfg(feature = "asset")]
    let data = {
        use nara_asset::{
            Assets,
            image::ImageAsset,
            model::{Material3dAsset, MeshAsset},
        };
        let mut data = data;
        data["residency"] = json!({
            "meshes":w.get_resource::<Assets<MeshAsset>>().map(|a|a.len()),
            "materials":w.get_resource::<Assets<Material3dAsset>>().map(|a|a.len()),
            "images":w.get_resource::<Assets<ImageAsset>>().map(|a|a.len())
        });
        data
    };
    data
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_telemetry::{
        HealthGpuBreakerState, HealthResolutionTimingSource, Measurement, ReasonCode,
    };

    fn observe(world: &World) -> EngineHealthSnapshot {
        let request = ObserveRequest {
            view: ObserveView::Perf,
            filter: Default::default(),
            fence: None,
            max_bytes: None,
        };
        let response = perf(world, &request, Default::default()).unwrap();
        serde_json::from_value(response.data["health"].clone()).unwrap()
    }

    #[test]
    fn perf_round_trips_host_and_live_providers() {
        let mut world = World::new();
        assert_eq!(observe(&world), EngineHealthSnapshot::default());
        let mut host = EngineHealthSnapshot::default();
        host.gpu_breaker.set_open();
        host.set_device_counts(3, 2, 3);
        host.gpu_pressure.set_critical();
        host.set_pacing(2, 2);
        host.set_drs_scale(0.75);
        host.drs_timing_source.set_timestamp();
        host.set_audio(Some(4), Some(1), Some(0));
        world.insert_resource(ObservedEngineHealth(host));
        assert_eq!(observe(&world), host);
        world.insert_resource(nara_window::PlatformServiceState {
            memory_pressure: nara_window::MemoryPressureLevel::Warning,
            ..Default::default()
        });
        let sample = observe(&world);
        assert_eq!(sample.cpu_pressure, Measured(HealthPressureLevel::Elevated));
        assert_eq!(sample.gpu_breaker, Measured(HealthGpuBreakerState::Open));
        assert_eq!(sample.drs_scale_bps, Measured(7500));
        assert_eq!(
            sample.drs_timing_source,
            Measured(HealthResolutionTimingSource::GpuTimestamp)
        );
        assert_eq!(sample.audio_underruns, Measured(4));
        assert_eq!(sample.audio_reopen_failures, Measured(0));
        assert_eq!(
            sample.io_queued,
            Measurement::Unavailable(ReasonCode::MissingProvider)
        );
        #[cfg(feature = "asset")]
        {
            let ledger = nara_core::MemoryLedger::new(nara_core::MemoryCeilingProfile::MinimalTest);
            let reservation =
                ledger.record_unbounded(nara_core::MemoryDomain::CpuImageDecode, 64 << 20);
            world.insert_resource(nara_asset::MemoryLedgerResource::new(ledger));
            assert_eq!(
                observe(&world).cpu_pressure,
                Measured(HealthPressureLevel::Critical)
            );
            drop(reservation);
            assert_eq!(
                observe(&world).cpu_pressure,
                Measured(HealthPressureLevel::Elevated)
            );
            world.insert_resource(nara_asset::AssetServer::new());
            let sample = observe(&world);
            assert_eq!(sample.io_queued, Measured(0));
            assert_eq!(sample.io_in_flight, Measured(0));
            assert_eq!(sample.io_rejected, Measured(0));
        }
        #[cfg(feature = "audio")]
        {
            world.remove_resource::<ObservedEngineHealth>();
            world.insert_resource(nara_audio::AudioMixer::mock().unwrap());
            let sample = observe(&world);
            for field in [
                sample.audio_underruns,
                sample.audio_reopens,
                sample.audio_reopen_failures,
            ] {
                assert_eq!(field, Measurement::Unavailable(ReasonCode::MissingProvider));
            }
        }
    }
}
