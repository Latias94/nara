use super::{FixedInputReplay, Mode, RecordedTick, ReplayError, ReplayLog, ReplayMetadata};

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
    Tick,
    Delta,
    Length,
    Exhausted,
    InvalidLog,
    Incomplete,
}

impl ReplayDivergenceKind {
    #[must_use]
    pub const fn status(self) -> ReplayVerificationStatus {
        match self {
            Self::Digest => ReplayVerificationStatus::Diverged,
            Self::Tick | Self::Delta => ReplayVerificationStatus::TimeMismatch,
            Self::Length => ReplayVerificationStatus::LengthMismatch,
            Self::Exhausted => ReplayVerificationStatus::Exhausted,
            Self::InvalidLog => ReplayVerificationStatus::InvalidLog,
            Self::Incomplete => ReplayVerificationStatus::Incomplete,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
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
}

impl ReplayDivergence {
    fn at(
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
        }
    }
}

fn digest_hex(digest: [u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(64);
    for byte in digest {
        encoded.push(char::from(HEX[usize::from(byte >> 4)]));
        encoded.push(char::from(HEX[usize::from(byte & 15)]));
    }
    encoded
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ReplayVerificationReport {
    pub schema_version: u32,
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
    pub fn invalid_expected(expected: &ReplayLog) -> Self {
        let mut difference = ReplayDivergence::at(ReplayDivergenceKind::InvalidLog, None, None);
        difference.tick = expected.validate_ticks().err().flatten();
        let mut report = Self::new(expected, ReplayMetadata::default(), 0, 0, Some(difference));
        report.metadata_mismatches.clear();
        report
    }

    fn new(
        expected: &ReplayLog,
        actual_metadata: ReplayMetadata,
        verified_ticks: usize,
        actual_tick_count: usize,
        divergence: Option<ReplayDivergence>,
    ) -> Self {
        Self {
            schema_version: REPLAY_REPORT_SCHEMA_VERSION,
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
}

impl ReplayLog {
    /// Compares contiguous logs by tick, delta and simulation digest. Provenance differences
    /// are reported independently of whether the simulation matched.
    #[must_use]
    pub fn compare(&self, actual: &Self) -> ReplayVerificationReport {
        let report = |verified_ticks, divergence| {
            ReplayVerificationReport::new(
                self,
                actual.metadata.clone(),
                verified_ticks,
                actual.ticks.len(),
                divergence,
            )
        };
        let expected_valid = self.validate_ticks();
        let actual_valid = actual.validate_ticks();
        if let Err(tick) = expected_valid.and(actual_valid) {
            let mut difference = ReplayDivergence::at(ReplayDivergenceKind::InvalidLog, None, None);
            difference.tick = tick;
            return report(0, Some(difference));
        }
        for (index, (expected, observed)) in self.ticks.iter().zip(&actual.ticks).enumerate() {
            let kind = if expected.tick != observed.tick {
                ReplayDivergenceKind::Tick
            } else if expected.delta != observed.delta {
                ReplayDivergenceKind::Delta
            } else if expected.digest != observed.digest {
                ReplayDivergenceKind::Digest
            } else {
                continue;
            };
            return report(
                index,
                Some(ReplayDivergence::at(kind, Some(expected), Some(observed))),
            );
        }
        let verified = self.ticks.len().min(actual.ticks.len());
        let divergence = (self.ticks.len() != actual.ticks.len()).then(|| {
            ReplayDivergence::at(
                ReplayDivergenceKind::Length,
                self.ticks.get(verified),
                actual.ticks.get(verified),
            )
        });
        report(verified, divergence)
    }
}

impl FixedInputReplay {
    /// Reports the verified prefix and first failure of the current playback session.
    #[must_use]
    pub fn verification_report(
        &self,
        actual_metadata: ReplayMetadata,
    ) -> Option<ReplayVerificationReport> {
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
            Some(ReplayError::TimeMismatch {
                expected: expected_tick,
                tick,
                delta,
                ..
            }) => {
                actual_count += 1;
                let kind = if tick == expected_tick {
                    ReplayDivergenceKind::Delta
                } else {
                    ReplayDivergenceKind::Tick
                };
                let mut difference = ReplayDivergence::at(kind, expected, None);
                difference.actual_tick = Some(tick);
                difference.actual_delta_ns = Some(delta.as_nanos());
                Some(difference)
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
            log,
            actual_metadata,
            *cursor,
            actual_count,
            divergence,
        ))
    }
}
