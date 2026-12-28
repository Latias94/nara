use super::view::*;
use crate::LifecycleTestHost;
use nara_window::{LifecycleGenerations, LifecycleTransition, WindowId};

fn generations(g: LifecycleGenerations) -> Value {
    json!([
        g.window_generation,
        g.surface_generation,
        g.geometry_revision,
        g.gpu_epoch,
        g.audio_epoch
    ])
}
fn row(t: &LifecycleTransition) -> Value {
    json!({
        "sequence":t.sequence,"frame_index":t.frame_index,"fixed_tick":t.fixed_tick,
        "window":t.window.map(WindowId::get),"kind":t.kind as u8,"outcome":t.outcome as u8,
        "reason":t.reason as u8,"generations":generations(t.generations),
        "attempt":t.attempt,"retry_after_ms":t.retry_after_ms
    })
}
pub(super) fn observe(
    w: &World,
    q: &ObserveRequest,
    s: SessionSampleStamp,
) -> Result<ObserveResponse, String> {
    let Some(host) = w.get_resource::<LifecycleTestHost>() else {
        return Ok(unavailable(q, s));
    };
    let query = q.filter.causal.as_ref().unwrap();
    let m = host.lifecycle();
    let id = WindowId::new(query.window.unwrap_or(1));
    let Some(window) = m.window(id) else {
        return Ok(unavailable(q, s));
    };
    let history = m.history();
    let mut data = json!({
        "available":true,"window":id.get(),"generations":generations(m.snapshot(Some(id))),
        "application":m.application() as u8,
        "gpu":{"phase":m.gpu().phase as u8,"attempts":m.gpu().attempts,"next_retry_ms":m.gpu().next_retry_ms},
        "audio":{"phase":m.audio().phase as u8,"attempts":m.audio().attempts},
        "surface":window.surface as u8,"focused":window.focused,"occluded":window.occluded,
        "elapsed_ms":host.elapsed_ms,"pressure":host.pressure as u8,"overwritten":history.overwritten()
    });
    let mut events = history
        .iter()
        .filter(|t| query.window.is_none() || t.window.is_none_or(|i| i == id));
    let mut total = 1;
    let mut returned = 1;
    match query.mode {
        CausalMode::History => {
            let rows = events
                .filter(|t| t.sequence > query.since.unwrap_or(0))
                .collect::<Vec<_>>();
            total = rows.len();
            returned = total.min(q.filter.limit.unwrap_or(8));
            data["history"] = Value::Array(rows.into_iter().take(returned).map(row).collect());
        }
        CausalMode::Why => {
            data["why"] = events
                .find(|t| Some(t.sequence) == query.target_id)
                .map(row)
                .unwrap_or_else(missing_target)
        }
        CausalMode::Summary => (),
    }
    Ok(response(q, s, total, returned, json!({"lifecycle":data})))
}
