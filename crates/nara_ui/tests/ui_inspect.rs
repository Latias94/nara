#![cfg(all(
    feature = "ui-inspect",
    any(feature = "fret-source", feature = "fret-authoring")
))]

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
        let hit = ui_hit_test(&ui, id, point, scale, rev).unwrap();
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
