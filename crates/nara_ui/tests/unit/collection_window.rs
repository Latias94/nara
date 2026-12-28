use super::*;
pub(super) type Source = IndexedCollectionSource<usize, usize>;
pub(super) fn fixture(n: usize, lanes: usize) -> (UiDocument, UiCollection<usize>, Source) {
    let mut doc = UiDocument::from_fretb(
        include_bytes!("../fixtures/overlay_background.fretb"),
        "Hud",
    )
    .unwrap();
    doc.prepare(
        fret_core::layout::ViewportMetrics::new([320., 160.]),
        1.,
        0.,
    )
    .unwrap();
    let list = doc
        .attach_collection(
            doc.root(),
            CollectionConfig {
                lanes,
                ..Default::default()
            },
        )
        .unwrap();
    (
        doc,
        list,
        IndexedCollectionSource::new((0..n).map(|i| (i, i))).unwrap(),
    )
}
pub(super) fn label(_: &usize, row: usize) -> String {
    row.to_string()
}
#[test]
fn bounded_window_has_delta_only_presenter_work() {
    for lanes in [1, 3] {
        for total in [1_000, 10_000, 100_000] {
            let (mut doc, mut list, mut source) = fixture(total, lanes);
            list.project(&mut doc, &source, 0., label).unwrap();
            for band in [10, 11, 100, 101, 200] {
                let f = list
                    .project(&mut doc, &source, band as f64 * 40., label)
                    .unwrap();
                assert_eq!(f.visible, 4 * lanes);
                assert_eq!(f.mounted, 10 * lanes);
                assert_eq!(f.full_rebuilds, 0);
                if band == 11 || band == 101 {
                    assert_eq!(f.presenter_writes, lanes)
                }
                let stable = list
                    .project(&mut doc, &source, f.offset, |_, _| panic!("unchanged row"))
                    .unwrap();
                assert_eq!((stable.projected, stable.presenter_writes), (0, 0));
                assert!(doc.tree().len() <= 2 * f.mounted + 5);
            }
            source.update(&(200 * lanes), 99).unwrap();
            assert_eq!(
                list.project(&mut doc, &source, 8000., label)
                    .unwrap()
                    .presenter_writes,
                1
            );
        }
    }
}
#[test]
fn stale_slots_content_and_detachment_reject_writes() {
    let (mut doc, mut list, mut source) = fixture(10_000, 1);
    list.project(&mut doc, &source, 0., label).unwrap();
    let lease = list.lease(&doc, &0).unwrap();
    let node = list.resolve_lease(&doc, &source, &lease).unwrap();
    list.project(&mut doc, &source, 5000., label).unwrap();
    assert!(list.pool.nodes().any(|n| n == node));
    assert_eq!(
        list.resolve_lease(&doc, &source, &lease),
        Err(UiCollectionError::StaleLease)
    );
    let lease = list.lease(&doc, &125).unwrap();
    source.update(&125, 1).unwrap();
    assert_eq!(
        list.resolve_lease(&doc, &source, &lease),
        Err(UiCollectionError::StaleLease)
    );
    let lease = list.lease(&doc, &126).unwrap();
    assert!(doc.detach_collection(list.id()));
    assert_eq!(
        list.resolve_lease(&doc, &source, &lease),
        Err(UiCollectionError::StaleLease)
    );
}

#[test]
fn snapshot_and_why_do_not_retain_keys_labels_or_values() {
    let (mut doc, mut list, source) = fixture(100_000, 1);
    let secret = "SECRET_ROW_PASSWORD";
    let frame = list
        .project(&mut doc, &source, 120., |_, _| secret.into())
        .unwrap();
    let root = doc.root();
    let row = list.node(&3).unwrap();
    assert!(doc.focus_tree().set_focus_in(root, row));
    let mut ui = crate::Ui::default();
    let id = ui.mount_overlay(doc);
    let s = ui.causal_snapshot();
    assert_eq!(s.surface_id, Some(id.raw()));
    assert_eq!(s.virtualization, frame.into());
    let why = ui.causal_why(s.focus.node_id.unwrap()).unwrap();
    assert!(!format!("{s:?}{why:?}").contains(secret));
    assert_eq!(why.decision, crate::UiWhyDecisionKind::FocusGranted);
}

#[test]
fn surface_generation_and_reinserted_keys_do_not_resurrect_leases() {
    let (mut doc, mut list, mut source) = fixture(20, 1);
    list.project(&mut doc, &source, 0., label).unwrap();
    let old = list.lease(&doc, &0).unwrap();
    source.remove(&0);
    source.insert(0, 0, 0).unwrap();
    assert_eq!(
        list.resolve_lease(&doc, &source, &old),
        Err(UiCollectionError::StaleLease)
    );
    let lease = list.lease(&doc, &1).unwrap();
    let mut ui = crate::Ui::default();
    let id = ui.mount_overlay(doc);
    let doc = ui.document(id).unwrap();
    assert_eq!(
        list.resolve_lease(&doc, &source, &lease),
        Err(UiCollectionError::StaleLease)
    );
}

#[test]
fn empty_ui_keeps_the_stage_zero_unavailable_contract() {
    let ui = crate::Ui::default();
    assert_eq!(ui.causal_snapshot(), crate::UiCausalSnapshot::unavailable());
    assert!(ui.causal_why(1).is_none());
}

#[test]
fn queued_activation_cannot_follow_the_recycled_node() {
    let (mut doc, mut list, source) = fixture(400, 1);
    list.project(&mut doc, &source, 0., label).unwrap();
    let root = doc.root();
    let row = list.node(&0).unwrap();
    assert!(doc.focus_tree().activate_semantic(root, row));
    doc.drain_actions();
    list.project(&mut doc, &source, 5000., label).unwrap();
    assert!(list.pool.nodes().any(|node| node == row));
    let activation = doc.drain_collection_activations().next().unwrap();
    assert!(matches!(
        list.resolve_activation(&doc, &source, activation),
        Err(UiCollectionError::StaleLease)
    ));
    assert!(doc.drain_collection_activations().next().is_none());
    let replacement = list.node(&125).unwrap();
    assert!(doc.focus_tree().activate_semantic(root, replacement));
    let activation = doc.drain_collection_activations().next().unwrap();
    let lease = list.resolve_activation(&doc, &source, activation).unwrap();
    assert_eq!(lease.key, 125);
}
#[test]
fn directional_and_tab_reveal_beyond_mounted_rows() {
    use nara_input::NavigationAction::*;
    for action in [Down, TabNext, Up, TabPrevious] {
        let (mut doc, mut list, source) = fixture(500, 1);
        list.project(&mut doc, &source, 400., label).unwrap();
        let (from, to) = if matches!(action, Down | TabNext) {
            (16, 17)
        } else {
            (7, 6)
        };
        let root = doc.root();
        assert!(
            doc.focus_tree()
                .set_focus_in(root, list.node(&from).unwrap())
        );
        assert!(list.node(&to).is_none());
        assert_eq!(
            list.navigate_boundary(&mut doc, &source, action, label)
                .unwrap(),
            Some(RevealStatus::Completed)
        );
        assert_eq!(doc.tree().focused(), list.node(&to));
    }
}
