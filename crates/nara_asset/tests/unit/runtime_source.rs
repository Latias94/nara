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

struct Probe<G, P>(G, P);

impl<G, P> RuntimeAssetBackend for Probe<G, P>
where
    G: Fn() -> u64 + Send + Sync + 'static,
    P: Fn(AssetProductRef) -> AssetResidency + Send + Sync + 'static,
{
    fn mode(&self) -> RuntimeAssetMode {
        RuntimeAssetMode::Cooked
    }
    fn read_asset(&self, _: AssetId, _: Option<NpakEntryKind>) -> Result<Vec<u8>, AssetLoadError> {
        unreachable!()
    }
    fn residency_generation(&self) -> Option<u64> {
        Some(self.0())
    }
    fn residency(&self, key: AssetProductRef, _: Option<NpakEntryKind>) -> AssetResidency {
        self.1(key)
    }
}

fn product(name: &str) -> AssetProductRef {
    AssetProductRef::named(
        "0193f300-657f-7000-8000-000000000101".parse().unwrap(),
        name,
    )
    .unwrap()
}

#[test]
fn residency_callbacks_can_reenter_the_source() {
    let source = Arc::new_cyclic(|weak: &std::sync::Weak<RuntimeAssetSource>| {
        let generation = weak.clone();
        let probe = weak.clone();
        RuntimeAssetSource::new(Probe(
            move || {
                assert!(generation.upgrade().unwrap().residency.try_lock().is_ok());
                1
            },
            move |key| {
                let source = probe.upgrade().unwrap();
                assert!(source.residency.try_lock().is_ok());
                if key == product("outer") {
                    return source.residency(product("inner"), None);
                }
                AssetResidency::Resident
            },
        ))
    });
    assert!(source.is_resident(product("outer"), None));
    assert_eq!(source.residency_cache().products.len(), 2);
}

#[test]
fn slow_probe_does_not_block_a_fresh_generation_or_overwrite_it() {
    use std::{sync::mpsc, time::Duration};
    let generation = Arc::new(AtomicU64::new(0));
    let calls = Arc::new(AtomicU64::new(0));
    let (entered, started) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let wait = Mutex::new(wait);
    let current = generation.clone();
    let probes = calls.clone();
    let timeout = Duration::from_secs(5);
    let source = RuntimeAssetSource::new(Probe(
        move || current.load(Ordering::SeqCst),
        move |key| {
            if probes.fetch_add(1, Ordering::SeqCst) == 0 {
                entered.send(()).unwrap();
                wait.lock().unwrap().recv_timeout(timeout).unwrap();
                return AssetResidency::Cold(key);
            }
            AssetResidency::Resident
        },
    ));
    let key = product("slow");
    std::thread::scope(|scope| {
        let old = scope.spawn(|| source.residency(key, None));
        started.recv_timeout(timeout).unwrap();
        assert!(source.is_resident(product("other"), None));
        generation.store(1, Ordering::SeqCst);
        assert!(source.is_resident(key, None));
        release.send(()).unwrap();
        assert!(matches!(old.join().unwrap(), AssetResidency::Cold(_)));
    });
    assert!(source.is_resident(key, None));
    assert_eq!(calls.load(Ordering::SeqCst), 3);
}

#[test]
fn poison_discards_all_derived_residency() {
    let source = RuntimeAssetSource::new(Probe(|| 1, |_| AssetResidency::Resident));
    assert!(source.is_resident(product("old"), None));
    let shared = source.residency.clone();
    assert!(
        std::thread::spawn(move || {
            let _guard = shared.lock().unwrap();
            panic!("poison the derived cache");
        })
        .join()
        .is_err()
    );
    assert!(source.residency_cache().products.is_empty());
    assert!(!source.residency.is_poisoned());
    assert!(source.is_resident(product("new"), None));
}

#[test]
fn generation_change_without_a_competing_lookup_skips_backfill() {
    let generation = Arc::new(AtomicU64::new(7));
    let current = generation.clone();
    let source = RuntimeAssetSource::new(Probe(
        move || current.load(Ordering::SeqCst),
        move |_| {
            generation.fetch_add(1, Ordering::SeqCst);
            AssetResidency::Resident
        },
    ));
    assert!(source.is_resident(product("changing"), None));
    assert!(source.residency_cache().products.is_empty());
}

#[test]
fn fresh_cache_wins_even_if_a_delayed_generation_sample_returns_the_old_value() {
    let key = product("racing");
    let generation = Arc::new(AtomicU64::new(1));
    let calls = Arc::new(AtomicU64::new(0));
    let source = Arc::new_cyclic(|weak: &std::sync::Weak<RuntimeAssetSource>| {
        let weak = weak.clone();
        let current = generation.clone();
        let samples = AtomicU64::new(0);
        let probes = calls.clone();
        RuntimeAssetSource::new(Probe(
            move || {
                let sampled = current.load(Ordering::SeqCst);
                if samples.fetch_add(1, Ordering::SeqCst) == 1 {
                    // The newer request finishes between the old sample and its backfill.
                    current.store(2, Ordering::SeqCst);
                    let source = weak.upgrade().unwrap();
                    assert!(source.residency.try_lock().is_ok());
                    assert!(source.is_resident(key, None));
                }
                sampled
            },
            move |_| {
                if probes.fetch_add(1, Ordering::SeqCst) == 0 {
                    AssetResidency::Cold(key)
                } else {
                    AssetResidency::Resident
                }
            },
        ))
    });
    assert!(matches!(
        source.residency(key, None),
        AssetResidency::Cold(_)
    ));
    assert!(source.is_resident(key, None));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}
