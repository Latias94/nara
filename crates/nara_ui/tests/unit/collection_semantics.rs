use super::{collection_window::*, *};
#[test]
fn long_jump_preserves_origin_until_one_activation() {
    for delete in [false, true] {
        let (mut doc, mut list, mut source) = fixture(10_000, 1);
        list.project(&mut doc, &source, 0., label).unwrap();
        let root = doc.root();
        let origin = list.node(&0).unwrap();
        assert!(doc.focus_tree().set_focus_in(root, origin));
        let jump = RevealVirtual {
            key: 7420,
            expected_generation: source.revision().generation,
            alignment: ScrollAlign::Start,
            follow_up: RevealFollowUp::Activate,
        };
        assert_eq!(
            doc.reveal_collection_item(&mut list, &source, jump, label)
                .unwrap(),
            RevealStatus::Pending
        );
        assert_eq!(list.node(&0), Some(origin));
        assert!(
            doc.tree()
                .pending_logical_focus(root, SeatId::PRIMARY, list.viewport())
                .is_some()
        );
        assert!(doc.tree().len() < 40);
        let target = list.node(&7420).unwrap();
        assert_eq!(
            doc.tree()
                .authored_semantics(target)
                .unwrap()
                .position_in_set,
            Some(7421)
        );
        assert_eq!(
            doc.tree()
                .authored_semantics(list.viewport())
                .unwrap()
                .size_of_set,
            Some(10_000)
        );
        if delete {
            source.remove(&7420);
        }
        assert_eq!(
            list.complete_reveal(&mut doc, &source).unwrap(),
            if delete {
                RevealStatus::Missing
            } else {
                RevealStatus::Completed
            }
        );
        if !delete {
            assert_eq!(doc.tree().focused(), Some(target));
            assert!((doc.tree().scroll_offset(list.viewport())[1] - 296800.).abs() < 1.);
        }
        assert_eq!(
            list.complete_reveal(&mut doc, &source).unwrap(),
            RevealStatus::Cancelled
        );
        assert_eq!(
            doc.drain_actions()
                .iter()
                .filter(|a| matches!(a, fret_core::UiAction::Trigger { .. }))
                .count(),
            usize::from(!delete)
        );
    }
}
