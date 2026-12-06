use std::{convert::Infallible, time::Duration};

use super::*;

fn fixture() -> ReplayLog {
    let mut log = ReplayLog::default();
    for tick in 1..=4 {
        let sample = ReplaySample {
            events: match tick {
                2 => vec![
                    ReplayCausalEvent::new("jump"),
                    ReplayCausalEvent::new("fire"),
                ],
                4 => vec![ReplayCausalEvent::new("land")],
                _ => Vec::new(),
            },
            quantities: vec![
                ReplayQuantity::new(
                    "position",
                    "m",
                    ReplayQuantityValue::Vec2([tick as f64, 2.0]),
                ),
                ReplayQuantity::new("speed", "m/s", 1.0),
            ],
        };
        log.push_tick(
            tick,
            Duration::from_millis(16),
            RecordedActions::default(),
            ReplayObservation::new([0; 32], sample),
        )
        .unwrap();
    }
    log
}

#[test]
fn exact_and_tolerance_tiers_observe_distinct_contracts() {
    let baseline = fixture();
    let actual = run_headless_replay(&baseline, ReplayMetadata::default(), |tick| {
        let mut sample = tick.sample.clone().unwrap();
        sample.quantities[0].value = ReplayQuantityValue::Vec2([tick.tick as f64 + 0.125, 2.0]);
        sample.quantities.reverse();
        Ok::<_, Infallible>(ReplayObservation::new([1; 32], sample))
    })
    .unwrap();
    assert_eq!(
        baseline.compare(&actual).divergence.unwrap().kind,
        ReplayDivergenceKind::Digest
    );
    let mut policy = ReplayTolerancePolicy::default();
    policy.set_default(0.0).unwrap();
    policy
        .add_quantity("position".into(), Some("m".into()), 0.125)
        .unwrap();
    let verification = ReplayVerification::CrossIsaTolerance(policy);
    assert_eq!(
        baseline.compare_with(&actual, &verification).verified_ticks,
        4
    );

    let mut actual = baseline.clone();
    actual.ticks[1].sample.as_mut().unwrap().events.swap(0, 1);
    for tier in [&ReplayVerification::BitExact, &verification] {
        let report = baseline.compare_with(&actual, tier);
        assert_eq!(report.verified_ticks, 1);
        let difference = report.divergence.unwrap();
        assert_eq!(difference.kind, ReplayDivergenceKind::CausalEvent);
        assert_eq!(difference.tick, Some(2));
        assert!(matches!(
            difference.detail,
            Some(ReplayDivergenceDetail::CausalEvent {
                expected_index: Some(0),
                actual_index: Some(0),
                ..
            })
        ));
    }
}

#[test]
fn event_windows_preserve_order_and_report_both_ticks() {
    let baseline = fixture();
    let mut actual = baseline.clone();
    let events = std::mem::take(&mut actual.ticks[1].sample.as_mut().unwrap().events);
    actual.ticks[2].sample.as_mut().unwrap().events = events;
    let mut policy = ReplayTolerancePolicy::default();
    policy.set_default(0.0).unwrap();
    assert_eq!(
        baseline
            .compare_with(
                &actual,
                &ReplayVerification::CrossIsaTolerance(policy.clone())
            )
            .divergence
            .unwrap()
            .tick,
        Some(2)
    );
    assert!(
        policy
            .set_event_tick_window(ReplayTolerancePolicy::MAX_EVENT_TICK_WINDOW + 1)
            .is_err()
    );
    policy.set_event_tick_window(1).unwrap();
    assert_eq!(
        baseline
            .compare_with(
                &actual,
                &ReplayVerification::CrossIsaTolerance(policy.clone())
            )
            .verified_ticks,
        4
    );
    let delayed = actual.ticks[2].sample.as_mut().unwrap().events.clone();
    actual.ticks[2].sample.as_mut().unwrap().events.clear();
    actual.ticks[3]
        .sample
        .as_mut()
        .unwrap()
        .events
        .splice(..0, delayed);
    let difference = baseline
        .compare_with(&actual, &ReplayVerification::CrossIsaTolerance(policy))
        .divergence
        .unwrap();
    assert_eq!(
        (
            difference.tick,
            difference.expected_tick,
            difference.actual_tick
        ),
        (Some(2), Some(2), Some(4))
    );
    assert!(matches!(
        difference.detail,
        Some(ReplayDivergenceDetail::CausalEvent { tick_window: 1, .. })
    ));
}

#[test]
fn tolerance_rejects_missing_invalid_or_out_of_budget_measurements() {
    use ReplayQuantityMismatch as Reason;
    let baseline = fixture();
    let mut policy = ReplayTolerancePolicy::default();
    for invalid in [f64::NAN, f64::INFINITY, -1.0] {
        assert_eq!(
            policy.set_default(invalid),
            Err(ReplayToleranceError::InvalidAbsolute)
        );
    }
    let strict = ReplayVerification::CrossIsaTolerance(policy.clone());
    assert!(matches!(
        baseline
            .compare_with(&baseline, &strict)
            .divergence
            .unwrap()
            .detail,
        Some(ReplayDivergenceDetail::Quantity {
            reason: Reason::MissingTolerance,
            ..
        })
    ));
    policy.set_default(0.1).unwrap();
    let rules = ReplayVerification::CrossIsaTolerance(policy);
    let mut actual = baseline.clone();
    actual.ticks[1].sample.as_mut().unwrap().quantities[0].unit = "px".into();
    let reason = |actual: &ReplayLog| {
        baseline
            .compare_with(actual, &rules)
            .divergence
            .unwrap()
            .detail
    };
    assert!(matches!(
        reason(&actual),
        Some(ReplayDivergenceDetail::Quantity {
            reason: Reason::Unit,
            ..
        })
    ));
    actual.ticks[1]
        .sample
        .as_mut()
        .unwrap()
        .quantities
        .remove(0);
    assert!(matches!(
        reason(&actual),
        Some(ReplayDivergenceDetail::Quantity {
            reason: Reason::Missing,
            actual: None,
            ..
        })
    ));
    actual.ticks[1].sample = baseline.ticks[1].sample.clone();
    actual.ticks[1].sample.as_mut().unwrap().quantities[0].value =
        ReplayQuantityValue::Vec2([2.0, 2.25]);
    assert!(matches!(
        reason(&actual),
        Some(ReplayDivergenceDetail::Quantity {
            reason: Reason::ToleranceExceeded,
            component: Some(1),
            absolute_error: Some(0.25),
            tolerance: Some(0.1),
            ..
        })
    ));
    actual.ticks[1].sample.as_mut().unwrap().quantities[0].value =
        ReplayQuantityValue::Vec2([2.0, f64::INFINITY]);
    assert_eq!(
        baseline.compare_with(&actual, &rules).status,
        ReplayVerificationStatus::InvalidLog
    );
    actual.ticks[1].sample = None;
    assert!(matches!(
        reason(&actual),
        Some(ReplayDivergenceDetail::MissingSample {
            expected_present: true,
            actual_present: false
        })
    ));
}

#[test]
fn explicitly_configured_quantities_must_appear_at_least_once() {
    let mut journal = fixture();
    let mut policy = ReplayTolerancePolicy::default();
    policy.set_default(0.0).unwrap();
    policy
        .add_quantity("altitude".into(), Some("m".into()), 0.1)
        .unwrap();
    let rules = ReplayVerification::CrossIsaTolerance(policy);
    let report = journal.compare_with(&journal, &rules);
    assert_eq!(report.status, ReplayVerificationStatus::Diverged);
    assert_eq!(report.verified_ticks, 4);
    assert_eq!(
        report.divergence.unwrap().detail,
        Some(ReplayDivergenceDetail::RequiredQuantity {
            name: "altitude".into(),
            unit: Some("m".into()),
        })
    );
    journal.ticks[3]
        .sample
        .as_mut()
        .unwrap()
        .quantities
        .push(ReplayQuantity::new("altitude", "m", 3.0));
    assert_eq!(
        journal.compare_with(&journal, &rules).status,
        ReplayVerificationStatus::Matched
    );
}

fn oversized_metadata() -> [(ReplayMetadata, ReplayMetadataError); 5] {
    let long = "a".repeat(ReplayMetadata::MAX_STRING_BYTES);
    [
        (
            ReplayMetadata {
                physics_features: vec!["f".into(); ReplayMetadata::MAX_PHYSICS_FEATURES + 1],
                ..Default::default()
            },
            ReplayMetadataError::FeatureLimit,
        ),
        (
            ReplayMetadata {
                asset_fingerprints: (0..=ReplayMetadata::MAX_ASSET_FINGERPRINTS)
                    .map(|key| (key.to_string(), "hash".into()))
                    .collect(),
                ..Default::default()
            },
            ReplayMetadataError::AssetLimit,
        ),
        (
            ReplayMetadata {
                scene_fingerprint: Some(format!("{long}a")),
                ..Default::default()
            },
            ReplayMetadataError::StringLimit,
        ),
        (
            ReplayMetadata {
                asset_fingerprints: [(format!("{long}a"), "hash".into())].into(),
                ..Default::default()
            },
            ReplayMetadataError::StringLimit,
        ),
        (
            ReplayMetadata {
                physics_features: vec![long.clone(); ReplayMetadata::MAX_PHYSICS_FEATURES],
                asset_fingerprints: (0..(ReplayMetadata::MAX_TEXT_BYTES / long.len()))
                    .map(|key| (key.to_string(), long.clone()))
                    .collect(),
                ..Default::default()
            },
            ReplayMetadataError::TextBudget,
        ),
    ]
}

#[test]
fn programmatic_logs_reject_provenance_that_exceeds_the_wire_limits() {
    for (metadata, error) in oversized_metadata() {
        let mut log = fixture();
        assert_eq!(metadata.validate(), Err(error));
        assert_eq!(log.set_metadata(metadata.clone()), Err(error));
        assert_eq!(log.metadata(), &ReplayMetadata::default());
        log.metadata = metadata;
        assert_eq!(log.validate(), Err(ReplayError::InvalidMetadata(error)));
        assert_eq!(
            log.compare(&log).status,
            ReplayVerificationStatus::InvalidLog
        );
    }
}

#[cfg(feature = "serde")]
#[test]
fn metadata_limits_apply_to_logs_and_both_report_fields() {
    let log = fixture();
    let report = log.compare(&log);
    for (metadata, error) in oversized_metadata() {
        let wire = serde_json::to_value(metadata).unwrap();
        let mut log = serde_json::to_value(&log).unwrap();
        log["metadata"] = wire.clone();
        let message = serde_json::from_value::<ReplayLog>(log)
            .unwrap_err()
            .to_string();
        assert_eq!(message, error.to_string());
        for field in ["expected_metadata", "actual_metadata"] {
            let mut report = serde_json::to_value(&report).unwrap();
            report[field] = wire.clone();
            let message = serde_json::from_value::<ReplayVerificationReport>(report)
                .unwrap_err()
                .to_string();
            assert_eq!(message, error.to_string());
        }
    }
    assert!(
        serde_json::from_str::<ReplayMetadata>(
            r#"{"asset_fingerprints":{"key":"one","key":"two"}}"#
        )
        .is_err()
    );
    assert!(serde_json::from_str::<ReplayMetadata>(r#"{"seed":null,"seed":2}"#).is_err());
    let mut metadata = ReplayMetadata::default();
    metadata
        .asset_fingerprints
        .insert("asset".into(), "hash".into());
    metadata
        .physics_features
        .push("enhanced-determinism".into());
    let json = serde_json::to_string(&metadata).unwrap();
    assert_eq!(
        serde_json::from_str::<ReplayMetadata>(&json).unwrap(),
        metadata
    );
}
