use nara_ui::{
    Ui, UiDocument,
    core::{KeyCode, KeyStroke},
    dispatch_synthetic_click, dispatch_synthetic_key, inspect_all_surfaces, inspect_surface,
    observe_ui_summary, parse_blueprint, ui_hit_test,
};

const PANEL: &str = r#"@fret(1)
action launch() = "flight.launch"
export component Hud() {
    col(key: "panel", w: 240px, h: 120px) {
        button(key: "launch", label: "Launch", w: 120px, h: 40px) {
            on click => emit launch()
        }
        text("Ready", key: "status", w: 120px, h: 32px)
    }
}"#;

const ISSUES: &str = r#"@fret(1)
export component Hud() {
    col(key: "root", w: 240px, h: 192px) {
        stack(key: "stack", w: 140px, h: 40px) {
            button(key: "back", label: "Back", w: 100px, h: 40px)
            button(key: "front", label: "Front", w: 100px, h: 40px)
            frame(key: "transparent", opacity: 0, hit: .none, w: 100px, h: 40px)
        }
        text("Unbreakable", key: "small", w: 12px, h: 6px, font_size: 18px)
        stack(key: "clip", w: 40px, h: 32px, overflow: .clip) {
            rich_text(rich([span("Out"), span("side", font_weight: 700)]), key: "wide", w: 100px, h: 30px)
        }
        frame(key: "zero", w: 0px, h: 20px)
    }
}"#;

fn document(source: &str) -> UiDocument {
    UiDocument::new(parse_blueprint(source).unwrap(), "Hud").unwrap()
}

fn prepared(source: &str, scale: f32) -> UiDocument {
    let mut doc = document(source);
    doc.prepare_for_inspection(320., 200., scale).unwrap();
    doc
}

#[test]
fn surface_ids_and_bounded_tree_truncation() {
    let mut ui = Ui::default();
    let first = ui.mount_overlay(prepared(PANEL, 1.));
    let retired = ui.mount_overlay(document(PANEL));
    let last = ui.mount_overlay(prepared(PANEL, 2.));
    ui.unmount(retired);
    assert_eq!(ui.surface_ids(), [first, last]);
    assert!(first.raw() < last.raw());
    assert!(inspect_surface(&ui, retired, 1).is_none());
    let full = inspect_surface(&ui, first, usize::MAX).unwrap();
    assert!(!full.truncated);
    assert_eq!(full.total_nodes, full.nodes.len());
    assert_eq!(full.nodes[0].parent_id, None);
    assert_eq!(full.nodes[0].depth, 0);
    assert_eq!(full.nodes[1].parent_id, Some(full.nodes[0].node_id));
    let short = inspect_all_surfaces(&ui, full.total_nodes + 1);
    assert!(short.truncated);
    assert_eq!(short.total_nodes, 2 * full.total_nodes);
    assert_eq!(short.nodes[..full.total_nodes], full.nodes);
    assert_eq!(short.nodes.last().unwrap().depth, 0);
    assert_eq!(short.surfaces[1].ui_id, last.raw());
    assert_eq!(short.surfaces[1].node_count, full.total_nodes);
    let none = inspect_all_surfaces(&ui, 0);
    assert!(none.truncated && none.nodes.is_empty());
    assert_eq!(none.total_nodes, short.total_nodes);
}

#[test]
fn layout_blame_clipped_text_and_sibling_overlap_detection() {
    let mut ui = Ui::default();
    let id = ui.mount_overlay(prepared(ISSUES, 1.));
    let report = inspect_surface(&ui, id, 100).unwrap();
    let node = |name: &str| {
        report
            .nodes
            .iter()
            .find(|n| n.key.as_deref() == Some(name))
            .unwrap()
    };
    assert_eq!(report.overlaps.len(), 1, "{report:#?}");
    let overlap = &report.overlaps[0];
    assert_eq!(
        (overlap.first_node, overlap.second_node),
        (node("back").node_id, node("front").node_id)
    );
    assert_eq!(overlap.area_px2, 4000.);
    assert!(!node("transparent").visible);
    let [x, y, _, _] = overlap.intersection_rect;
    let hit = ui_hit_test(&ui, id, [x + 10., y + 10.], 1., None).unwrap();
    assert_eq!(hit.top_interactive, Some(node("front").node_id));
    let position = |name| {
        hit.hit_nodes
            .iter()
            .position(|&n| n == node(name).node_id)
            .unwrap()
    };
    assert!(position("front") < position("back"));
    assert_eq!(report.clipped_text.len(), 2, "{report:#?}");
    let [small, wide] = report.clipped_text.as_slice() else {
        unreachable!()
    };
    assert_eq!(small.node_id, node("small").node_id);
    assert!(!small.clipped_by_ancestor);
    assert!(small.content_size[1] > small.box_size[1]);
    assert!(node("small").overflow_px[1] > 0.);
    assert_eq!(wide.node_id, node("wide").node_id);
    assert_eq!(node("wide").kind, "rich_text");
    assert_eq!(wide.text_preview, "Outside");
    assert!(wide.clipped_by_ancestor);
    assert_eq!(node("wide").clip_rect, Some(node("clip").rect));
    assert!(
        report
            .layout_blames
            .iter()
            .any(|b| b.node_id == node("zero").node_id
                && b.reason.contains("zero extent")
                && b.ancestor_chain.first() == Some(&node("root").node_id))
    );
}

#[test]
fn dpi_one_and_two_hit_test_and_click_receipt_emit_action() {
    for scale in [1., 2.] {
        let mut ui = Ui::default();
        let id = ui.mount_overlay(prepared(PANEL, scale));
        let report = inspect_surface(&ui, id, 50).unwrap();
        let surface = &report.surfaces[0];
        assert_eq!(
            [
                surface.logical_width,
                surface.logical_height,
                surface.scale_factor
            ],
            [320., 200., scale]
        );
        let rev = Some(surface.layout_revision);
        let button = report
            .nodes
            .iter()
            .find(|n| n.key.as_deref() == Some("launch"))
            .unwrap();
        assert!(button.visible && button.interactive);
        let point = [36., 16.];
        let before = ui.causal_why(button.node_id);
        let hit = ui_hit_test(&ui, id, point, scale, rev).unwrap();
        assert_eq!(ui.causal_why(button.node_id), before);
        assert!(!hit.stale_frame);
        assert_eq!(hit.top_node, hit.hit_nodes.first().copied());
        assert_eq!(hit.top_interactive, Some(button.node_id));
        assert_eq!(hit.logical_point, point);
        assert_eq!(hit.physical_point, [36. * scale, 16. * scale]);
        let receipt = dispatch_synthetic_click(&mut ui, id, point, scale, rev).unwrap();
        assert_eq!(receipt.logical_point, Some(point));
        assert_eq!(receipt.physical_point, Some(hit.physical_point));
        assert_eq!(receipt.scale_factor, scale);
        assert_eq!(receipt.target_node, hit.top_interactive);
        assert!(receipt.consumed && !receipt.stale_rejected);
        assert_eq!(receipt.emitted_actions, ["flight.launch"]);
        let key = dispatch_synthetic_key(&mut ui, id, enter(), scale, None).unwrap();
        assert!(key.consumed);
        assert_eq!(key.logical_point, None);
        assert_eq!(key.emitted_actions, ["flight.launch"]);
    }
}

fn enter() -> KeyStroke {
    KeyStroke::logical(KeyCode::Enter, Default::default())
}

#[test]
fn stale_layout_revision_is_detected_in_hit_test_and_rejected_in_click() {
    let mut ui = Ui::default();
    let id = ui.mount_overlay(prepared(PANEL, 1.));
    let rev = Some(ui.document(id).unwrap().layout_revision());
    ui.document_mut(id)
        .unwrap()
        .patch(parse_blueprint(&PANEL.replace("120px", "96px")).unwrap())
        .unwrap();
    let point = [24., 14.];
    assert!(ui_hit_test(&ui, id, point, 1., None).unwrap().stale_frame);
    assert!(inspect_surface(&ui, id, 0).unwrap().surfaces[0].stale_geometry);
    for receipt in [
        dispatch_synthetic_click(&mut ui, id, point, 1., rev).unwrap(),
        dispatch_synthetic_key(&mut ui, id, enter(), 1., rev).unwrap(),
    ] {
        assert!(receipt.stale_rejected && !receipt.consumed);
        assert!(receipt.target_node.is_none() && receipt.emitted_actions.is_empty());
    }
    let mut doc = ui.document_mut(id).unwrap();
    assert!(doc.tree().focused().is_none());
    assert!(doc.drain_actions().is_empty());
    doc.prepare_for_inspection(360., 240., 1.).unwrap();
    drop(doc);
    assert!(ui_hit_test(&ui, id, point, 1., rev).unwrap().stale_frame);
    assert!(!ui_hit_test(&ui, id, point, 1., None).unwrap().stale_frame);
    assert!(
        dispatch_synthetic_click(&mut ui, id, point, 1., rev)
            .unwrap()
            .stale_rejected
    );
}

#[test]
fn observe_ui_summary_stays_compact_and_accurate() {
    let mut ui = Ui::default();
    ui.mount_overlay(prepared(ISSUES, 2.));
    let id = ui.mount_overlay(document(PANEL));
    assert!(ui_hit_test(&ui, id, [0.; 2], 1., None).unwrap().stale_frame);
    let report = inspect_all_surfaces(&ui, usize::MAX);
    let summary = observe_ui_summary(&ui);
    assert_eq!(summary.surface_count, 2);
    assert_eq!(summary.stale_surface_count, 1);
    assert_eq!(summary.surfaces, report.surfaces);
    assert_eq!(summary.total_nodes, report.nodes.len());
    assert_eq!(summary.overlap_count, report.overlaps.len());
    assert_eq!(summary.clipped_text_count, report.clipped_text.len());
    assert_eq!(summary.layout_blame_count, report.layout_blames.len());
    assert_eq!(summary.surfaces[1].logical_width, 0.);
    assert_eq!(summary.surfaces[1].scale_factor, 1.);
    let compact = format!("{summary:?}");
    assert!(compact.len() < 4096 && !compact.contains("Unbreakable"));
}

#[test]
fn unprepared_and_wrong_dpi_reject_both_inputs_even_with_matching_revision() {
    for (doc, scale) in [
        (document(PANEL), 1.),
        (prepared(PANEL, 2.), 1.),
        (prepared(PANEL, 1.), 0.),
        (prepared(PANEL, 1.), f32::NAN),
    ] {
        let mut ui = Ui::default();
        let rev = Some(doc.layout_revision());
        let id = ui.mount_overlay(doc);
        let point = [32., 16.];
        let hit = ui_hit_test(&ui, id, point, scale, rev).unwrap();
        assert!(hit.stale_frame && hit.hit_nodes.is_empty());
        assert_eq!(hit.scale_factor, ui.document(id).unwrap().scale_factor());
        for r in [
            dispatch_synthetic_click(&mut ui, id, point, scale, rev).unwrap(),
            dispatch_synthetic_key(&mut ui, id, enter(), scale, rev).unwrap(),
        ] {
            assert!(r.stale_rejected && !r.consumed && r.emitted_actions.is_empty());
        }
        assert!(ui.document(id).unwrap().tree().focused().is_none());
    }
}

#[test]
fn hover_repaint_keeps_settled_geometry() {
    use nara_ui::core::{InputEvent, PointerId};
    let mut doc = prepared(PANEL, 1.);
    let layout = doc.layout_revision();
    let paint = doc.prepared_revision();
    doc.dispatch(InputEvent::PointerMove {
        id: PointerId::Mouse,
        point: [32., 16.],
        delta: [1., 0.],
    });
    doc.prepare_for_inspection(320., 200., 1.).unwrap();
    assert!(doc.prepared_revision() > paint);
    assert_eq!(doc.layout_revision(), layout);
    let mut ui = Ui::default();
    let id = ui.mount_overlay(doc);
    assert!(!inspect_surface(&ui, id, 20).unwrap().surfaces[0].stale_geometry);
    assert!(
        !ui_hit_test(&ui, id, [32., 16.], 1., Some(layout))
            .unwrap()
            .stale_frame
    );
}

#[test]
fn synthetic_receipts_exclude_prior_actions_and_leave_both_for_host() {
    let mut ui = Ui::default();
    let id = ui.mount_overlay(prepared(PANEL, 1.));
    for _ in 0..2 {
        let r = dispatch_synthetic_click(&mut ui, id, [32., 16.], 1., None).unwrap();
        assert_eq!(r.emitted_actions, ["flight.launch"]);
    }
    assert_eq!(
        ui.document_mut(id)
            .unwrap()
            .publish_actions()
            .unwrap()
            .actions
            .len(),
        2
    );
}

#[test]
fn dense_stack_has_bounded_evidence_and_exact_counts() {
    let mut source =
        String::from("@fret(1)\nexport component Hud() { stack(w: 120px, h: 40px) {\n");
    source.push_str(
        r#"frame(w: 120px, h: 40px, bg: #223344)
"#,
    );
    for i in 0..500 {
        source.push_str(&format!(
            r#"button(key: "b{i}", label: "Press", w: 100px, h: 40px)
"#
        ));
    }
    source.push_str("} }");
    let mut ui = Ui::default();
    let id = ui.mount_overlay(prepared(&source, 1.));
    let report = inspect_surface(&ui, id, usize::MAX).unwrap();
    assert_eq!(report.total_overlaps, 500 * 499 / 2);
    assert_eq!(report.overlaps.len(), 128);
    assert!(report.truncated);
    assert_eq!(observe_ui_summary(&ui).overlap_count, report.total_overlaps);
}

#[test]
fn scroll_view_omits_fully_hidden_rows_from_clipped_text() {
    let mut ui = Ui::default();
    let doc = prepared(
        r#"@fret(1)
export component Hud() {
    scroll_view(w: 160px, h: 40px, axis: .y) {
        col(w: 150px, h: 120px) {
            text("Visible", w: 120px, h: 32px)
            frame(w: 120px, h: 32px)
            text("Below", key: "below", w: 120px, h: 32px)
        }
    }
}"#,
        1.,
    );
    let id = ui.mount_overlay(doc);
    let report = inspect_surface(&ui, id, 100).unwrap();
    let below = report
        .nodes
        .iter()
        .find(|n| n.key.as_deref() == Some("below"))
        .unwrap();
    assert!(!below.visible && !below.clipped_text, "{below:?}");
    assert_eq!(report.total_clipped_text, 0, "{:?}", report.clipped_text);
}

#[test]
fn host_edit_and_payload_survive_synthetic_input_in_order() {
    use nara_ui::{
        UiValue,
        core::{ChangeSource, EditMode, EditPhase, InputEvent, InputResponse, UiAction},
    };
    let mut doc = prepared(PANEL, 1.);
    doc.set_input_handler(|tree, data, root, event| {
        if let InputEvent::KeyDown { .. } = event {
            tree.emit_path_edit(
                root,
                data.path("host.value"),
                EditMode::Absolute(UiValue::I64(42)),
                EditPhase::Commit,
                ChangeSource::Programmatic,
            );
        } else {
            return tree.dispatch(root, event, Default::default());
        }
        InputResponse::default()
    });
    doc.dispatch(InputEvent::KeyDown {
        stroke: enter(),
        repeat: false,
    });
    let host = doc.tree().pending_actions()[0].clone();
    let mut ui = Ui::default();
    let id = ui.mount_overlay(doc);
    let click = dispatch_synthetic_click(&mut ui, id, [32., 16.], 1., None).unwrap();
    assert_eq!(click.emitted_actions, ["flight.launch"]);
    assert_eq!(ui.document(id).unwrap().tree().pending_actions()[0], host);
    let key = dispatch_synthetic_key(&mut ui, id, enter(), 1., None).unwrap();
    let [summary] = key.emitted_actions.as_slice() else {
        panic!("{key:?}")
    };
    assert!(
        summary.contains("host.value")
            && summary.contains("42")
            && summary.contains("Programmatic")
    );
    let actions = ui
        .document_mut(id)
        .unwrap()
        .publish_actions()
        .unwrap()
        .actions;
    assert_eq!(actions[0].action, host);
    assert!(matches!(actions[1].action, UiAction::Trigger { .. }));
    assert!(matches!(actions[2].action, UiAction::SetPath { .. }));
}

#[test]
fn text_and_layout_evidence_are_capped_independently() {
    let mut source =
        String::from("@fret(1)\nexport component Hud() { stack(w: 120px, h: 40px) {\n");
    for i in 0..140 {
        source.push_str(&format!(
            r#"text("Overflow",key: "t{i}",w: 12px,h: 5px)
frame(key: "z{i}",w: 0px,h: 1px)
"#
        ));
    }
    source.push_str("} }");
    let mut ui = Ui::default();
    let id = ui.mount_overlay(prepared(&source, 1.));
    let report = inspect_surface(&ui, id, usize::MAX).unwrap();
    assert!(report.truncated);
    assert_eq!(report.total_clipped_text, 140);
    assert!(report.total_layout_blames >= 140);
    assert_eq!(
        (report.clipped_text.len(), report.layout_blames.len()),
        (128, 128)
    );
    assert_eq!(
        report.total_layout_blames,
        observe_ui_summary(&ui).layout_blame_count
    );
}

#[test]
fn nonfinite_inspection_coordinates_never_hit_or_dispatch() {
    let mut ui = Ui::default();
    let id = ui.mount_overlay(prepared(PANEL, 2.));
    for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, f32::MAX] {
        for point in [[bad, 10.], [10., bad]] {
            assert!(ui_hit_test(&ui, id, point, 2., None).is_none());
            assert!(dispatch_synthetic_click(&mut ui, id, point, 2., None).is_none());
        }
    }
    assert_eq!(
        dispatch_synthetic_click(&mut ui, id, [10., 10.], 2., None)
            .unwrap()
            .emitted_actions
            .len(),
        1
    );
}
