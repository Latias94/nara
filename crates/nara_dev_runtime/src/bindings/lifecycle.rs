use super::view::*;
use crate::LifecycleTestHost;
use nara_window::{
    LifecycleGenerations, LifecycleStateMachine, LifecycleTransition, PlatformServiceState,
    PrimaryWindowId, WindowId, WindowViewportRegistry,
};

pub(super) fn machine(w: &World) -> Option<&LifecycleStateMachine> {
    w.get_resource::<LifecycleTestHost>()
        .map(LifecycleTestHost::lifecycle)
        .or_else(|| w.get_resource())
}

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
    let Some(m) = machine(w) else {
        return Ok(unavailable(q, s));
    };
    let query = q.filter.causal.as_ref().unwrap();
    let host = w.get_resource::<LifecycleTestHost>();
    let id = query.window.map(WindowId::new).unwrap_or_else(|| {
        if host.is_some() {
            WindowId::PRIMARY
        } else {
            w.get_resource::<PrimaryWindowId>()
                .map_or(WindowId::PRIMARY, |primary| primary.0)
        }
    });
    // Application and recovery state remain observable across window teardown.
    let window = m.window(id);
    let history = m.history();
    let mut data = json!({
        "available":true,"window":id.get(),"generations":generations(m.snapshot(Some(id))),
        "application":m.application() as u8,
        "gpu":{"phase":m.gpu().phase as u8,"attempts":m.gpu().attempts,"next_retry_ms":m.gpu().next_retry_ms},
        "audio":{"phase":m.audio().phase as u8,"attempts":m.audio().attempts},
        "surface":window.map(|v| v.surface as u8),"focused":window.map(|v| v.focused),
        "occluded":window.map(|v| v.occluded),"overwritten":history.overwritten()
    });
    if let Some(host) = host {
        data["elapsed_ms"] = json!(host.elapsed_ms);
        data["pressure"] = json!(host.pressure as u8);
    } else {
        if let Some(report) = w.get_resource::<nara_app::ResumeSimulationReport>() {
            data["elapsed_ms"] =
                json!(u64::try_from(report.suspended_duration.as_millis()).unwrap_or(u64::MAX));
        }
        if let Some(state) = w.get_resource::<PlatformServiceState>() {
            data["pressure"] = json!(state.memory_pressure as u8);
        }
        // The published viewport may lead the reducer's generation snapshot.
        if let Some(viewport) = w
            .get_resource::<WindowViewportRegistry>()
            .and_then(|r| r.get(id))
        {
            data["geometry_revision"] = json!(viewport.geometry_revision);
            let [left, top] = viewport.visible_rect.min;
            let [right, bottom] = viewport.visible_rect.max;
            data["visible_rect"] = json!([left, top, right, bottom]);
        }
    }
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
