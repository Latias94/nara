use super::*;

#[test]
fn gestures_merge_cancel_and_block_paired_history_at_the_partner() {
    let mut fixture = Fixture::new(None);
    let transaction = apply_override(&mut fixture, &[10, 11]);
    let Fixture {
        mut workspace,
        source,
        first,
        ..
    } = fixture;
    let gesture = workspace.begin_gesture(source).unwrap();
    workspace
        .apply_gesture(source, &gesture, rename(1, "Drag 1"))
        .unwrap();
    workspace
        .apply_gesture(source, &gesture, rename(1, "Drag 2"))
        .unwrap();
    assert!(
        matches!(workspace.undo(first), Err(EditorError::PairedHistoryBlocked { transaction: found, blocking_doc, reason: PairedHistoryBlockReason::GestureActive })
        if found == transaction && blocking_doc == source)
    );
    assert!(workspace.end_gesture(source, &gesture).unwrap());
    assert!(workspace.undo(source).unwrap());
    assert_eq!(
        workspace.session(source).unwrap().document.scene.entities[0].name,
        "Inventory"
    );
    assert!(workspace.undo(first).unwrap());
    let before = workspace.session(first).unwrap().history.cursor;
    let gesture = workspace.begin_gesture(first).unwrap();
    workspace
        .apply_gesture(first, &gesture, rename(2, "Cancelled"))
        .unwrap();
    assert!(matches!(
        workspace.end_gesture(first, &gesture),
        Err(EditorError::PairedHistoryBlocked { .. })
    ));
    assert!(workspace.cancel_gesture(first, &gesture).unwrap());
    assert_eq!(workspace.session(first).unwrap().history.cursor, before);
    assert!(workspace.redo(first).unwrap());
}

#[test]
fn rejected_source_sample_preserves_the_last_preview_and_its_owner() {
    let Fixture {
        mut workspace,
        source,
        sibling,
        ..
    } = Fixture::new(None);
    workspace
        .apply(sibling, set(3, "slots[1]", ComponentValue::U64(90)))
        .unwrap();
    workspace.selection_mut(source).unwrap().replace([id(1)]);
    let gesture = workspace.begin_gesture(source).unwrap();
    let sample = |values: &[u64]| set(1, "slots", slots(values));
    workspace
        .apply_gesture(source, &gesture, sample(&[3, 4]))
        .unwrap();
    let revisions = workspace.revisions();
    let snapshot = |workspace: &DocumentWorkspace| {
        workspace
            .sessions
            .values()
            .map(|s| {
                (
                    s.document.scene.clone(),
                    s.projection.clone(),
                    s.history.cursor,
                    s.history.entries.len(),
                    s.selection().entities().to_vec(),
                )
            })
            .collect::<Vec<_>>()
    };
    let previous = snapshot(&workspace);
    assert!(
        matches!(workspace.apply_gesture(source, &gesture, sample(&[5])),
        Err(EditorError::PrefabApplyDocument { document, .. }) if document == sibling)
    );
    assert_eq!(workspace.revisions(), revisions);
    assert!(snapshot(&workspace) == previous);
    workspace
        .apply_gesture(source, &gesture, sample(&[6, 7]))
        .unwrap();
    assert_eq!(projected(&workspace, sibling), slots(&[6, 90]));
    assert!(workspace.cancel_gesture(source, &gesture).unwrap());
    assert_eq!(projected(&workspace, source), slots(&[1, 2]));
    assert_eq!(projected(&workspace, sibling), slots(&[1, 90]));
    assert!(!workspace.session(source).unwrap().can_undo());
}
