use super::collection_window::*;
#[test]
fn stable_key_then_neighbor_then_predecessor_then_empty() {
    let (mut doc, mut list, mut source) = fixture(20, 1);
    list.project(&mut doc, &source, 0., label).unwrap();
    let root = doc.root();
    let node = list.node(&1).unwrap();
    assert!(doc.focus_tree().set_focus_in(root, node));
    let mut order: Vec<_> = (0..20).collect();
    order.swap(1, 18);
    source.reorder(order).unwrap();
    let f = list.project(&mut doc, &source, 0., label).unwrap();
    assert!(f.offset > 0.);
    assert_eq!(doc.tree().focused(), Some(node));
    for (remove, target) in [(1, 19), (19, 17)] {
        source.remove(&remove);
        list.project(&mut doc, &source, f.offset, label).unwrap();
        assert_eq!(doc.tree().focused(), Some(list.node(&target).unwrap()));
    }
    for i in 0..20 {
        source.remove(&i);
    }
    list.project(&mut doc, &source, 0., label).unwrap();
    assert_eq!(doc.tree().focused(), Some(list.viewport()));
}
