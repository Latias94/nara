use super::*;
use nara_dev_runtime::publish_network_telemetry;
use nara_net::telemetry::{
    NET_SUMMARY_MAX_BYTES, NetComponentTelemetry, NetMode, NetObserveSnapshot, NetPeerTelemetry,
    NetSessionHealth,
};
use serde_json::Value;

fn sample() -> NetObserveSnapshot {
    NetObserveSnapshot {
        mode: NetMode::ModeBAuthoritative,
        health: NetSessionHealth::InGame,
        local_tick: 42,
        settled_tick: Some(39),
        trace_frames_retained: Some(12),
        peers: (0..10)
            .rev()
            .map(|peer_id| NetPeerTelemetry {
                peer_id,
                connected: true,
                ..Default::default()
            })
            .collect(),
        components: (0..11)
            .rev()
            .map(|component_id| NetComponentTelemetry {
                component_id,
                label: "private host text".into(),
                bytes_sent: u64::from(component_id / 2),
                bytes_received: 1,
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

fn query(
    s: &mut Session,
    view: ObserveView,
    limit: Option<usize>,
    max_bytes: Option<u32>,
) -> Response {
    let response = s.rpc(Request::Observe(ObserveRequest {
        view,
        filter: ObserveFilter {
            limit,
            ..Default::default()
        },
        max_bytes,
        fence: None,
    }));
    if matches!(response, Response::Observe(_)) {
        let payload = wire::encode_response(1, &response).unwrap().payload;
        assert!(payload.len() <= max_bytes.unwrap_or(DEFAULT_OBSERVE_SUMMARY_BYTES) as usize);
        assert!(!String::from_utf8_lossy(&payload).contains("private host text"));
    }
    response
}

#[test]
fn outer_world_publishes_perf_status_and_snapshot_without_requiring_rendering() {
    let mut s = Session::start(App::new());
    let missing = s.observe(ObserveView::Perf, Default::default());
    assert_eq!(missing.data.get("network"), Some(&Value::Null));
    assert!(
        s.observe(ObserveView::Status, Default::default())
            .data
            .get("network")
            .is_none()
    );
    s.mutate(|w| publish_network_telemetry(w, sample()));
    let Response::Observe(perf) = query(&mut s, ObserveView::Perf, None, None) else {
        panic!()
    };
    let net = &perf.data["network"];
    assert_eq!(net["local_tick"], 42);
    assert_eq!(net["peer_count"], 10);
    assert_eq!(net["trace_frames_retained"], 12);
    for field in [
        "rtt_ms",
        "packet_loss_pct",
        "physics_wakes",
        "ai_settled_effects",
    ] {
        assert_eq!(net.get(field), Some(&Value::Null));
    }
    for field in [
        "peers",
        "components",
        "trace",
        "inputs",
        "address",
        "secret",
    ] {
        assert!(net.get(field).is_none());
    }
    assert!(!perf.truncated);
    assert!(serde_json::to_vec(net).unwrap().len() <= NET_SUMMARY_MAX_BYTES);
    #[cfg(feature = "render-data")]
    for field in ["entity_count", "fixed_tick", "fixed_dt", "frame", "real_dt"] {
        assert!(perf.data.get(field).is_some());
    }
    #[cfg(all(feature = "render-data", feature = "asset"))]
    assert!(perf.data["residency"].is_object());
    assert!(perf.data["health"].is_object());
    #[cfg(not(feature = "render-data"))]
    assert_eq!(perf.data.as_object().unwrap().len(), 2);
    let Response::Observe(status) = query(&mut s, ObserveView::Status, Some(8), None) else {
        panic!()
    };
    assert_eq!(
        status.data["network"],
        serde_json::to_value(sample().compact_summary()).unwrap()
    );
    let Response::Observe(snapshot) = query(&mut s, ObserveView::Snapshot, Some(8), None) else {
        panic!()
    };
    assert_eq!(snapshot.data["perf"]["network"], *net);
    s.mutate(|w| publish_network_telemetry(w, NetObserveSnapshot::default()));
    assert_eq!(
        s.observe(ObserveView::Perf, Default::default()).data["network"]["local_tick"],
        0
    );
}

#[test]
fn focused_rows_have_independent_caps_and_stable_tie_breaks() {
    let mut s = Session::start(App::new());
    s.mutate(|w| publish_network_telemetry(w, sample()));
    for limit in [0, 2, 100] {
        let Response::Observe(r) = query(
            &mut s,
            ObserveView::Perf,
            Some(limit),
            Some(MAX_OBSERVE_FOCUSED_BYTES),
        ) else {
            panic!()
        };
        let net = &r.data["network"];
        if limit == 0 {
            assert!(!r.truncated);
            assert!(net.get("peers").is_none() && net.get("components").is_none());
            continue;
        }
        assert!(r.truncated);
        assert_eq!(r.total_items, 21);
        let ids = |rows: &str, id: &str| {
            net[rows]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| row[id].as_u64().unwrap())
                .collect::<Vec<_>>()
        };
        let count = limit.min(8);
        assert_eq!(
            ids("peers", "peer_id"),
            (0..count as u64).collect::<Vec<_>>()
        );
        assert_eq!(
            ids("components", "component_id"),
            [10, 8, 9, 6, 7, 4, 5, 2][..count]
        );
    }
}

#[test]
fn tight_budget_preserves_exactly_the_compact_summary_or_reports_an_error() {
    let mut s = Session::start(App::new());
    s.mutate(|w| publish_network_telemetry(w, sample()));
    let summary = serde_json::to_value(sample().compact_summary()).unwrap();
    for (view, path) in [
        (ObserveView::Perf, "/network"),
        (ObserveView::Snapshot, "/perf/network"),
    ] {
        let mut expected = s.observe(view, Default::default());
        *expected.data.pointer_mut(path).unwrap() = summary.clone();
        expected.truncated = true;
        let size = wire::encode_response(1, &Response::Observe(expected))
            .unwrap()
            .payload
            .len() as u32;
        let Response::Observe(r) = query(&mut s, view, None, Some(size)) else {
            panic!()
        };
        assert!(r.truncated);
        assert_eq!(r.data.pointer(path), Some(&summary));
        assert!(matches!(query(&mut s, view, None, Some(size - 1)),
            Response::Error { code, .. } if code == "budget_too_small"));
    }
}

#[test]
fn byte_pressure_trims_detail_before_the_summary() {
    let mut s = Session::start(App::new());
    let mut small = sample();
    small.peers.truncate(5);
    small.components.truncate(5);
    s.mutate(|w| publish_network_telemetry(w, small));
    let Response::Observe(full) = query(&mut s, ObserveView::Perf, Some(8), None) else {
        panic!()
    };
    assert!(!full.truncated);
    let Response::Observe(r) = query(&mut s, ObserveView::Perf, Some(8), Some(1400)) else {
        panic!()
    };
    assert!(r.truncated);
    assert_eq!(r.total_items, 10);
    let net = &r.data["network"];
    assert_eq!(net["local_tick"], 42);
    let returned =
        net["peers"].as_array().unwrap().len() + net["components"].as_array().unwrap().len();
    assert!((1..10).contains(&returned));
    for view in [
        ObserveView::Perf,
        ObserveView::Status,
        ObserveView::Snapshot,
    ] {
        assert!(
            matches!(query(&mut s, view, Some(8), Some(1)), Response::Error { code, .. } if code == "budget_too_small")
        );
    }
}
