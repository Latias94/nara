use std::collections::BTreeMap;
use std::process::ExitStatus;

use nara_core::EntityUuid;
use nara_reflect::{ComponentFieldPathSegment, ComponentTypeId, ComponentValue};

use super::{
    BatchCaptureError, BatchCapturePolicy, BatchCaptureReport, CaptureComparison, CaptureError,
    DetachedLiveField, DetachedLiveReason, LIVE_SAMPLE_CACHE_CAPACITY, LIVE_SAMPLE_CACHE_MAX_BYTES,
    LiveFieldAddress, LiveFieldDiff3Way, LiveFieldSample, LiveSampleCache, PendingLiveChange,
    PlayBaselineSnapshot, PostPlayReview, capture::validate_batch_addresses, writes::CausalOrder,
};
use crate::EditorSession;
use crate::play::{PlayModeSession, Snapshot};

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
        let order = CausalOrder::observation(sample.stamp, 0);
        self.record_ordered(sample, order);
    }

    pub(super) fn record_ordered(&mut self, sample: LiveFieldSample, order: CausalOrder) {
        if self
            .invalidations
            .iter()
            .any(|(field, previous)| previous.newer_than(order) && field.intersects(&sample.field))
        {
            return;
        }
        let bytes = sample_bytes(&sample);
        if bytes > LIVE_SAMPLE_CACHE_MAX_BYTES {
            return;
        }
        // Never mix a record and one of its leaves in the same Keep batch.
        // A delayed enclosing read cannot displace a newer concrete observation.
        if self.samples.iter().any(|(seen, _, previous)| {
            previous.newer_than(order) && fields_intersect(&seen.field, &sample.field)
        }) {
            return;
        }
        self.samples.retain(|(seen, bytes, _)| {
            if fields_intersect(&seen.field, &sample.field) {
                self.total_bytes -= *bytes;
                return false;
            }
            true
        });
        while self.samples.len() >= LIVE_SAMPLE_CACHE_CAPACITY
            || self.total_bytes.saturating_add(bytes) > LIVE_SAMPLE_CACHE_MAX_BYTES
        {
            let Some((_, evicted_bytes, _)) = self.samples.pop_front() else {
                break;
            };
            self.total_bytes = self.total_bytes.saturating_sub(evicted_bytes);
        }
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.samples.push_back((sample, bytes, order));
    }

    pub(super) fn invalidate(&mut self, field: &LiveFieldAddress, order: CausalOrder) {
        self.invalidate_scope(super::writes::WriteScope::Field(field.clone()), order);
    }

    pub(super) fn invalidate_scope(
        &mut self,
        scope: super::writes::WriteScope,
        order: CausalOrder,
    ) {
        let mut preserved = None;
        self.samples.retain(|(seen, bytes, previous)| {
            let keep = previous.newer_than(order) || !scope.intersects(&seen.field);
            if !keep
                && matches!(scope, super::writes::WriteScope::Xy(_))
                && seen.field.path.top_level_field() == Some("translation")
            {
                preserved = seen
                    .leaf(nara_reflect::ComponentFieldPath::from_fields([
                        "translation",
                        "z",
                    ]))
                    .map(|z| (z, *previous));
            }
            if !keep {
                self.total_bytes = self.total_bytes.saturating_sub(*bytes);
            }
            keep
        });
        if let Some((z, previous)) = preserved {
            self.record_ordered(z, previous);
        }
        if let Some(index) = self
            .invalidations
            .iter()
            .position(|(seen, _)| *seen == scope)
        {
            if self.invalidations[index].1.newer_than(order) {
                return;
            }
            self.invalidations.remove(index);
        } else if self.invalidations.len() == super::writes::MAX_WRITE_RECORDS {
            self.invalidations.pop_front();
        }
        self.invalidations.push_back((scope, order));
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

    /// Samples in observation order. Equal receipt stamps use submission and batch order.
    /// At capacity, the least recently updated field is evicted.
    pub fn latest_samples(&self) -> impl ExactSizeIterator<Item = &LiveFieldSample> {
        self.samples.samples.iter().map(|(sample, _, _)| sample)
    }

    /// Recomputes pending changes against current authoring, including detached sample diagnostics.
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

    pub fn keep_all(
        &self,
        authoring: &mut EditorSession,
        policy: BatchCapturePolicy,
    ) -> Result<BatchCaptureReport, BatchCaptureError> {
        self.baseline
            .capture_matching(authoring, self.latest_samples(), policy, true)
    }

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
        let order = CausalOrder::observation(sample.stamp, self.writes.next_sequence());
        self.samples.record_ordered(sample.clone(), order);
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
            snapshot.record_sample(sample)?;
        }
        Ok(())
    }
}
