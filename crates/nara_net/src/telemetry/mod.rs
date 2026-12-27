//! Pure-data, headless-safe networking telemetry DTOs and optional trace recording.
//!
//! This module requires zero ECS, rendering, or transport dependencies so `nara_dev_runtime`
//! can publish `ObserveView::Perf.network` and `ObserveView::Status.network` in minimal
//! headless builds while keeping `tools/list` strictly below the 8,192 B MCP budget.

use serde::{Deserialize, Serialize};

#[cfg(feature = "trace")]
pub mod recorder;

/// Maximum serialized byte budget for the default network summary object.
pub const NET_SUMMARY_MAX_BYTES: usize = 1024;
/// Maximum focused peer rows returned in a single observe response.
pub const NET_MAX_FOCUSED_PEERS: usize = 8;
/// Maximum focused component rows returned in a single observe response.
pub const NET_MAX_FOCUSED_COMPONENTS: usize = 8;
/// Default bounded frame retention for [`recorder::NetTraceRecorder`].
pub const NET_TRACE_DEFAULT_CAPACITY_FRAMES: usize = 120;

/// Active networking topology mode reported to diagnostics and MCP observers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetMode {
    #[default]
    Idle,
    ModeAArena,
    ModeBAuthoritative,
    ModeCRelay,
}

/// High-level lifecycle health of the active network session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetSessionHealth {
    #[default]
    Idle,
    Connecting,
    InGame,
    Resyncing,
    Disconnected,
    Poisoned,
}

/// Privacy-safe per-peer diagnostics (no raw addresses, secrets, or user inputs).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct NetPeerTelemetry {
    pub peer_id: u32,
    pub connected: bool,
    pub rtt_ms: Option<f32>,
    pub jitter_ms: Option<f32>,
    pub packet_loss_pct: Option<f32>,
    pub tx_bytes_per_sec: Option<u64>,
    pub rx_bytes_per_sec: Option<u64>,
    pub ack_lag_ticks: Option<u32>,
    pub quarantined_entities: Option<u32>,
}

/// Per-component replication bandwidth and reconciliation statistics.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct NetComponentTelemetry {
    pub component_id: u32,
    pub label: String,
    pub updates_sent: u64,
    pub updates_received: u64,
    pub bytes_sent: u64,
    pub bytes_received: u64,
}

/// Pure-data snapshot published by network hosts into an observed world.
///
/// All unmeasured quantities use `Option` (serialized as JSON `null`) so callers never confuse
/// missing instrumentation with zero faults.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct NetObserveSnapshot {
    pub mode: NetMode,
    pub health: NetSessionHealth,
    pub local_tick: u64,
    pub settled_tick: Option<u64>,
    pub rollback_count: u64,
    pub max_rollback_depth: Option<u32>,
    pub total_replay_steps: u64,
    pub desync_count: u64,
    pub rtt_ms: Option<f32>,
    pub packet_loss_pct: Option<f32>,
    pub tx_bytes_per_sec: Option<u64>,
    pub rx_bytes_per_sec: Option<u64>,
    pub aoi_visible_entities: Option<u32>,
    pub aoi_quarantined_entities: Option<u32>,
    pub physics_soft_reconciles: Option<u64>,
    pub physics_hard_rollbacks: Option<u64>,
    pub physics_wakes: Option<u64>,
    pub ai_settled_effects: Option<u64>,
    pub trace_frames_retained: Option<u32>,
    pub peers: Vec<NetPeerTelemetry>,
    pub components: Vec<NetComponentTelemetry>,
}

impl NetObserveSnapshot {
    /// Returns a compact, bounded status summary suitable for `ObserveView::Status.network`.
    #[must_use]
    pub fn compact_summary(&self) -> NetObserveSummary {
        NetObserveSummary {
            mode: self.mode,
            health: self.health,
            local_tick: self.local_tick,
            settled_tick: self.settled_tick,
            rollback_count: self.rollback_count,
            max_rollback_depth: self.max_rollback_depth,
            desync_count: self.desync_count,
            rtt_ms: self.rtt_ms,
            packet_loss_pct: self.packet_loss_pct,
            peer_count: self.peers.len() as u32,
        }
    }

    /// Returns a deterministically ordered and bounded copy of peer telemetry rows.
    #[must_use]
    pub fn bounded_peers(&self, limit: usize) -> (Vec<NetPeerTelemetry>, usize, bool) {
        let mut sorted = self.peers.clone();
        sorted.sort_by_key(|peer| peer.peer_id);
        let total = sorted.len();
        let cap = limit.min(NET_MAX_FOCUSED_PEERS);
        let truncated = total > cap;
        sorted.truncate(cap);
        (sorted, total, truncated)
    }

    /// Returns a deterministically ordered and bounded copy of component telemetry rows.
    #[must_use]
    pub fn bounded_components(&self, limit: usize) -> (Vec<NetComponentTelemetry>, usize, bool) {
        let mut sorted = self.components.clone();
        sorted.sort_by(|a, b| {
            b.bytes_sent
                .saturating_add(b.bytes_received)
                .cmp(&a.bytes_sent.saturating_add(a.bytes_received))
                .then_with(|| a.component_id.cmp(&b.component_id))
        });
        let total = sorted.len();
        let cap = limit.min(NET_MAX_FOCUSED_COMPONENTS);
        let truncated = total > cap;
        sorted.truncate(cap);
        (sorted, total, truncated)
    }
}

/// Compact summary embedded into `ObserveView::Status` (well under 1 KiB).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct NetObserveSummary {
    pub mode: NetMode,
    pub health: NetSessionHealth,
    pub local_tick: u64,
    pub settled_tick: Option<u64>,
    pub rollback_count: u64,
    pub max_rollback_depth: Option<u32>,
    pub desync_count: u64,
    pub rtt_ms: Option<f32>,
    pub packet_loss_pct: Option<f32>,
    pub peer_count: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_snapshot_keeps_unmeasured_fields_none_and_summary_compact() {
        let snap = NetObserveSnapshot::default();
        assert!(snap.rtt_ms.is_none());
        assert!(snap.packet_loss_pct.is_none());
        assert!(snap.physics_wakes.is_none());
        let summary = snap.compact_summary();
        assert_eq!(summary.peer_count, 0);
    }

    #[test]
    fn bounded_peers_and_components_sort_and_truncate_deterministically() {
        let mut snap = NetObserveSnapshot::default();
        for id in (0..12).rev() {
            snap.peers.push(NetPeerTelemetry {
                peer_id: id,
                connected: true,
                ..Default::default()
            });
            snap.components.push(NetComponentTelemetry {
                component_id: id,
                label: format!("comp_{id}"),
                bytes_sent: u64::from(id) * 10,
                ..Default::default()
            });
        }
        let (peers, total_p, trunc_p) = snap.bounded_peers(100);
        assert_eq!(total_p, 12);
        assert!(trunc_p);
        assert_eq!(peers.len(), NET_MAX_FOCUSED_PEERS);
        assert_eq!(peers[0].peer_id, 0);
        assert_eq!(peers[7].peer_id, 7);

        let (comps, total_c, trunc_c) = snap.bounded_components(100);
        assert_eq!(total_c, 12);
        assert!(trunc_c);
        assert_eq!(comps.len(), NET_MAX_FOCUSED_COMPONENTS);
        assert_eq!(comps[0].component_id, 11);
    }
}
