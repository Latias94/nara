use super::{view::*, *};
use nara_ui::{
    Ui, UiBindingDiagnostics, core::InputEvent, dispatch_synthetic_click, inspect_all_surfaces,
    inspect_surface, ui_hit_test,
};
pub(super) fn install(p: &mut DevRuntimeProviders) {
    p.causal_views
        .entry(CausalDomain::Ui)
        .or_insert_with(|| Arc::new(causal));
    p.register_observe_view(
        ObserveView::Ui,
        Arc::new(|w, q, s| {
            let report = w
                .get_non_send::<Ui>()
                .map(|ui| inspect_all_surfaces(ui, q.filter.limit.unwrap_or(128).min(512)))
                .unwrap_or_default();
            let surfaces=report.surfaces.iter().map(|u|diagnostic_fields!(u;ui_id,node_count,
                layout_revision,logical_width,logical_height,scale_factor)).collect::<Vec<_>>();
            let nodes=report.nodes.iter().map(|n|diagnostic_fields!(n;node_id,parent_id,rect,
                clip_rect,visible,interactive,clipped_text,depth)).collect::<Vec<_>>();
            let data=json!({"surfaces":surfaces,"nodes":nodes,
                "binding_diagnostics":w.get_resource::<UiBindingDiagnostics>().map_or(0,|d|d.entries.len())});
            let mut r = response(q, s, report.surfaces.len(), report.surfaces.len(), data);
            r.truncated |= report.truncated;
            Ok(r)
        }),
    );
}
pub(super) fn dispatch(w: &mut World, kind: &SyntheticInputKind) -> Result<bool, String> {
    let (node, surface, text) = match kind {
        SyntheticInputKind::SemanticUiClick {
            node_id,
            surface_id,
        } => (node_id, surface_id, None),
        SyntheticInputKind::SemanticUiText {
            node_id,
            surface_id,
            text,
        } => (node_id, surface_id, Some(text)),
        _ => return Err("expected semantic input".into()),
    };
    let mut ui = w.get_non_send_mut::<Ui>().ok_or("UI unavailable")?;
    let mut target = None;
    for id in ui.surface_ids() {
        if surface
            .as_ref()
            .is_some_and(|key| *key != id.raw().to_string())
        {
            continue;
        }
        let report = inspect_surface(&ui, id, 4096).ok_or("surface unavailable")?;
        let summary = &report.surfaces[0];
        for n in report
            .nodes
            .iter()
            .filter(|n| n.node_id.to_string() == *node || n.key.as_ref() == Some(node))
        {
            let [x, y, width, height] = n.rect;
            let point = [x + width * 0.5, y + height * 0.5];
            let revision = Some(summary.layout_revision);
            let hit = ui_hit_test(&ui, id, point, summary.scale_factor, revision)
                .ok_or("UI hit test unavailable")?;
            if hit.stale_frame || hit.top_interactive != Some(n.node_id) {
                return Err("node stale, covered or not interactive".into());
            }
            if target
                .replace((id, point, summary.scale_factor, revision))
                .is_some()
            {
                return Err("ambiguous UI node".into());
            }
        }
    }
    let (id, point, scale, revision) = target.ok_or("unknown UI node")?;
    let receipt =
        dispatch_synthetic_click(&mut ui, id, point, scale, revision).ok_or("click failed")?;
    let consumed = accepted_click(receipt)?;
    if let Some(text) = text {
        let mut doc = ui.document_mut(id).ok_or("document unavailable")?;
        return Ok(doc
            .dispatch(InputEvent::TextCommit(text.as_str().into()))
            .consumed);
    }
    Ok(consumed)
}

fn accepted_click(receipt: nara_dev_protocol::ui_inspect::UiInputReceipt) -> Result<bool, String> {
    if let Some(error) = receipt.error {
        return Err(error);
    }
    if receipt.stale_rejected {
        return Err("stale layout".into());
    }
    Ok(receipt.consumed)
}

#[cfg(test)]
#[path = "../../tests/session_rpc/ui_receipt.rs"]
mod tests;

fn causal(w: &World, q: &ObserveRequest, s: SessionSampleStamp) -> Result<ObserveResponse, String> {
    let c = q.filter.causal.as_ref().unwrap();
    let published = w
        .get_resource::<crate::providers::ObservedCausality>()
        .and_then(|p| p.ui.as_ref());
    let ui = w.get_non_send::<Ui>().filter(|_| published.is_none());
    let Some(v) = published.map(|(v, _)| v.clone()).or_else(|| {
        ui.map(|ui| {
            if c.window.is_some() || c.seat.is_some() {
                let base = ui.causal_snapshot();
                ui.causal_snapshot_for(
                    nara_window::WindowId::new(c.window.unwrap_or(base.window)),
                    nara_input::InputSeatId::new(c.seat.unwrap_or(base.seat)),
                )
            } else {
                ui.causal_snapshot()
            }
        })
    }) else {
        return Ok(unavailable(q, s));
    };
    if !v.available
        || c.window.is_some_and(|id| id != v.window)
        || c.seat.is_some_and(|id| id != v.seat)
    {
        return Ok(unavailable(q, s));
    }
    let surfaces = v
        .surfaces
        .iter()
        .take(16)
        .map(|u| {
            diagnostic_fields!(u;surface_id,
        layout_revision,node_count,visible)
        })
        .collect::<Vec<_>>();
    let diagnostics = v
        .binding_diagnostics
        .iter()
        .take(16)
        .map(|b| json!({"code":b.code as u8,"node_id":b.node_id}))
        .collect::<Vec<_>>();
    let mut data = json!({
        "available":true,"window":v.window,"seat":v.seat,"surface_id":v.surface_id,
        "surfaces":surfaces,"binding_diagnostics":diagnostics,
        "focus":diagnostic_fields!(v.focus;scope_id,node_id,trapped,restore_node_id,modal_depth),
        "virtualization":diagnostic_fields!(v.virtualization;total_items,visible_items,
            mounted_items,pinned_items,first_visible),
        "ime":diagnostic_fields!(v.ime;enabled,composing,candidate_valid,client_current),
        "presentation":diagnostic_fields!(v.presentation;geometry_valid,geometry_revision,
            layout_revision,surface_generation,gpu_epoch,frame_index,presentation_sequence)
    });
    if c.mode == CausalMode::Why {
        let hit = q.filter.pick_screen_pos.and_then(|point| {
            let ui = ui?;
            let surface = v
                .surfaces
                .iter()
                .find(|u| Some(u.surface_id) == v.surface_id)?;
            let id = ui
                .surface_ids()
                .into_iter()
                .find(|id| id.raw() == surface.surface_id)?;
            let scale = inspect_surface(ui, id, 1)?.surfaces.first()?.scale_factor;
            ui_hit_test(ui, id, point, scale, Some(surface.layout_revision))
        });
        let target = c.target_id.or_else(|| hit.as_ref()?.top_interactive);
        data["why"] = if let Some(d) = target.and_then(|id| {
            published
                .and_then(|(_, why)| why.clone())
                .filter(|d| d.target_id == id)
                .or_else(|| ui?.causal_why(id))
        }) {
            let mut why = diagnostic_fields!(d;target_id,scope_id,blocking_scope_id,materialized,
                enabled,visible,top_interactive_id,requested_geometry,current_geometry,
                presented_geometry,consumed_by_scope);
            why["decision"] = json!(d.decision as u8);
            why["reason"] = json!(d.reason as u8);
            why["candidates"] = Value::Array(
                d.candidates
                    .iter()
                    .take(16)
                    .map(|i| diagnostic_fields!(i;node_id,eligible,rank))
                    .collect(),
            );
            why
        } else if let Some(hit) = hit {
            json!({"top_interactive_id":hit.top_interactive,"layout_revision":hit.layout_revision,
                "geometry_valid":!hit.stale_frame,"eligible":hit.top_interactive.is_some()})
        } else {
            missing_target()
        };
    }
    Ok(response(
        q,
        s,
        v.surfaces.len(),
        v.surfaces.len().min(16),
        data,
    ))
}
