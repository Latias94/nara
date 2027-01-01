use nara_scene::{
    PartitionActivationLedger,
    PartitionCommitOutcome::{Published, Rejected},
    PartitionResidencySnapshot, RegionId, SceneActivationKey, SceneInstanceId,
    WorldPartitionBounds3d, WorldPartitionCell,
};

fn visit(generation: u64) -> SceneActivationKey {
    SceneActivationKey::new(
        RegionId::new(
            "0193f100-2222-7000-8000-000000000001".parse().unwrap(),
            [0; 3],
        ),
        SceneInstanceId::from_raw(generation),
        generation,
    )
}
fn bounds(y: f64) -> WorldPartitionBounds3d {
    WorldPartitionBounds3d::new([0., y, 0.], [1., y + 1., 1.]).unwrap()
}
fn snapshot(rows: [Option<SceneActivationKey>; 2]) -> PartitionResidencySnapshot {
    PartitionResidencySnapshot::from_cells(
        1.,
        rows.into_iter().enumerate().map(|(i, key)| {
            (
                WorldPartitionCell {
                    hlod_scene: None,
                    coord: [0, i as i32, 0],
                    bounds: None,
                    scene: visit(1).region.scene,
                    priority: 0,
                },
                key,
                false,
            )
        }),
    )
    .unwrap()
}

#[test]
fn cancellation_retry_and_duplicate_completions_are_single_use() {
    let mut ledger = PartitionActivationLedger::default();
    let key = visit(1);
    let first = ledger.begin_prepare(key, [0; 3], bounds(0.));
    assert!(ledger.cancel_activation(key).is_empty());
    let retry = ledger.begin_prepare(key, [0; 3], bounds(0.));
    assert!(retry.attempt() > first.attempt());
    assert_eq!(ledger.commit_ready(first, 1), Rejected(1));
    assert_eq!(ledger.published([0; 3]), None);
    assert_eq!(ledger.commit_ready(retry, 2), Published { replaced: None });
    assert_eq!(ledger.commit_ready(retry, 3), Rejected(3));
    assert_eq!(ledger.retire_activation(key), vec![2]);
}

#[test]
fn unload_reload_and_atomic_replacement_preserve_generation_ownership() {
    let mut ledger = PartitionActivationLedger::default();
    let coord = [0; 3];
    let old = ledger.begin_prepare(visit(1), coord, bounds(0.));
    assert_eq!(ledger.commit_ready(old, 1), Published { replaced: None });
    let late = ledger.begin_prepare(visit(1), coord, bounds(0.));
    assert_eq!(ledger.retire_activation(visit(1)), vec![1]);
    let retired = ledger.begin_prepare(visit(1), coord, bounds(0.));
    assert_eq!(ledger.commit_ready(retired, 9), Rejected(9));
    let new = ledger.begin_prepare(visit(2), coord, bounds(0.));
    let stale = ledger.begin_prepare(visit(1), coord, bounds(0.));
    assert_eq!(ledger.commit_ready(late, 2), Rejected(2));
    assert_eq!(ledger.commit_ready(stale, 3), Rejected(3));
    assert_eq!(ledger.commit_ready(new, 4), Published { replaced: None });
    let other = ledger.begin_prepare(visit(2), [1; 3], bounds(0.));
    let replace = ledger.begin_prepare(visit(3), coord, bounds(0.));
    assert_eq!(ledger.commit_ready(other, 5), Rejected(5));
    assert_eq!(
        ledger.commit_ready(replace, 6),
        Published { replaced: Some(4) }
    );
    assert!(ledger.retire_activation(visit(2)).is_empty());
    assert_eq!(ledger.published(coord), Some((visit(3), &6)));
}

#[test]
fn stacked_cells_share_a_visit_but_only_overlapping_footprints_survive() {
    let mut ledger = PartitionActivationLedger::default();
    let key = visit(1);
    let spanning = WorldPartitionBounds3d::new([0.; 3], [1., 2., 1.]).unwrap();
    for (i, footprint) in [bounds(0.), bounds(1.), spanning].into_iter().enumerate() {
        let t = ledger.begin_prepare(key, [0, i as i32, 0], footprint);
        assert_eq!(ledger.commit_ready(t, i), Published { replaced: None });
    }
    let pending = ledger.begin_prepare(key, [0; 3], bounds(0.));
    assert_eq!(
        ledger.reconcile_snapshot(&snapshot([None, Some(key)])),
        vec![0]
    );
    let released = ledger.begin_prepare(key, [0; 3], bounds(0.));
    assert!(
        ledger
            .reconcile_snapshot(&snapshot([Some(key); 2]))
            .is_empty()
    );
    for t in [pending, released] {
        assert_eq!(ledger.commit_ready(t, 3), Rejected(3));
    }
    assert_eq!(ledger.published([0, 1, 0]), Some((key, &1)));
    assert_eq!(ledger.reconcile_snapshot(&snapshot([None; 2])), vec![1, 2]);
}

#[test]
fn replacement_visit_cannot_keep_old_coverage_alive() {
    let mut ledger = PartitionActivationLedger::default();
    let t = ledger.begin_prepare(visit(1), [0; 3], bounds(0.));
    assert_eq!(ledger.commit_ready(t, 1), Published { replaced: None });
    assert_eq!(
        ledger.reconcile_snapshot(&snapshot([Some(visit(2)); 2])),
        vec![1]
    );
}

#[test]
fn reset_and_retry_never_accept_tokens_from_another_ledger_or_attempt() {
    let old =
        PartitionActivationLedger::<u32>::default().begin_prepare(visit(1), [0; 3], bounds(0.));
    let mut ledger = PartitionActivationLedger::default();
    let superseded = ledger.begin_prepare(visit(1), [0; 3], bounds(0.));
    assert_eq!(ledger.commit_ready(old, 1), Rejected(1));
    let latest = ledger.begin_prepare(visit(1), [0; 3], bounds(0.));
    assert_eq!(ledger.commit_ready(superseded, 2), Rejected(2));
    assert_eq!(ledger.commit_ready(latest, 3), Published { replaced: None });
    assert_eq!(ledger.cancel_activation(visit(1)), vec![3]);
}

#[test]
fn reconcile_isolates_overlapping_regions_respects_pinned_retire_and_rejects_stale_snapshot() {
    let mut ledger = PartitionActivationLedger::default();
    let key_a = visit(1);
    let scene_b: nara_core::AssetId = "0193f100-2222-7000-8000-000000000002".parse().unwrap();
    let key_b = SceneActivationKey::new(
        RegionId::new(scene_b, [0; 3]),
        SceneInstanceId::from_raw(1),
        1,
    );

    let t0 = ledger.begin_prepare(key_a, [0, 0, 0], bounds(0.));
    let t1 = ledger.begin_prepare(key_a, [0, 1, 0], bounds(1.));
    assert_eq!(ledger.commit_ready(t0, 10), Published { replaced: None });
    assert_eq!(ledger.commit_ready(t1, 11), Published { replaced: None });

    // Region B overlaps bounds(0.) while Region A's own cell at bounds(0.) is released:
    // Region A's released chunk must still be evicted.
    let cross_region = PartitionResidencySnapshot::from_cells(
        1.,
        [
            (
                WorldPartitionCell {
                    hlod_scene: None,
                    coord: [0, 0, 0],
                    bounds: None,
                    scene: key_a.region.scene,
                    priority: 0,
                },
                None,
                false,
            ),
            (
                WorldPartitionCell {
                    hlod_scene: None,
                    coord: [0, 1, 0],
                    bounds: None,
                    scene: key_a.region.scene,
                    priority: 0,
                },
                Some(key_a),
                false,
            ),
            (
                WorldPartitionCell {
                    hlod_scene: None,
                    coord: [0, 0, 0],
                    bounds: None,
                    scene: scene_b,
                    priority: 1,
                },
                Some(key_b),
                false,
            ),
        ],
    )
    .unwrap();
    assert_eq!(ledger.reconcile_snapshot(&cross_region), vec![10]);
    assert_eq!(ledger.published([0, 1, 0]), Some((key_a, &11)));

    // A pinned retiring cell (activation = None, pinned = true) keeps its payload mounted
    // until unpinned or explicitly retired.
    let pinned_retire = PartitionResidencySnapshot::from_cells(
        1.,
        [(
            WorldPartitionCell {
                hlod_scene: None,
                coord: [0, 1, 0],
                bounds: None,
                scene: key_a.region.scene,
                priority: 0,
            },
            None,
            true,
        )],
    )
    .unwrap();
    assert!(ledger.reconcile_snapshot(&pinned_retire).is_empty());
    assert_eq!(ledger.published([0, 1, 0]), Some((key_a, &11)));

    // A mixed-generation snapshot carrying both visit(1) and visit(2) must evict visit(1).
    let mixed = PartitionResidencySnapshot::from_cells(
        1.,
        [
            (
                WorldPartitionCell {
                    hlod_scene: None,
                    coord: [0, 1, 0],
                    bounds: None,
                    scene: key_a.region.scene,
                    priority: 0,
                },
                Some(key_a),
                false,
            ),
            (
                WorldPartitionCell {
                    hlod_scene: None,
                    coord: [0, 2, 0],
                    bounds: None,
                    scene: key_a.region.scene,
                    priority: 0,
                },
                Some(visit(2)),
                false,
            ),
        ],
    )
    .unwrap();
    assert_eq!(ledger.reconcile_snapshot(&mixed), vec![11]);

    // Advancing generation via begin_prepare also causes a delayed visit(1) snapshot to evict visit(1).
    let mut fresh = PartitionActivationLedger::default();
    let f1 = fresh.begin_prepare(visit(1), [0, 0, 0], bounds(0.));
    assert_eq!(fresh.commit_ready(f1, 21), Published { replaced: None });
    let _ = fresh.begin_prepare(visit(2), [0, 1, 0], bounds(1.));
    let delayed = PartitionResidencySnapshot::from_cells(
        1.,
        [(
            WorldPartitionCell {
                hlod_scene: None,
                coord: [0, 0, 0],
                bounds: None,
                scene: key_a.region.scene,
                priority: 0,
            },
            Some(visit(1)),
            false,
        )],
    )
    .unwrap();
    assert_eq!(fresh.reconcile_snapshot(&delayed), vec![21]);
}
