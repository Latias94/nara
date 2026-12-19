use super::*;

#[test]
fn residency_cache_retains_recent_hits_across_capacity_eviction() {
    let source = RuntimeAssetSource::from_memory(RuntimeAssetMode::Cooked, Default::default());
    let id = "0193f300-657f-7000-8000-000000000101".parse().unwrap();
    let product = |i: usize| AssetProductRef::named(id, &i.to_string()).unwrap();
    for i in 0..RESIDENCY_CAPACITY {
        let _ = source.residency(product(i), None);
    }
    let _ = source.residency(product(0), None);
    let _ = source.residency(product(RESIDENCY_CAPACITY), None);
    let cache = source.residency.lock().unwrap();
    assert_eq!(cache.products.len(), RESIDENCY_CAPACITY * 3 / 4 + 1);
    assert!(cache.products.contains_key(&(product(0), None)));
    assert!(!cache.products.contains_key(&(product(1), None)));
    assert!(
        cache
            .products
            .contains_key(&(product(RESIDENCY_CAPACITY), None))
    );
}
