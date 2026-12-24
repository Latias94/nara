use super::{view::*, *};
use nara_ui::{
    Ui, UiBindingDiagnostics, core::InputEvent, dispatch_synthetic_click, inspect_all_surfaces,
    inspect_surface, ui_hit_test,
};
pub(super) fn install(p: &mut DevRuntimeProviders) {
    p.register_observe_view(
        ObserveView::Ui,
        Arc::new(|w, q, s| {
            let report = w
                .get_non_send::<Ui>()
                .map(|ui| inspect_all_surfaces(ui, q.filter.limit.unwrap_or(128).min(512)))
                .unwrap_or_default();
            let mut data = json!(report);
            data["binding_diagnostics"] = json!(
                w.get_resource::<UiBindingDiagnostics>()
                    .map(|d| d
                        .entries
                        .iter()
                        .take(32)
                        .map(|e| format!("{e:?}"))
                        .collect::<Vec<_>>())
                    .unwrap_or_default()
            );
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
