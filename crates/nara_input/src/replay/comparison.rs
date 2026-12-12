use std::collections::BTreeMap;

use super::{
    RecordedTick, ReplayCausalEvent, ReplayDivergence, ReplayDivergenceDetail,
    ReplayDivergenceKind, ReplayLog, ReplayQuantity, ReplayQuantityMismatch, ReplayTolerancePolicy,
    ReplayVerification, ReplayVerificationReport,
};

impl ReplayLog {
    #[must_use]
    pub fn compare(&self, actual: &Self) -> ReplayVerificationReport {
        self.compare_with(actual, &ReplayVerification::BitExact)
    }

    /// Compares two fixed-step journals. Provenance differences are reported independently
    /// of the simulation result so a caller can decide which environments to qualify.
    #[must_use]
    pub fn compare_with(
        &self,
        actual: &Self,
        verification: &ReplayVerification,
    ) -> ReplayVerificationReport {
        self.compare_journals(actual, verification, false)
    }

    /// Verifies an execution journal, including the resolved inputs reported by the driver.
    #[must_use]
    pub fn compare_execution(
        &self,
        actual: &Self,
        verification: &ReplayVerification,
    ) -> ReplayVerificationReport {
        self.compare_journals(actual, verification, true)
    }

    fn compare_journals(
        &self,
        actual: &Self,
        verification: &ReplayVerification,
        compare_inputs: bool,
    ) -> ReplayVerificationReport {
        let report = |verified_ticks, divergence| {
            ReplayVerificationReport::new(
                verification.tier(),
                self,
                actual.metadata.clone(),
                verified_ticks,
                actual.ticks.len(),
                divergence,
            )
        };
        let validate = |log: &Self| {
            log.metadata.validate().map_err(|_| None)?;
            log.validate_ticks()
        };
        if let Err(tick) = validate(self).and_then(|()| validate(actual)) {
            let mut difference = ReplayDivergence::at(ReplayDivergenceKind::InvalidLog, None, None);
            difference.tick = tick;
            return report(0, Some(difference));
        }
        let common = self.ticks.len().min(actual.ticks.len());
        let (window, mut missing_rules) = match verification {
            ReplayVerification::BitExact => (0, BTreeMap::new()),
            ReplayVerification::CrossIsaTolerance(policy) => (
                policy.event_tick_window(),
                policy.required_quantities().collect(),
            ),
        };
        let mut causal = if window > 0 {
            let available = self
                .ticks
                .iter()
                .zip(&actual.ticks)
                .position(|(expected, observed)| {
                    expected.sample.is_none() || observed.sample.is_none()
                })
                .unwrap_or(actual.ticks.len());
            windowed_causal_difference(
                &self.ticks,
                &actual.ticks[..available],
                window,
                self.ticks.get(available).map(|entry| entry.tick),
            )
        } else {
            None
        };
        let mut compared_quantities = 0;
        let mut compared_events = 0;
        let mut first_digest_difference = None;
        for (index, (expected, observed)) in self.ticks.iter().zip(&actual.ticks).enumerate() {
            let difference = time_difference(expected, observed)
                .or_else(|| {
                    (compare_inputs && !expected.actions.matches(&observed.actions)).then(|| {
                        ReplayDivergence::at(
                            ReplayDivergenceKind::Input,
                            Some(expected),
                            Some(observed),
                        )
                    })
                })
                .or_else(|| match verification {
                    ReplayVerification::BitExact => bit_exact_difference(expected, observed),
                    ReplayVerification::CrossIsaTolerance(policy) => {
                        if causal.as_ref().is_some_and(|(at, _)| *at == index) {
                            return causal.take().map(|(_, difference)| difference);
                        }
                        tolerance_difference(expected, observed, policy, &mut missing_rules)
                    }
                });
            if difference.is_some() {
                return report(index, difference);
            }
            if let ReplayVerification::CrossIsaTolerance(_) = verification
                && let Some(sample) = &expected.sample
            {
                compared_quantities += sample.quantities.len();
                compared_events += sample.events.len();
                if expected.digest != observed.digest && first_digest_difference.is_none() {
                    first_digest_difference = Some((index, expected, observed));
                }
            }
        }
        if self.ticks.len() != actual.ticks.len() {
            return report(
                common,
                Some(ReplayDivergence::at(
                    ReplayDivergenceKind::Length,
                    self.ticks.get(common),
                    actual.ticks.get(common),
                )),
            );
        }
        if let Some((&name, &unit)) = missing_rules.first_key_value() {
            let mut difference = ReplayDivergence::at(ReplayDivergenceKind::Quantity, None, None);
            difference.detail = Some(ReplayDivergenceDetail::RequiredQuantity {
                name: name.to_owned(),
                unit: unit.map(str::to_owned),
            });
            return report(common, Some(difference));
        }
        if let ReplayVerification::CrossIsaTolerance(policy) = verification
            && !policy.allows_empty_observations()
            && compared_quantities == 0
            && compared_events == 0
            && let Some((index, expected, observed)) = first_digest_difference
        {
            return report(
                index,
                Some(ReplayDivergence::at(
                    ReplayDivergenceKind::InsufficientObservation,
                    Some(expected),
                    Some(observed),
                )),
            );
        }
        report(common, None)
    }
}

fn time_difference(expected: &RecordedTick, actual: &RecordedTick) -> Option<ReplayDivergence> {
    let (kind, detail) = if expected.tick != actual.tick {
        (ReplayDivergenceKind::Tick, None)
    } else if expected.delta != actual.delta {
        (ReplayDivergenceKind::Delta, None)
    } else if expected.same_frame_continuation != actual.same_frame_continuation {
        (
            ReplayDivergenceKind::Delta,
            Some(ReplayDivergenceDetail::FrameGrouping {
                expected_continuation: expected.same_frame_continuation,
                actual_continuation: actual.same_frame_continuation,
            }),
        )
    } else {
        let first = &expected.preceding_empty_frames;
        let second = &actual.preceding_empty_frames;
        let index = first
            .iter()
            .zip(second)
            .position(|(a, b)| a != b)
            .unwrap_or(first.len().min(second.len()));
        if index == first.len() && index == second.len() {
            return None;
        }
        (
            ReplayDivergenceKind::Delta,
            Some(ReplayDivergenceDetail::EmptyFrames {
                index,
                expected_count: first.len(),
                actual_count: second.len(),
                expected: first.get(index).copied(),
                actual: second.get(index).copied(),
            }),
        )
    };
    let mut difference = ReplayDivergence::at(kind, Some(expected), Some(actual));
    difference.detail = detail;
    Some(difference)
}

pub(super) fn bit_exact_difference(
    expected: &RecordedTick,
    actual: &RecordedTick,
) -> Option<ReplayDivergence> {
    if expected.digest != actual.digest {
        return Some(ReplayDivergence::at(
            ReplayDivergenceKind::Digest,
            Some(expected),
            Some(actual),
        ));
    }
    expected.sample.as_ref()?;
    tick_causal_difference(expected, actual)
}

fn tolerance_difference(
    expected: &RecordedTick,
    actual: &RecordedTick,
    policy: &ReplayTolerancePolicy,
    missing_rules: &mut BTreeMap<&str, Option<&str>>,
) -> Option<ReplayDivergence> {
    let (Some(baseline), Some(observed)) = (&expected.sample, &actual.sample) else {
        let mut difference = ReplayDivergence::at(
            ReplayDivergenceKind::MissingSample,
            Some(expected),
            Some(actual),
        );
        difference.detail = Some(ReplayDivergenceDetail::MissingSample {
            expected_present: expected.sample.is_some(),
            actual_present: actual.sample.is_some(),
        });
        return Some(difference);
    };
    if policy.event_tick_window() == 0
        && let Some(causal) = tick_causal_difference(expected, actual)
    {
        return Some(causal);
    }
    let mut quantities = BTreeMap::new();
    for quantity in &baseline.quantities {
        quantities
            .entry(quantity.name.as_str())
            .or_insert((None, None))
            .0 = Some(quantity);
    }
    for quantity in &observed.quantities {
        quantities
            .entry(quantity.name.as_str())
            .or_insert((None, None))
            .1 = Some(quantity);
    }
    for (name, (baseline, observed)) in quantities {
        if let Some(detail) = compare_quantity(name, baseline, observed, policy) {
            let mut difference =
                ReplayDivergence::at(ReplayDivergenceKind::Quantity, Some(expected), Some(actual));
            difference.detail = Some(detail);
            return Some(difference);
        }
        missing_rules.remove(name);
    }
    None
}

pub(super) fn compare_quantity(
    name: &str,
    expected: Option<&ReplayQuantity>,
    actual: Option<&ReplayQuantity>,
    policy: &ReplayTolerancePolicy,
) -> Option<ReplayDivergenceDetail> {
    use ReplayQuantityMismatch as Reason;
    let detail = |reason, tolerance, component, absolute_error| ReplayDivergenceDetail::Quantity {
        name: name.to_owned(),
        reason,
        expected: expected.cloned(),
        actual: actual.cloned(),
        tolerance,
        component,
        absolute_error,
    };
    let (Some(expected), Some(actual)) = (expected, actual) else {
        return Some(detail(Reason::Missing, None, None, None));
    };
    if expected.unit != actual.unit {
        return Some(detail(Reason::Unit, None, None, None));
    }
    let baseline = expected.value.components();
    let observed = actual.value.components();
    if baseline.len() != observed.len() {
        return Some(detail(Reason::Shape, None, None, None));
    }
    let Some(tolerance) = policy.absolute_for(name, &expected.unit) else {
        return Some(detail(Reason::MissingTolerance, None, None, None));
    };
    for (index, (expected, actual)) in baseline.iter().zip(observed).enumerate() {
        let error = (expected - actual).abs();
        if error > tolerance {
            return Some(detail(
                Reason::ToleranceExceeded,
                Some(tolerance),
                Some(index as u8),
                error.is_finite().then_some(error),
            ));
        }
    }
    None
}

fn tick_causal_difference(
    expected: &RecordedTick,
    actual: &RecordedTick,
) -> Option<ReplayDivergence> {
    let baseline = expected.events();
    let observed = actual.events();
    for index in 0..baseline.len().max(observed.len()) {
        let first = baseline.get(index);
        let second = observed.get(index);
        if first != second {
            return Some(causal_difference(
                Some(expected),
                Some(actual),
                first.map(|event| (index, event)),
                second.map(|event| (index, event)),
                0,
            ));
        }
    }
    None
}

fn causal_difference(
    expected_tick: Option<&RecordedTick>,
    actual_tick: Option<&RecordedTick>,
    expected: Option<(usize, &ReplayCausalEvent)>,
    actual: Option<(usize, &ReplayCausalEvent)>,
    window: u32,
) -> ReplayDivergence {
    let mut difference = ReplayDivergence::at(
        ReplayDivergenceKind::CausalEvent,
        expected_tick,
        actual_tick,
    );
    difference.tick = difference
        .expected_tick
        .into_iter()
        .chain(difference.actual_tick)
        .min();
    difference.detail = Some(ReplayDivergenceDetail::CausalEvent {
        expected_index: expected.map(|(index, _)| index as u32),
        actual_index: actual.map(|(index, _)| index as u32),
        expected: expected.map(|(_, event)| event.clone()),
        actual: actual.map(|(_, event)| event.clone()),
        tick_window: window,
    });
    difference
}

type IndexedEvent<'a> = (usize, &'a RecordedTick, usize, &'a ReplayCausalEvent);

fn events(ticks: &[RecordedTick]) -> impl Iterator<Item = IndexedEvent<'_>> {
    ticks.iter().enumerate().flat_map(|(tick_index, tick)| {
        tick.events()
            .iter()
            .enumerate()
            .map(move |(index, event)| (tick_index, tick, index, event))
    })
}

fn windowed_causal_difference(
    expected: &[RecordedTick],
    actual: &[RecordedTick],
    window: u32,
    unavailable_tick: Option<u64>,
) -> Option<(usize, ReplayDivergence)> {
    let (mut expected, mut actual) = (events(expected), events(actual));
    loop {
        let (first, second) = (expected.next(), actual.next());
        match (first, second) {
            (None, None) => return None,
            (Some((_, tick, _, _)), None)
                if unavailable_tick.is_some_and(|unavailable| {
                    unavailable <= tick.tick.saturating_add(u64::from(window))
                }) =>
            {
                return None;
            }
            (Some((_, tick, _, event)), Some((_, other_tick, _, other_event)))
                if event == other_event
                    && tick.tick.abs_diff(other_tick.tick) <= u64::from(window) =>
            {
                continue;
            }
            _ => {
                let at = first
                    .into_iter()
                    .chain(second)
                    .map(|(index, ..)| index)
                    .min()?;
                return Some((
                    at,
                    causal_difference(
                        first.map(|(_, tick, _, _)| tick),
                        second.map(|(_, tick, _, _)| tick),
                        first.map(|(_, _, index, event)| (index, event)),
                        second.map(|(_, _, index, event)| (index, event)),
                        window,
                    ),
                ));
            }
        }
    }
}
