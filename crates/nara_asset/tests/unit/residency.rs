use super::*;
#[test]
fn lru_ties_grace_and_pins_resume_to_low_water() {
    let mut t = AssetResidencyTracker::default();
    let p = AssetResidencyPolicy {
        bytes: Some((30, 10)),
        count: None,
        grace_frames: 1,
    };
    for k in [3, 2, 1] {
        t.touch(k, 0, 10, k == 1);
    }
    assert!(t.collect_eviction_candidates(2, p).is_empty());
    t.touch(4, 1, 10, false);
    assert_eq!(t.collect_eviction_candidates(2, p), [2, 3]);
    t.evict_with(2, p, |_| Ok::<_, ()>(true)).unwrap();
    assert_eq!(t.stats().resident_bytes, 20);
    assert_eq!(t.collect_eviction_candidates(3, p), [4]);
    t.evict_with(3, p, |_| Ok::<_, ()>(true)).unwrap();
    t.touch(5, 4, 15, false);
    assert!(t.collect_eviction_candidates(6, p).is_empty());
    assert_eq!(
        t.stats(),
        AssetResidencyStats {
            resident_count: 2,
            resident_bytes: 25,
            peak_resident_bytes: 40,
            pinned_count: 1,
            evicted_count: 3,
            evicted_bytes: 30
        }
    );
}
#[test]
fn refusals_and_errors_never_charge_or_forget_storage() {
    let mut t = AssetResidencyTracker::default();
    let p = AssetResidencyPolicy {
        count: Some((2, 1)),
        ..Default::default()
    };
    for k in 1..=3 {
        t.touch(k, 0, 1, false);
    }
    t.touch(1, 1, 2, false);
    assert_eq!(t.collect_eviction_candidates(2, p), [2, 3]);
    assert_eq!(t.evict_with(2, p, |_| Err(42)), Err(42));
    t.evict_with(2, p, |k| Ok::<_, ()>(k != 2)).unwrap();
    assert_eq!(t.keys().collect::<Vec<_>>(), [2]);
    assert_eq!(t.stats().evicted_bytes, 3);
}
