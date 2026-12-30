use super::*;

fn outcome(writes: &mut PendingWrites, effect: &WriteEffect, rejected: bool) {
    let submission = writes.next_sequence();
    writes.record_outcome(
        effect,
        rejected,
        CausalOrder {
            stamp: None,
            submission,
            index: 0,
        },
        None,
    );
}

fn target(index: u16) -> LiveEntityAddress {
    LiveEntityAddress {
        instance: LiveSceneInstanceId(2),
        entity: format!("90b87da8-b82a-4a5f-90d0-ab6ea378{index:04x}")
            .parse()
            .unwrap(),
    }
}

fn field(target: LiveEntityAddress, path: &str) -> LiveFieldAddress {
    LiveFieldAddress {
        target,
        component: ComponentTypeId::new(Transform::COMPONENT_ID),
        path: if path.is_empty() {
            ComponentFieldPath::empty()
        } else {
            path.parse().unwrap()
        },
    }
}

fn packed(operation: LiveWriteOp) -> ReliableWriteBatch {
    ReliableWriteBatch::new(
        37,
        1,
        1,
        ReliableWritePayload {
            fence: LiveFence::default(),
            expected_revision: None,
            operations: vec![FencedWrite {
                operation,
                expected_value: None,
                expected_field_version: None,
            }],
        },
    )
    .unwrap()
}

#[test]
fn packed_xy_receipts_invalidate_only_xy_and_overlapping_parent_samples() {
    let targets = [target(1), target(2)];
    let batch = packed(LiveWriteOp::WriteTransformsXy {
        targets: targets.to_vec(),
        values: vec![10.0, 20.0, 30.0, 40.0],
    });
    let stamp = LiveSampleStamp {
        session_epoch: 37,
        control_gen: 5,
        fixed_tick: 13,
        sample_phase: SamplePhase::Paused,
    };
    let mut cache = LiveSampleCache::default();
    let mut observations = Vec::new();
    for target in [targets[0], targets[1], target(3)] {
        for path in [
            "",
            "translation",
            "translation.x",
            "translation.y",
            "translation.z",
            "rotation",
            "rotation.x",
            "rotation.w",
            "scale",
            "scale.x",
            "scale.z",
        ] {
            let sample = LiveFieldSample {
                field_version: None,
                translation: None,
                stamp,
                field: field(target, path),
                value: ComponentValue::f64(7.0).unwrap(),
            };
            let affected = targets.contains(&target)
                && ["", "translation", "translation.x", "translation.y"].contains(&path);
            assert_eq!(batch.effects[0].affects(&sample.field), affected, "{path}");
            cache.record(sample.clone());
            observations.push((sample, affected));
        }
    }
    let mut writes = PendingWrites::default();
    writes.remember(&batch);
    writes.reconcile(
        ReliableWriteReceipt {
            key: batch.key(),
            stamp: LiveSampleStamp {
                fixed_tick: stamp.fixed_tick + 1,
                ..stamp
            },
            committed_prefix: 1,
            failed_op: None,
            unattempted_suffix: 0,
        },
        &mut cache,
    );
    assert!(writes.batches.is_empty());
    for (sample, affected) in &observations {
        assert!(!writes.rejected(&sample.field));
        cache.record(sample.clone());
        assert_eq!(
            cache.samples.iter().any(|(cached, _, _)| cached == sample),
            !*affected
        );
    }
    let mut full = packed(LiveWriteOp::WriteTransforms {
        targets: targets.to_vec(),
        values: [1.0, 2.0, 3.0, 0.0, 0.0, 0.0, 1.0, 2.0, 3.0, 4.0].repeat(2),
    });
    full.key.op_id = 2;
    writes.remember(&full);
    writes.reconcile(
        ReliableWriteReceipt {
            key: full.key(),
            stamp: LiveSampleStamp {
                fixed_tick: stamp.fixed_tick + 2,
                ..stamp
            },
            committed_prefix: 1,
            failed_op: None,
            unattempted_suffix: 0,
        },
        &mut cache,
    );
    for (sample, _) in observations {
        cache.record(sample.clone());
        assert_eq!(
            cache.samples.iter().any(|(cached, _, _)| cached == &sample),
            !targets.contains(&sample.field.target)
        );
    }
}

#[test]
fn packed_rejections_and_retries_preserve_sibling_and_other_target_outcomes() {
    let targets = [target(1), target(2)];
    let xy = packed(LiveWriteOp::WriteTransformsXy {
        targets: targets.to_vec(),
        values: vec![10.0, 20.0, 30.0, 40.0],
    });
    let full = packed(LiveWriteOp::WriteTransforms {
        targets: targets.to_vec(),
        values: [1.0, 2.0, 3.0, 0.0, 0.0, 0.0, 1.0, 2.0, 3.0, 4.0].repeat(2),
    });
    let paths = [
        "",
        "translation",
        "translation.x",
        "translation.y",
        "translation.z",
        "rotation",
        "rotation.w",
        "scale",
        "scale.z",
    ];
    let mut writes = PendingWrites::default();
    writes.remember(&xy);
    writes.reject_batch(xy.key());
    for path in paths {
        assert_eq!(
            writes.rejected(&field(targets[0], path)),
            ["", "translation", "translation.x", "translation.y"].contains(&path)
        );
        assert!(!writes.rejected(&field(target(3), path)));
        assert!(full.effects[0].affects(&field(targets[0], path)));
    }
    outcome(&mut writes, &full.effects[0], true);
    let retry = WriteEffect::TranslationXy {
        targets: vec![targets[0]],
    };
    outcome(&mut writes, &retry, false);
    assert!(!writes.rejected(&field(targets[0], "translation.x")));
    assert!(!writes.rejected(&field(targets[0], "translation.y")));
    for path in ["translation.z", "rotation", "scale.z"] {
        assert!(writes.rejected(&field(targets[0], path)));
    }
    assert!(writes.rejected(&field(targets[1], "translation.x")));
    outcome(
        &mut writes,
        &WriteEffect::Component {
            targets: vec![targets[0]],
            component: ComponentTypeId::new(Transform::COMPONENT_ID),
        },
        false,
    );
    for path in paths {
        assert!(!writes.rejected(&field(targets[0], path)));
        assert!(writes.rejected(&field(targets[1], path)));
    }
}

#[test]
fn transform_retries_prune_only_committed_entities_and_paths() {
    let address = |index| LiveEntityAddress {
        instance: LiveSceneInstanceId(1),
        entity: format!("90b87da8-b82a-4a5f-90d0-ab6ea378{index:04x}")
            .parse()
            .unwrap(),
    };
    let [a, b, c] = [1, 2, 3].map(address);
    let component = ComponentTypeId::new(Transform::COMPONENT_ID);
    let batch = |targets| WriteEffect::Component {
        targets,
        component: component.clone(),
    };
    let field = |target, name| LiveFieldAddress {
        target,
        component: component.clone(),
        path: ComponentFieldPath::from_fields([name]),
    };
    let mut writes = PendingWrites::default();
    outcome(&mut writes, &batch(vec![a, b, c]), true);
    outcome(&mut writes, &batch(vec![b]), false);
    assert!(writes.rejected(&field(a, "scale")));
    assert!(!writes.rejected(&field(b, "scale")));
    let scale = WriteEffect::Field {
        affected: field(c, "scale"),
        exact: None,
    };
    outcome(&mut writes, &scale, false);
    assert!(!writes.rejected(&field(c, "scale")));
    assert!(writes.rejected(&field(c, "translation")));
    outcome(&mut writes, &batch(vec![c, a]), false);
    assert!(
        writes
            .outcomes
            .records
            .values()
            .flatten()
            .all(|outcome| !outcome.rejected)
    );
}

#[test]
fn full_xy_batch_keeps_first_invalidation_rejection_and_original_z_stamp() {
    let targets = (1..=4096).map(target).collect::<Vec<_>>();
    let batch = packed(LiveWriteOp::WriteTransformsXy {
        targets,
        values: [5., 6.].repeat(4096),
    });
    let stamp = LiveSampleStamp {
        session_epoch: 37,
        control_gen: 1,
        fixed_tick: 2,
        sample_phase: SamplePhase::Paused,
    };
    let mut cache = LiveSampleCache::default();
    let sample = LiveFieldSample {
        field_version: None,
        translation: None,
        field: field(target(1), "translation"),
        stamp,
        value: Transform::from_xyz(0., 0., 30.)
            .get_field(&"translation".parse().unwrap())
            .unwrap(),
    };
    cache.record(sample.clone());
    let mut writes = PendingWrites::default();
    writes.remember(&batch);
    writes.reject_batch(batch.key());
    assert_eq!(writes.outcomes.count, 4096);
    assert!(writes.rejected(&field(target(1), "translation.x")));
    assert!(!writes.rejected(&field(target(1), "translation.z")));
    batch.effects[0].apply(
        CausalOrder::observation(
            LiveSampleStamp {
                fixed_tick: 3,
                ..stamp
            },
            2,
        ),
        &mut cache,
    );
    assert_eq!(cache.invalidations.count, 4096);
    cache.record(sample);
    assert_eq!(cache.samples.len(), 1);
    let z = &cache.samples[0].0;
    assert_eq!(z.field, field(target(1), "translation.z"));
    assert_eq!(z.stamp, stamp);
    assert_eq!(z.value.as_f64(), Some(30.));
}

fn submit(caller: u64, op: u64, paths: &[&str], value: f64) -> ReliableWriteBatch {
    let operations = paths
        .iter()
        .map(|&path| FencedWrite {
            expected_value: None,
            expected_field_version: None,
            operation: if path == "xy" {
                LiveWriteOp::WriteTransformsXy {
                    targets: vec![target(1)],
                    values: vec![1., 2.],
                }
            } else {
                let address = field(target(1), path);
                LiveWriteOp::WriteField {
                    target: address.target,
                    component: address.component,
                    path: address.path,
                    value: ComponentValue::f64(value).unwrap(),
                }
            },
        })
        .collect();
    ReliableWriteBatch::new(
        37,
        caller,
        op,
        ReliableWritePayload {
            fence: LiveFence::default(),
            expected_revision: None,
            operations,
        },
    )
    .unwrap()
}

fn receipt(batch: &ReliableWriteBatch, tick: u64, failed: Option<u32>) -> ReliableWriteReceipt {
    ReliableWriteReceipt {
        key: batch.key(),
        stamp: LiveSampleStamp {
            session_epoch: 37,
            control_gen: 1,
            fixed_tick: tick,
            sample_phase: SamplePhase::Paused,
        },
        committed_prefix: failed.unwrap_or(batch.op_count),
        failed_op: failed.map(|index| FailedWrite {
            index,
            error: LiveWriteError::Validation,
        }),
        unattempted_suffix: failed.map_or(0, |index| batch.op_count - index - 1),
    }
}

#[test]
fn reverse_receipts_order_overlapping_scopes_by_stamp_then_submission_across_callers() {
    for (older, newer, failed, expected) in [
        (
            "translation.x",
            "translation.x",
            true,
            [false, false, false],
        ),
        (
            "translation.x",
            "translation.x",
            false,
            [true, false, false],
        ),
        ("translation", "translation.x", true, [false, true, true]),
        ("translation.x", "translation", true, [false, false, false]),
        ("translation", "translation.y", false, [false, true, false]),
        ("translation.x", "translation.y", true, [true, false, false]),
        ("translation", "xy", true, [false, false, true]),
        ("xy", "translation.x", true, [false, true, false]),
        ("xy", "translation", true, [false, false, false]),
        ("translation.y", "xy", true, [false, false, false]),
        ("xy", "translation.z", true, [true, true, false]),
        ("translation.z", "xy", true, [false, false, true]),
        ("translation", "xy", false, [true, true, false]),
    ] {
        for (caller, op, tick) in [(8, 101, 2), (8, 101, 1), (1, 1, 1)] {
            let mut writes = PendingWrites::default();
            let mut cache = LiveSampleCache::default();
            let a = submit(8, 100, &[older], 1.);
            let b = submit(caller, op, &[newer], 2.);
            writes.remember(&a);
            writes.remember(&b);
            writes.reconcile(receipt(&b, tick, (!failed).then_some(0)), &mut cache);
            assert!(writes.batches.contains_key(&a.key()));
            writes.remember(&a);
            writes.reconcile(receipt(&a, 1, failed.then_some(0)), &mut cache);
            assert!(writes.batches.is_empty());
            let rejected = |path| writes.rejected(&field(target(1), path));
            assert_eq!(
                ["translation.x", "translation.y", "translation.z"].map(rejected),
                expected,
                "{older} -> {newer}"
            );
            assert_eq!(rejected("translation"), expected.contains(&true));
            assert!(!rejected("rotation"));
        }
    }
}

#[test]
fn unstamped_batch_rejections_use_original_submission_not_resolution_or_retry() {
    for reject_first in [true, false] {
        let mut writes = PendingWrites::default();
        let mut cache = LiveSampleCache::default();
        let a = submit(2, 100, &["translation"], 1.);
        let b = submit(1, 1, &["xy"], 2.);
        writes.remember(&a);
        writes.remember(&b);
        writes.remember(&a);
        if reject_first {
            writes.reconcile(receipt(&b, 2, None), &mut cache);
            writes.reject_batch(a.key());
            writes.remember(&a);
            writes.reject_batch(a.key());
        } else {
            writes.reject_batch(b.key());
            writes.reconcile(receipt(&a, 1, None), &mut cache);
        }
        assert_eq!(
            writes.rejected(&field(target(1), "translation.x")),
            !reject_first
        );
        assert_eq!(
            writes.rejected(&field(target(1), "translation.z")),
            reject_first
        );
    }
}

#[test]
fn runtime_stamp_precedes_submission_and_equal_stamps_keep_the_newest_review_sample() {
    for (first_tick, expected) in [(1, 2.), (2, 1.)] {
        let mut writes = PendingWrites::default();
        let mut cache = LiveSampleCache::default();
        let a = submit(8, 10, &["scale.x"], 1.);
        let b = submit(1, 1, &["scale.x"], 2.);
        writes.remember(&a);
        writes.remember(&b);
        writes.reconcile(receipt(&b, 1, None), &mut cache);
        writes.reconcile(receipt(&a, first_tick, None), &mut cache);
        writes.remember(&a);
        writes.reconcile(receipt(&a, first_tick, None), &mut cache);
        assert_eq!(cache.samples.len(), 1);
        assert_eq!(cache.samples[0].0.value.as_f64(), Some(expected));
    }
}

#[test]
fn newer_runtime_failure_beats_a_later_submission_with_an_older_stamp() {
    let mut writes = PendingWrites::default();
    let mut cache = LiveSampleCache::default();
    let failed = submit(1, 1, &["translation.x"], 1.);
    let success = submit(2, 1, &["translation"], 2.);
    writes.remember(&failed);
    writes.remember(&success);
    writes.reconcile(receipt(&failed, 3, Some(0)), &mut cache);
    writes.reconcile(receipt(&success, 2, None), &mut cache);
    assert!(writes.rejected(&field(target(1), "translation.x")));
    assert!(!writes.rejected(&field(target(1), "translation.y")));
}

#[test]
fn separate_successful_axes_clear_a_delayed_packed_rejection() {
    let mut writes = PendingWrites::default();
    let mut cache = LiveSampleCache::default();
    let packed = submit(1, 1, &["xy"], 1.);
    let axes = submit(1, 2, &["translation.x", "translation.y"], 2.);
    writes.remember(&packed);
    writes.remember(&axes);
    writes.reconcile(receipt(&axes, 1, None), &mut cache);
    writes.reconcile(receipt(&packed, 1, Some(0)), &mut cache);
    assert!(!writes.rejected(&field(target(1), "translation")));
}

#[test]
fn failed_batch_index_beats_its_committed_prefix_without_touching_the_suffix() {
    let mut writes = PendingWrites::default();
    let mut cache = LiveSampleCache::default();
    let batch = submit(1, 1, &["translation", "translation.x", "translation.z"], 1.);
    writes.remember(&batch);
    writes.reconcile(receipt(&batch, 1, Some(1)), &mut cache);
    assert!(writes.rejected(&field(target(1), "translation.x")));
    assert!(!writes.rejected(&field(target(1), "translation.z")));
    assert!(writes.rejected(&field(target(1), "translation")));
}

#[test]
fn late_lookup_cannot_resurrect_scale_after_eight_maximum_packed_batches() {
    let mut writes = PendingWrites::default();
    let mut cache = LiveSampleCache::default();
    let old = submit(2, 1, &["scale.x"], 9.);
    writes.remember(&old);
    let full = packed(LiveWriteOp::WriteTransforms {
        targets: vec![target(1)],
        values: vec![1., 2., 3., 0., 0., 0., 1., 2., 3., 4.],
    });
    writes.remember(&full);
    writes.reconcile(receipt(&full, 2, None), &mut cache);
    for i in 0..8u16 {
        let start = i * 4096 + 2;
        let mut other = packed(LiveWriteOp::WriteTransformsXy {
            targets: (start..start + 4096).map(target).collect(),
            values: [1., 2.].repeat(4096),
        });
        other.key.op_id = u64::from(i) + 2;
        writes.remember(&other);
        writes.reconcile(receipt(&other, 3, None), &mut cache);
    }
    let scale = field(target(1), "scale.x");
    assert!(!writes.outcomes.for_target(scale.target).is_empty());
    assert!(writes.outcomes.count <= MAX_WRITE_RECORDS);
    assert!(cache.invalidations.count <= MAX_WRITE_RECORDS);
    writes.reconcile(receipt(&old, 1, None), &mut cache);
    assert!(cache.samples.is_empty());
    assert!(!writes.rejected(&scale));
}

#[test]
fn official_retry_preserves_an_earlier_tentative_suffix_failure() {
    let mut writes = PendingWrites::default();
    let mut cache = LiveSampleCache::default();
    let a = submit(1, 1, &["translation.y"], 1.);
    let b = submit(2, 1, &["translation.x", "translation.y"], 2.);
    for batch in [&a, &b, &b] {
        writes.remember(batch);
        writes.reject_batch(batch.key());
    }
    writes.remember(&b);
    writes.reconcile(receipt(&b, 1, Some(0)), &mut cache);
    let y = field(target(1), "translation.y");
    assert!(writes.rejected(&y));
    writes.remember(&a);
    writes.reconcile(receipt(&a, 2, None), &mut cache);
    assert!(!writes.rejected(&y));
    assert!(writes.rejected(&field(target(1), "translation.x")));
}

#[test]
fn packed_xy_and_z_clear_a_parent_translation_rejection_in_either_order() {
    for paths in [["xy", "translation.z"], ["translation.z", "xy"]] {
        let mut writes = PendingWrites::default();
        let mut cache = LiveSampleCache::default();
        for (i, path) in ["translation", paths[0], paths[1]].into_iter().enumerate() {
            let batch = submit(1, i as u64 + 1, &[path], 1.);
            writes.remember(&batch);
            writes.reconcile(receipt(&batch, 1, (i == 0).then_some(0)), &mut cache);
            for path in ["translation", ""] {
                assert_eq!(writes.rejected(&field(target(1), path)), i != 2);
            }
        }
    }
}
