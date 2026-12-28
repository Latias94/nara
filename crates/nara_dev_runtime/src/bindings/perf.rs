use super::{DevRuntimeProviders, view::*};
use std::sync::Arc;

pub(super) fn install(p: &mut DevRuntimeProviders) {
    p.register_observe_view(ObserveView::Perf, Arc::new(perf));
}

fn perf(w: &World, q: &ObserveRequest, s: SessionSampleStamp) -> Result<ObserveResponse, String> {
    #[cfg(not(feature = "render-data"))]
    let data = json!({});
    #[cfg(feature = "render-data")]
    let data = render_metrics(w, s);
    let mut data = data;
    if let Some(host) = w.get_resource::<crate::LifecycleTestHost>() {
        let machine = host.lifecycle();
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
