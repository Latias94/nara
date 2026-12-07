use std::collections::BTreeMap;

use super::{
    FixedInputReplay, Mode, RecordedTick, ReplayCausalEvent, ReplayError, ReplayLog,
    ReplayMetadata, ReplayQuantity, ReplayTolerancePolicy, ReplayVerification,
    ReplayVerificationTier,
};

pub const REPLAY_REPORT_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "snake_case")
)]
pub enum ReplayVerificationStatus {
    Matched,
    Diverged,
    TimeMismatch,
    LengthMismatch,
    Exhausted,
    InvalidLog,
    InvalidSample,
    Incomplete,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "snake_case")
)]
pub enum ReplayDivergenceKind {
    Digest,
    CausalEvent,
    Quantity,
    MissingSample,
    InsufficientObservation,
    Input,
    Tick,
    Delta,
    Length,
    Exhausted,
    InvalidLog,
    InvalidSample,
    Incomplete,
}

impl ReplayDivergenceKind {
    #[must_use]
    pub const fn status(self) -> ReplayVerificationStatus {
        match self {
            Self::Digest
            | Self::CausalEvent
            | Self::Quantity
            | Self::MissingSample
            | Self::InsufficientObservation
            | Self::Input => ReplayVerificationStatus::Diverged,
            Self::Tick | Self::Delta => ReplayVerificationStatus::TimeMismatch,
            Self::Length => ReplayVerificationStatus::LengthMismatch,
            Self::Exhausted => ReplayVerificationStatus::Exhausted,
            Self::InvalidLog => ReplayVerificationStatus::InvalidLog,
            Self::InvalidSample => ReplayVerificationStatus::InvalidSample,
            Self::Incomplete => ReplayVerificationStatus::Incomplete,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ReplayDivergence {
    pub kind: ReplayDivergenceKind,
    pub tick: Option<u64>,
    pub expected_tick: Option<u64>,
    pub actual_tick: Option<u64>,
    pub expected_digest: Option<String>,
    pub actual_digest: Option<String>,
    pub expected_delta_ns: Option<u128>,
    pub actual_delta_ns: Option<u128>,
    #[cfg_attr(feature = "serde", serde(skip_serializing_if = "Option::is_none"))]
    pub detail: Option<ReplayDivergenceDetail>,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(tag = "type", rename_all = "snake_case")
)]
pub enum ReplayDivergenceDetail {
    CausalEvent {
        expected_index: Option<u32>,
        actual_index: Option<u32>,
        expected: Option<ReplayCausalEvent>,
        actual: Option<ReplayCausalEvent>,
        tick_window: u32,
    },
    Quantity {
        name: String,
        reason: ReplayQuantityMismatch,
        expected: Option<ReplayQuantity>,
        actual: Option<ReplayQuantity>,
        tolerance: Option<f64>,
        component: Option<u8>,
        absolute_error: Option<f64>,
    },
    MissingSample {
        expected_present: bool,
        actual_present: bool,
    },
    RequiredQuantity {
        #[cfg_attr(
            feature = "serde",
            serde(deserialize_with = "super::sample::deserialize_label")
        )]
        name: String,
        unit: Option<String>,
    },
    InvalidSample {
        reason: String,
    },
}

impl ReplayDivergenceDetail {
    /// Checks a probe's quantity claim against the same rules used to compare replay logs.
    #[must_use]
    pub fn matches_quantity_difference(&self, policy: &ReplayTolerancePolicy) -> bool {
        let Self::Quantity {
            name,
            expected,
            actual,
            ..
        } = self
        else {
            return false;
        };
        if expected.is_none() && actual.is_none()
            || expected
                .iter()
                .chain(actual)
                .any(|quantity| quantity.name != *name || quantity.validate().is_err())
        {
            return false;
        }
        compare_quantity(name, expected.as_ref(), actual.as_ref(), policy).as_ref() == Some(self)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "snake_case")
)]
pub enum ReplayQuantityMismatch {
    Missing,
    Unit,
    Shape,
    MissingTolerance,
    ToleranceExceeded,
}

impl ReplayDivergence {
    pub(super) fn at(
        kind: ReplayDivergenceKind,
        expected: Option<&RecordedTick>,
        actual: Option<&RecordedTick>,
    ) -> Self {
        Self {
            kind,
            tick: expected.or(actual).map(|entry| entry.tick),
            expected_tick: expected.map(|entry| entry.tick),
            actual_tick: actual.map(|entry| entry.tick),
            expected_digest: expected.map(|entry| digest_hex(entry.digest)),
            actual_digest: actual.map(|entry| digest_hex(entry.digest)),
            expected_delta_ns: expected.map(|entry| entry.delta.as_nanos()),
            actual_delta_ns: actual.map(|entry| entry.delta.as_nanos()),
            detail: None,
        }
    }
}

fn digest_hex(digest: [u8; 32]) -> String {
    blake3::Hash::from_bytes(digest).to_hex().to_string()
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ReplayVerificationReport {
    pub schema_version: u32,
    pub tier: ReplayVerificationTier,
    pub status: ReplayVerificationStatus,
    pub verified_ticks: usize,
    pub expected_tick_count: usize,
    pub actual_tick_count: usize,
    pub divergence: Option<ReplayDivergence>,
    pub expected_metadata: ReplayMetadata,
    pub actual_metadata: ReplayMetadata,
    pub metadata_mismatches: Vec<String>,
}

impl ReplayMetadata {
    /// Names of provenance fields with different values, including missing values.
    #[must_use]
    pub fn mismatches(&self, actual: &Self) -> Vec<String> {
        [
            ("seed", self.seed != actual.seed),
            (
                "scene_fingerprint",
                self.scene_fingerprint != actual.scene_fingerprint,
            ),
            (
                "cook_fingerprint",
                self.cook_fingerprint != actual.cook_fingerprint,
            ),
            (
                "physics_engine",
                self.physics_engine != actual.physics_engine,
            ),
            (
                "physics_version",
                self.physics_version != actual.physics_version,
            ),
            (
                "physics_features",
                self.physics_features != actual.physics_features,
            ),
            ("physics_math", self.physics_math != actual.physics_math),
            (
                "physics_solver_lanes",
                self.physics_solver_lanes != actual.physics_solver_lanes,
            ),
            ("target_triple", self.target_triple != actual.target_triple),
            ("build_profile", self.build_profile != actual.build_profile),
            (
                "asset_fingerprints",
                self.asset_fingerprints != actual.asset_fingerprints,
            ),
        ]
        .into_iter()
        .filter(|&(_, differs)| differs)
        .map(|(field, _)| field.to_owned())
        .collect()
    }
}

impl ReplayVerificationReport {
    /// Reports a rejected baseline before any actual replay was attempted.
    #[must_use]
    pub fn invalid_expected(expected: &ReplayLog, tier: ReplayVerificationTier) -> Self {
        let mut difference = ReplayDivergence::at(ReplayDivergenceKind::InvalidLog, None, None);
        difference.tick = expected.validate_ticks().err().flatten();
        let mut report = Self::new(
            tier,
            expected,
            ReplayMetadata::default(),
            0,
            0,
            Some(difference),
        );
        report.metadata_mismatches.clear();
        report
    }

    fn new(
        tier: ReplayVerificationTier,
        expected: &ReplayLog,
        actual_metadata: ReplayMetadata,
        verified_ticks: usize,
        actual_tick_count: usize,
        divergence: Option<ReplayDivergence>,
    ) -> Self {
        Self {
            schema_version: REPLAY_REPORT_SCHEMA_VERSION,
            tier,
            status: divergence
                .as_ref()
                .map_or(ReplayVerificationStatus::Matched, |entry| {
                    entry.kind.status()
                }),
            verified_ticks,
            expected_tick_count: expected.ticks.len(),
            actual_tick_count,
            divergence,
            metadata_mismatches: expected.metadata.mismatches(&actual_metadata),
            expected_metadata: expected.metadata.clone(),
            actual_metadata,
        }
    }

    pub(super) fn stopped(
        expected: &ReplayLog,
        completed: &ReplayLog,
        verification: &ReplayVerification,
        error: ReplayError,
    ) -> Option<Self> {
        let steps = completed.ticks.len();
        let divergence = step_failure(expected.ticks.get(steps), error)?;
        if steps > 0 {
            let prefix = expected.compare_with(completed, verification);
            if prefix.status != ReplayVerificationStatus::LengthMismatch {
                return Some(prefix);
            }
        }
        Some(Self::new(
            verification.tier(),
            expected,
            completed.metadata.clone(),
            steps,
            steps + 1,
            Some(divergence),
        ))
    }
}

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
    let kind = if expected.tick != actual.tick {
        ReplayDivergenceKind::Tick
    } else if expected.delta != actual.delta {
        ReplayDivergenceKind::Delta
    } else {
        return None;
    };
    Some(ReplayDivergence::at(kind, Some(expected), Some(actual)))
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

fn compare_quantity(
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

impl FixedInputReplay {
    /// Reports the verified prefix and first failure of the current playback session.
    /// Returns `None` outside playback or when the supplied provenance exceeds its limits.
    #[must_use]
    pub fn verification_report(
        &self,
        actual_metadata: ReplayMetadata,
    ) -> Option<ReplayVerificationReport> {
        actual_metadata.validate().ok()?;
        let Mode::Playing { log, cursor, .. } = &self.mode else {
            return None;
        };
        let expected = log.ticks.get(*cursor);
        let mut actual_count = *cursor;
        let divergence = match self.error {
            Some(ReplayError::Diverged { tick, actual, .. }) => {
                actual_count += 1;
                let mut difference =
                    ReplayDivergence::at(ReplayDivergenceKind::Digest, expected, None);
                difference.actual_tick = Some(tick);
                difference.actual_digest = Some(digest_hex(actual));
                difference.actual_delta_ns = difference.expected_delta_ns;
                Some(difference)
            }
            Some(ReplayError::CausalMismatch { .. }) => {
                actual_count += 1;
                self.causal_divergence.as_deref().cloned()
            }
            Some(
                error @ (ReplayError::TimeMismatch { .. } | ReplayError::InvalidSample { .. }),
            ) => {
                actual_count += 1;
                step_failure(expected, error)
            }
            Some(ReplayError::Exhausted { tick }) => {
                actual_count += 1;
                let mut difference =
                    ReplayDivergence::at(ReplayDivergenceKind::Exhausted, None, None);
                difference.tick = Some(tick);
                difference.actual_tick = Some(tick);
                Some(difference)
            }
            _ => expected.map(|entry| {
                ReplayDivergence::at(ReplayDivergenceKind::Incomplete, Some(entry), None)
            }),
        };
        Some(ReplayVerificationReport::new(
            ReplayVerificationTier::BitExact,
            log,
            actual_metadata,
            *cursor,
            actual_count,
            divergence,
        ))
    }
}

fn step_failure(expected: Option<&RecordedTick>, error: ReplayError) -> Option<ReplayDivergence> {
    let (kind, tick, delta, detail) = match error {
        ReplayError::TimeMismatch {
            expected,
            tick,
            delta,
            ..
        } => {
            let kind = if tick == expected {
                ReplayDivergenceKind::Delta
            } else {
                ReplayDivergenceKind::Tick
            };
            (kind, tick, Some(delta.as_nanos()), None)
        }
        ReplayError::InvalidSample { tick, source } => (
            ReplayDivergenceKind::InvalidSample,
            tick,
            expected.map(|entry| entry.delta.as_nanos()),
            Some(ReplayDivergenceDetail::InvalidSample {
                reason: source.to_string(),
            }),
        ),
        _ => return None,
    };
    let mut difference = ReplayDivergence::at(kind, expected, None);
    difference.actual_tick = Some(tick);
    difference.actual_delta_ns = delta;
    difference.detail = detail;
    Some(difference)
}
