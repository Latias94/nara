use super::FrameCache;

#[test]
fn active_cache_entries_survive_bursts_across_views_and_idle_entries_expire() {
    let mut cache = FrameCache::<_, _, 2, 5>::default();
    for i in 0..6 {
        cache.insert(i, i, 1);
    }
    assert_eq!(cache.len(), 5);
    assert!(cache.get_mut(&5, 1).is_none());
    cache.prune(2, 3);
    for i in 0..5 {
        assert_eq!(cache.get_mut(&i, 2).copied(), Some(i));
    }
    cache.prune(3, 3);
    cache.get_mut(&0, 3).unwrap();
    cache.insert(5, 5, 3);
    assert_eq!(cache.len(), 2);
    assert_eq!(cache.get_mut(&0, 3).copied(), Some(0));
    for i in 6..9 {
        cache.insert(i, i, 3);
    }
    cache.prune(4, 3);
    cache.get_mut(&5, 4).unwrap();
    cache.prune(5, 3);
    assert_eq!(cache.len(), 2);
    assert_eq!(cache.get_mut(&5, 5).copied(), Some(5));
    cache.prune(9, 3);
    assert_eq!(cache.len(), 0);
}
