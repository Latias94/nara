#[cfg(feature = "authoring")]
use std::collections::BTreeMap;
use std::process::ExitStatus;

#[cfg(feature = "authoring")]
use nara_core::EntityUuid;
#[cfg(feature = "authoring")]
use nara_editor_core::EditorSession;
#[cfg(feature = "authoring")]
use nara_reflect::ComponentTypeId;
use nara_reflect::{ComponentFieldPathSegment, ComponentValue};

#[cfg(feature = "authoring")]
use super::{
    BatchCaptureError, BatchCapturePolicy, BatchCaptureReport, CaptureComparison,
    DetachedLiveField, DetachedLiveReason, LiveFieldDiff3Way, PendingLiveChange,
    capture::validate_batch_addresses,
};
use super::{
    CaptureError, LIVE_SAMPLE_CACHE_CAPACITY, LIVE_SAMPLE_CACHE_MAX_BYTES, LiveFieldAddress,
    LiveFieldSample, LiveSampleCache, LiveSampleStamp, PlayBaselineSnapshot, PostPlayReview,
};
use crate::play::{PlayModeSession, Snapshot};

#[cfg(feature = "authoring")]
impl DetachedLiveReason {
    pub(super) fn from_error(error: &CaptureError) -> Option<Self> {
        match error {
            CaptureError::StaleSchema => Some(Self::StaleSchema),
            CaptureError::UnresolvedPrefab => Some(Self::UnresolvedPrefab),
            CaptureError::ProvenanceMismatch => Some(Self::ProvenanceMismatch),
            CaptureError::MissingBaselineField => Some(Self::MissingBaselineField),
            CaptureError::MissingAuthoringField => Some(Self::MissingAuthoringField),
            _ => None,
        }
    }
}

impl LiveFieldSample {
    /// Estimated retained bytes, using the same accounting as the Play sample cache.
    pub fn estimated_bytes(&self) -> usize {
        sample_bytes(self)
    }
}

pub(super) fn sample_bytes(sample: &LiveFieldSample) -> usize {
    let mut total = std::mem::size_of::<LiveFieldSample>()
        .saturating_add(sample.field.component.as_str().len());
    for segment in sample.field.path.segments() {
        total = total.saturating_add(std::mem::size_of::<ComponentFieldPathSegment>());
        if let ComponentFieldPathSegment::Field(name) | ComponentFieldPathSegment::Variant(name) =
            segment
        {
            total = total.saturating_add(name.capacity());
        }
    }
    let mut stack = vec![&sample.value];
    if let Some(translation) = &sample.translation {
        total = total.saturating_add(std::mem::size_of::<super::TranslationSample>());
        stack.push(&translation.raw_value);
    }
    while let Some(value) = stack.pop() {
        match value {
            ComponentValue::Null
            | ComponentValue::Bool(_)
            | ComponentValue::I64(_)
            | ComponentValue::U64(_)
            | ComponentValue::F64(_)
            | ComponentValue::AssetReference(_)
            | ComponentValue::EntityReference(_) => {}
            ComponentValue::String(text) => total = total.saturating_add(text.capacity()),
            ComponentValue::List(items) => {
                total = total.saturating_add(
                    items
                        .capacity()
                        .saturating_mul(std::mem::size_of::<ComponentValue>()),
                );
                stack.extend(items.iter());
            }
            ComponentValue::Map(entries) => {
                total = total.saturating_add(
                    entries
                        .len()
                        .saturating_mul(std::mem::size_of::<(String, ComponentValue)>()),
                );
                for (key, child) in entries {
                    total = total.saturating_add(key.capacity());
                    stack.push(child);
                }
            }
            ComponentValue::PackedU16(items) => {
                total = total.saturating_add(items.capacity().saturating_mul(2));
            }
            ComponentValue::PackedU32(items) => {
                total = total.saturating_add(items.capacity().saturating_mul(4));
            }
            ComponentValue::PackedI32(items) => {
                total = total.saturating_add(items.capacity().saturating_mul(4));
            }
            ComponentValue::PackedF32(items) => {
                total = total.saturating_add(items.capacity().saturating_mul(4));
            }
            ComponentValue::Bytes(bytes) => total = total.saturating_add(bytes.capacity()),
        }
    }
    total
}

impl LiveSampleCache {
    pub(super) fn record(&mut self, sample: LiveFieldSample) {
        if self
            .invalidations
            .iter()
            .any(|(field, stamp)| *stamp > sample.stamp && field.intersects(&sample.field))
        {
            return;
        }
        let bytes = sample_bytes(&sample);
        if bytes > LIVE_SAMPLE_CACHE_MAX_BYTES {
            return;
        }
        // Never mix a record and one of its leaves in the same Keep batch.
        // A delayed enclosing read cannot displace a newer concrete observation.
        if self.samples.iter().any(|(seen, _)| {
            seen.stamp > sample.stamp && fields_intersect(&seen.field, &sample.field)
        }) {
            return;
        }
        self.samples.retain(|(seen, bytes)| {
            if fields_intersect(&seen.field, &sample.field) {
                self.total_bytes -= *bytes;
                return false;
            }
            true
        });
        while self.samples.len() >= LIVE_SAMPLE_CACHE_CAPACITY
            || self.total_bytes.saturating_add(bytes) > LIVE_SAMPLE_CACHE_MAX_BYTES
        {
            let Some((_, evicted_bytes)) = self.samples.pop_front() else {
                break;
            };
            self.total_bytes = self.total_bytes.saturating_sub(evicted_bytes);
        }
        // At the same runtime stamp, the last observation wins.
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.samples.push_back((sample, bytes));
    }

    pub(super) fn invalidate(&mut self, field: &LiveFieldAddress, stamp: LiveSampleStamp) {
        self.invalidate_scope(super::writes::WriteScope::Field(field.clone()), stamp);
    }

    pub(super) fn invalidate_scope(
        &mut self,
        scope: super::writes::WriteScope,
        stamp: LiveSampleStamp,
    ) {
        let mut preserved = None;
        self.samples.retain(|(seen, bytes)| {
            let keep = seen.stamp > stamp || !scope.intersects(&seen.field);
            if !keep
                && matches!(scope, super::writes::WriteScope::Xy(_))
                && seen.field.path.top_level_field() == Some("translation")
            {
                preserved = seen.leaf(nara_reflect::ComponentFieldPath::from_fields([
                    "translation",
                    "z",
                ]));
            }
            if !keep {
                self.total_bytes = self.total_bytes.saturating_sub(*bytes);
            }
            keep
        });
        if let Some(z) = preserved
            && !self
                .samples
                .iter()
                .any(|(sample, _)| sample.field == z.field && sample.stamp >= z.stamp)
        {
            self.record(z);
        }
        if let Some(index) = self
            .invalidations
            .iter()
            .position(|(seen, _)| *seen == scope)
        {
            if self.invalidations[index].1 > stamp {
                return;
            }
            self.invalidations.remove(index);
        } else if self.invalidations.len() == super::writes::MAX_WRITE_RECORDS {
            self.invalidations.pop_front();
        }
        self.invalidations.push_back((scope, stamp));
    }
}

pub(super) fn fields_intersect(left: &LiveFieldAddress, right: &LiveFieldAddress) -> bool {
    left.target == right.target
        && left.component == right.component
        && (left.path.segments().starts_with(right.path.segments())
            || right.path.segments().starts_with(left.path.segments()))
}

impl PostPlayReview {
    /// Constructs a review from data already collected by a caller.
    pub fn new(
        baseline: PlayBaselineSnapshot,
        exit_status: Option<ExitStatus>,
        ended_unexpectedly: bool,
        samples: impl IntoIterator<Item = LiveFieldSample>,
    ) -> Result<Self, CaptureError> {
        let mut review = Self {
            baseline,
            exit_status,
            ended_unexpectedly,
            samples: LiveSampleCache::default(),
        };
        for sample in samples {
            review.baseline.check_sample_epoch(&sample)?;
            review.samples.record(sample);
        }
        Ok(review)
    }

    pub(in crate::play) fn from_snapshot(
        snapshot: Snapshot,
        exit_status: ExitStatus,
        ended_unexpectedly: bool,
    ) -> Self {
        Self {
            baseline: snapshot.baseline,
            exit_status: Some(exit_status),
            ended_unexpectedly,
            samples: snapshot.samples,
        }
    }

    /// Samples in observation order. Older stamps are ignored and equal stamps use last arrival.
    /// At capacity, the least recently updated field is evicted.
    pub fn latest_samples(&self) -> impl ExactSizeIterator<Item = &LiveFieldSample> {
        self.samples.samples.iter().map(|(sample, _)| sample)
    }

    /// Recomputes pending changes against current authoring, including detached sample diagnostics.
    #[cfg(feature = "authoring")]
    pub fn pending_changes(
        &self,
        authoring: &EditorSession,
    ) -> Result<Vec<PendingLiveChange>, CaptureError> {
        let mut comparison = CaptureComparison::new(&self.baseline, authoring)?;
        let mut pending = Vec::new();
        for sample in self.latest_samples() {
            match comparison.values(sample) {
                Ok((baseline, authoring)) => {
                    let diff = LiveFieldDiff3Way::compare(&baseline, sample, &authoring);
                    if matches!(
                        diff,
                        LiveFieldDiff3Way::LiveOnlyChanged | LiveFieldDiff3Way::ConflictBothChanged
                    ) {
                        pending.push(PendingLiveChange::Changed {
                            sample: sample.clone(),
                            diff,
                            baseline,
                            authoring,
                        });
                    }
                }
                Err(error) => {
                    let reason = DetachedLiveReason::from_error(&error).ok_or(error)?;
                    pending.push(PendingLiveChange::Detached(DetachedLiveField {
                        field: sample.field.clone(),
                        reason,
                    }));
                }
            }
        }
        Ok(pending)
    }

    #[cfg(feature = "authoring")]
    pub fn keep_all(
        &self,
        authoring: &mut EditorSession,
        policy: BatchCapturePolicy,
    ) -> Result<BatchCaptureReport, BatchCaptureError> {
        self.baseline
            .capture_matching(authoring, self.latest_samples(), policy, true)
    }

    #[cfg(feature = "authoring")]
    pub fn keep_entity(
        &self,
        authoring: &mut EditorSession,
        entity: EntityUuid,
        policy: BatchCapturePolicy,
    ) -> Result<BatchCaptureReport, BatchCaptureError> {
        let samples = self
            .latest_samples()
            .filter(|sample| sample.field.target.entity == entity);
        self.baseline
            .capture_matching(authoring, samples, policy, true)
    }

    #[cfg(feature = "authoring")]
    pub fn keep_component(
        &self,
        authoring: &mut EditorSession,
        entity: EntityUuid,
        component: &ComponentTypeId,
        policy: BatchCapturePolicy,
    ) -> Result<BatchCaptureReport, BatchCaptureError> {
        let samples = self.latest_samples().filter(|sample| {
            sample.field.target.entity == entity && &sample.field.component == component
        });
        self.baseline
            .capture_matching(authoring, samples, policy, true)
    }

    #[cfg(feature = "authoring")]
    pub fn keep_fields(
        &self,
        authoring: &mut EditorSession,
        fields: &[LiveFieldAddress],
        policy: BatchCapturePolicy,
    ) -> Result<BatchCaptureReport, BatchCaptureError> {
        validate_batch_addresses(fields)?;
        let retained: BTreeMap<_, _> = self
            .latest_samples()
            .map(|sample| (&sample.field, sample))
            .collect();
        let samples = fields
            .iter()
            .enumerate()
            .map(|(index, field)| {
                retained
                    .get(field)
                    .copied()
                    .ok_or_else(|| BatchCaptureError::MissingSample {
                        index,
                        field: field.clone(),
                    })
            })
            .collect::<Result<Vec<_>, _>>()?;
        self.baseline
            .capture_matching(authoring, samples, policy, true)
    }
}

impl Snapshot {
    pub(in crate::play) fn record_sample(
        &mut self,
        sample: &LiveFieldSample,
    ) -> Result<(), CaptureError> {
        self.baseline.check_sample_epoch(sample)?;
        self.samples.record(sample.clone());
        Ok(())
    }
}

impl PlayModeSession {
    pub fn play_baseline(&self) -> Option<&PlayBaselineSnapshot> {
        self.snapshot
            .as_ref()
            .map(|snapshot| &snapshot.baseline)
            .or_else(|| {
                self.post_play_review
                    .as_ref()
                    .map(|review| &review.baseline)
            })
    }

    /// Records an observed field from the bound session for later review.
    pub fn record_live_sample(&mut self, sample: &LiveFieldSample) -> Result<(), CaptureError> {
        self.snapshot
            .as_mut()
            .ok_or(CaptureError::LiveSamplesUnavailable)?
            .record_sample(sample)
    }

    /// Records a group of fields after checking every sample belongs to the bound session.
    pub fn record_live_samples(&mut self, samples: &[LiveFieldSample]) -> Result<(), CaptureError> {
        let snapshot = self
            .snapshot
            .as_mut()
            .ok_or(CaptureError::LiveSamplesUnavailable)?;
        for sample in samples {
            snapshot.baseline.check_sample_epoch(sample)?;
        }
        for sample in samples {
            snapshot.samples.record(sample.clone());
        }
        Ok(())
    }
}
