//! Arena rooms use a no-op sink internally. Bracket every host advance explicitly,
//! including advances which replay before a wait or failure.

use super::{
    NET_TRACE_DEFAULT_CAPACITY_FRAMES, NetComponentTelemetry, NetMode, NetObserveSnapshot,
    NetPeerTelemetry, NetSessionHealth,
};
use reelback::wire::SchemaTable;
use reelback_core::{
    BeforeFrame, CompletedTick, TelemetryEvent, TelemetrySink, TransportTelemetry,
};
use reelback_trace::{TraceCategory, TraceFrameMetrics, TraceRecorder, TraceTickFrame};

#[derive(Clone, Copy, Debug)]
pub struct NetTraceConfig {
    /// Zero disables frame retention while keeping summary publication available.
    pub capacity_frames: usize,
}

impl Default for NetTraceConfig {
    fn default() -> Self {
        Self {
            capacity_frames: NET_TRACE_DEFAULT_CAPACITY_FRAMES,
        }
    }
}

/// Tick coordinates are Reelback completed ticks. Report each event once, via
/// either the sink or the corresponding explicit host hook.
pub struct NetTraceRecorder {
    trace: TraceRecorder,
    latest: NetObserveSnapshot,
    pending: Option<NetObserveSnapshot>,
}

impl Default for NetTraceRecorder {
    fn default() -> Self {
        Self::new(NetTraceConfig::default())
    }
}

impl NetTraceRecorder {
    pub fn new(config: NetTraceConfig) -> Self {
        Self::with_schema(config, "nara", 60, &SchemaTable::new())
    }

    pub fn with_schema(
        config: NetTraceConfig,
        label: &str,
        tick_hz: u16,
        schema: &SchemaTable,
    ) -> Self {
        Self {
            trace: TraceRecorder::new(label, tick_hz, schema, config.capacity_frames),
            latest: NetObserveSnapshot::default(),
            pending: None,
        }
    }

    /// Read-only access for offline trace export.
    pub fn trace(&self) -> &TraceRecorder {
        &self.trace
    }

    pub fn begin_tick(&mut self, tick: u64) {
        self.begin_tick_at(CompletedTick(tick), 0);
    }

    /// Discard an unfinished advance. Counters and session state persist, while
    /// gauges and detail rows describe only the current sample.
    pub fn begin_tick_at(&mut self, tick: CompletedTick, timestamp_us: u64) {
        self.trace.begin_tick(tick, timestamp_us);
        self.pending = Some(NetObserveSnapshot {
            local_tick: tick.0,
            rtt_ms: None,
            packet_loss_pct: None,
            tx_bytes_per_sec: None,
            rx_bytes_per_sec: None,
            aoi_visible_entities: None,
            aoi_quarantined_entities: None,
            peers: Vec::new(),
            components: Vec::new(),
            ..self.latest
        });
    }

    pub fn record_session(
        &mut self,
        mode: NetMode,
        health: NetSessionHealth,
        settled_tick: Option<u64>,
    ) {
        if let Some(s) = &mut self.pending {
            s.mode = mode;
            s.health = health;
            s.settled_tick = settled_tick;
        }
    }

    /// Rates are measured separately by the host. Driver byte counters are cumulative.
    pub fn record_transport(
        &mut self,
        sample: &TransportTelemetry,
        tx_bytes_per_sec: Option<u64>,
        rx_bytes_per_sec: Option<u64>,
    ) {
        if let Some(s) = &mut self.pending {
            self.trace.record_transport_telemetry(sample);
            s.rtt_ms = sample.smoothed_rtt_us.map(|us| us as f32 / 1000.0);
            s.packet_loss_pct = sample.packet_loss_ppm.map(|ppm| ppm as f32 / 10_000.0);
            s.tx_bytes_per_sec = tx_bytes_per_sec;
            s.rx_bytes_per_sec = rx_bytes_per_sec;
        }
    }

    pub fn record_peer(&mut self, peer: NetPeerTelemetry) {
        if let Some(s) = &mut self.pending {
            s.peers.push(peer);
        }
    }

    /// Use host-assigned diagnostics IDs. Wire component IDs are 64-bit and cannot
    /// be narrowed safely to the 32-bit observation IDs.
    pub fn record_component(&mut self, component: NetComponentTelemetry) {
        if let Some(s) = &mut self.pending {
            s.components.push(component);
        }
    }

    pub fn record_telemetry_event(&mut self, event: TelemetryEvent) {
        let Some(s) = &mut self.pending else { return };
        self.trace.on_event(event);
        match event {
            TelemetryEvent::RollbackExecuted { steps, .. } => {
                s.rollback_count = s.rollback_count.saturating_add(1);
                s.total_replay_steps = s.total_replay_steps.saturating_add(u64::from(steps));
                s.max_rollback_depth = Some(s.max_rollback_depth.unwrap_or_default().max(steps));
            }
            TelemetryEvent::DesyncDetected { .. } => {
                s.desync_count = s.desync_count.saturating_add(1)
            }
            _ => {}
        }
    }

    /// Supply the replay delta for one transaction, including work before a wait.
    pub fn record_rollback(&mut self, restore_frame: BeforeFrame, steps: u32) {
        self.record_telemetry_event(TelemetryEvent::RollbackExecuted {
            restore_frame,
            steps,
        });
    }

    /// One actual physics correction. A hard correction is distinct from a replay.
    pub fn record_physics_reconcile(&mut self, hard_rollback: bool, woke_body: bool) {
        if let Some(s) = &mut self.pending {
            increment(&mut s.physics_soft_reconciles, u64::from(!hard_rollback));
            increment(&mut s.physics_hard_rollbacks, u64::from(hard_rollback));
            self.trace.record_custom_event(
                TraceCategory::Reconcile,
                6,
                u64::from(hard_rollback),
                u64::from(woke_body),
            );
            increment(&mut s.physics_wakes, u64::from(woke_body));
        }
    }

    pub fn record_aoi(&mut self, visible: u32, quarantined: u32) {
        if let Some(s) = &mut self.pending {
            s.aoi_visible_entities = Some(visible);
            s.aoi_quarantined_entities = Some(quarantined);
            self.trace.record_custom_event(
                TraceCategory::Scope,
                7,
                visible.into(),
                quarantined.into(),
            );
        }
    }

    pub fn record_ai_settlement(&mut self, settled_tick: u64, new_effects: u64) {
        if let Some(s) = &mut self.pending {
            s.settled_tick = Some(settled_tick);
            increment(&mut s.ai_settled_effects, new_effects);
            self.trace
                .record_custom_event(TraceCategory::Custom, 8, settled_tick, new_effects);
        }
    }

    pub fn finish_tick(&mut self) -> Option<&TraceTickFrame> {
        let mut sample = self.pending.take()?;
        sample.peers.sort_by_key(|p| p.peer_id);
        sample.components.sort_by_key(|c| {
            (
                std::cmp::Reverse(c.bytes_sent.saturating_add(c.bytes_received)),
                c.component_id,
            )
        });
        let wakes = sample
            .physics_wakes
            .unwrap_or_default()
            .saturating_sub(self.latest.physics_wakes.unwrap_or_default());
        self.trace.set_frame_metrics(TraceFrameMetrics {
            reconcile_wakes: u32::try_from(wakes).unwrap_or(u32::MAX),
            ..Default::default()
        });
        self.latest = sample;
        self.trace.finish_tick()
    }

    #[must_use]
    pub fn snapshot(&self) -> NetObserveSnapshot {
        NetObserveSnapshot {
            trace_frames_retained: Some(
                u32::try_from(self.trace.frames().len()).unwrap_or(u32::MAX),
            ),
            ..self.latest.clone()
        }
    }
}

impl TelemetrySink for NetTraceRecorder {
    fn on_event(&mut self, event: TelemetryEvent) {
        self.record_telemetry_event(event);
    }
}

fn increment(counter: &mut Option<u64>, delta: u64) {
    *counter = Some(counter.unwrap_or_default().saturating_add(delta));
}

#[cfg(test)]
mod tests {
    use super::*;
    use reelback_core::PeerId;

    #[test]
    fn history_evicts_without_losing_session_totals() {
        assert_eq!(NetTraceConfig::default().capacity_frames, 120);
        for capacity in [120, 2, 0] {
            let mut r = NetTraceRecorder::new(NetTraceConfig {
                capacity_frames: capacity,
            });
            for tick in 1..=125 {
                r.begin_tick(tick);
                r.record_rollback(BeforeFrame(tick), 1);
                r.finish_tick();
            }
            let frames = r.trace().frames();
            assert_eq!(frames.len(), capacity);
            if capacity > 0 {
                assert_eq!(frames[0].tick.0, 126 - capacity as u64);
                assert_eq!(frames.back().unwrap().tick.0, 125);
            }
            assert_eq!(r.snapshot().trace_frames_retained, Some(capacity as u32));
            assert_eq!(r.snapshot().rollback_count, 125);
        }
    }

    #[test]
    fn only_completed_ticks_publish_events() {
        let mut r = NetTraceRecorder::default();
        let event = TelemetryEvent::DesyncDetected {
            peer: PeerId(3),
            tick: CompletedTick(1),
        };
        r.on_event(event);
        r.begin_tick(1);
        r.on_event(event);
        assert_eq!(r.snapshot().desync_count, 0);
        r.begin_tick_at(CompletedTick(2), 500);
        r.record_telemetry_event(event);
        r.record_rollback(BeforeFrame(0), 3);
        r.on_event(TelemetryEvent::BudgetDrop {
            lane: reelback_core::Lane::UnreliableFast,
            bytes: 5,
        });
        let frame = r.finish_tick().unwrap();
        assert_eq!(frame.timestamp_us, 500);
        assert_eq!(frame.events.len(), 3);
        assert_eq!((frame.rollback_steps, frame.budget_drops), (3, 1));
        r.on_event(event);
        assert!(r.finish_tick().is_none());
        assert_eq!(r.snapshot().desync_count, 1);
        assert_eq!(r.snapshot().trace_frames_retained, Some(1));
    }

    #[test]
    fn snapshot_separates_unknown_gauges_and_cumulative_measurements() {
        let mut r = NetTraceRecorder::default();
        assert_eq!(r.snapshot().physics_wakes, None);
        r.begin_tick(10);
        r.record_session(NetMode::ModeAArena, NetSessionHealth::InGame, None);
        r.record_transport(
            &TransportTelemetry {
                smoothed_rtt_us: Some(12500),
                packet_loss_ppm: Some(75000),
                ..Default::default()
            },
            Some(30),
            None,
        );
        r.record_rollback(BeforeFrame(6), 5);
        r.record_rollback(BeforeFrame(9), 2);
        r.record_physics_reconcile(false, false);
        r.record_physics_reconcile(true, true);
        r.record_aoi(15, 0);
        r.record_ai_settlement(7, 3);
        for id in [3, 2, 1] {
            r.record_peer(NetPeerTelemetry {
                peer_id: id,
                ..Default::default()
            });
            r.record_component(NetComponentTelemetry {
                component_id: id,
                bytes_sent: u64::from(id == 2),
                ..Default::default()
            });
        }
        assert_eq!(r.finish_tick().unwrap().reconcile_wakes, 1);
        let s = r.snapshot();
        assert_eq!(
            (s.mode, s.health),
            (NetMode::ModeAArena, NetSessionHealth::InGame)
        );
        assert_eq!(
            (s.local_tick, s.settled_tick, s.ai_settled_effects),
            (10, Some(7), Some(3))
        );
        assert_eq!(
            (s.rollback_count, s.total_replay_steps, s.max_rollback_depth),
            (2, 7, Some(5))
        );
        assert_eq!(
            (
                s.physics_soft_reconciles,
                s.physics_hard_rollbacks,
                s.physics_wakes
            ),
            (Some(1), Some(1), Some(1))
        );
        assert_eq!(
            (s.aoi_visible_entities, s.aoi_quarantined_entities),
            (Some(15), Some(0))
        );
        assert_eq!(
            (
                s.rtt_ms,
                s.packet_loss_pct,
                s.tx_bytes_per_sec,
                s.rx_bytes_per_sec
            ),
            (Some(12.5), Some(7.5), Some(30), None)
        );
        assert_eq!(
            s.peers.iter().map(|p| p.peer_id).collect::<Vec<_>>(),
            [1, 2, 3]
        );
        assert_eq!(
            s.components
                .iter()
                .map(|c| c.component_id)
                .collect::<Vec<_>>(),
            [2, 1, 3]
        );
        r.begin_tick(11);
        assert_eq!(r.finish_tick().unwrap().reconcile_wakes, 0);
        assert_eq!(r.snapshot().physics_wakes, Some(1));
        assert_eq!(r.snapshot().rtt_ms, None);
        assert_eq!(r.snapshot().ai_settled_effects, Some(3));
    }
}
