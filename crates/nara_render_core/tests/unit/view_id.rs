
use super::*;

#[test]
fn independent_view_roots_and_retained_subviews_do_not_alias() {
    let first = RenderViewId::try_acquire().unwrap();
    let second = RenderViewId::try_acquire().unwrap();
    let ids = [
        first,
        first.subview(0),
        first.subview(u32::MAX),
        second,
        second.subview(0),
        second.subview(u32::MAX),
    ];

    assert_eq!(first.subview(0).subview(u32::MAX), first.subview(u32::MAX));
    assert_eq!(
        ids.into_iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        ids.len()
    );
}
