use super::{
    FixedInputReplay, Mode, RecordedTick, ReplayCausalEvent, ReplayEmptyFrame, ReplayError,
    ReplayLog, ReplayMetadata, ReplayQuantity, ReplayTolerancePolicy, ReplayVerification,
    ReplayVerificationTier, comparison::compare_quantity,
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
    FrameGrouping {
        expected_continuation: bool,
        actual_continuation: bool,
    },
    EmptyFrames {
        index: usize,
        expected_count: usize,
        actual_count: usize,
        expected: Option<ReplayEmptyFrame>,
        actual: Option<ReplayEmptyFrame>,
    },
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

/// Formats a replay digest using the report's lowercase hexadecimal representation.
pub fn digest_hex(digest: [u8; 32]) -> String {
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

    pub(super) fn new(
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
