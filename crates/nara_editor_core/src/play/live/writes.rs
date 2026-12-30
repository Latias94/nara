use std::{collections::BTreeSet, sync::Arc};

use nara_reflect::Schema;
use nara_scene::spatial::Transform;

use super::{protocol::valid_receipt, *};

const MAX_PENDING_WRITES: usize = 256;

// Each effect in a JSON request includes at least one 36-byte entity UUID per target.
pub(super) const MAX_WRITE_RECORDS: usize = super::protocol::MAX_REQUEST_BYTES / 36;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum WriteScope {
    Field(LiveFieldAddress),
    Xy(LiveEntityAddress),
}
impl WriteScope {
    pub(super) fn target(&self) -> LiveEntityAddress {
        match self {
            Self::Field(field) => field.target,
            Self::Xy(target) => *target,
        }
    }

    // Only aggregates whose complete set of leaves is known may be cleared
    // by a union of successful writes.
    fn axes(&self) -> Option<&'static [&'static str]> {
        use nara_reflect::ComponentFieldPathSegment::Field;
        match self {
            Self::Xy(_) => Some(&["x", "y"]),
            Self::Field(field)
                if field.component.as_str() == Transform::COMPONENT_ID
                    && matches!(field.path.segments(), [Field(name)] if name == "translation") =>
            {
                Some(&["x", "y", "z"])
            }
            _ => None,
        }
    }

    fn xy_member(target: LiveEntityAddress, field: &LiveFieldAddress) -> bool {
        use nara_reflect::ComponentFieldPathSegment::Field;
        field.target == target
            && field.component.as_str() == Transform::COMPONENT_ID
            && matches!(field.path.segments(),[Field(name),Field(axis)] if name=="translation" && matches!(axis.as_str(),"x"|"y"))
    }

    fn xy_parent(target: LiveEntityAddress, field: &LiveFieldAddress) -> bool {
        field.target == target
            && field.component.as_str() == Transform::COMPONENT_ID
            && (field.path.is_empty()
                || (field.is_translation() && field.path.segments().len() == 1))
    }

    fn covers(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Field(a), Self::Field(b)) => covers(a, b),
            (Self::Xy(a), Self::Xy(b)) => a == b,
            (Self::Xy(a), Self::Field(b)) => Self::xy_member(*a, b),
            (Self::Field(a), Self::Xy(b)) => Self::xy_parent(*b, a),
        }
    }
    pub(super) fn intersects(&self, field: &LiveFieldAddress) -> bool {
        match self {
            Self::Field(address) => super::review::fields_intersect(address, field),
            Self::Xy(target) => Self::xy_member(*target, field) || Self::xy_parent(*target, field),
        }
    }
}

/// Runtime chronology wins. A bridge rejection has no runtime observation,
/// so only original submission order can relate it to an overlapping write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CausalOrder {
    stamp: Option<LiveSampleStamp>,
    submission: u64,
    index: u32,
}

impl CausalOrder {
    pub(super) fn observation(stamp: LiveSampleStamp, submission: u64) -> Self {
        Self {
            stamp: Some(stamp),
            submission,
            index: 0,
        }
    }

    pub(super) fn newer_than(self, other: Self) -> bool {
        if let (Some(a), Some(b)) = (self.stamp, other.stamp)
            && a != b
        {
            return a > b;
        }
        (self.submission, self.index) > (other.submission, other.index)
    }
}

struct PendingBatch {
    effects: Arc<[WriteEffect]>,
    submission: u64,
}

// Keep all overlapping scopes together. Dropping a partial bucket could
// resurrect an older rejection after losing the success that masked it.
#[derive(Debug)]
pub(super) struct ScopeHistory<T> {
    records: BTreeMap<LiveEntityAddress, Vec<T>>,
    count: usize,
}

impl<T> Default for ScopeHistory<T> {
    fn default() -> Self {
        Self {
            records: BTreeMap::new(),
            count: 0,
        }
    }
}

impl<T> ScopeHistory<T> {
    pub(super) fn for_target(&self, target: LiveEntityAddress) -> &[T] {
        self.records.get(&target).map_or(&[], Vec::as_slice)
    }

    pub(super) fn update(&mut self, target: LiveEntityAddress, edit: impl FnOnce(&mut Vec<T>)) {
        let bucket = self.records.entry(target).or_default();
        self.count -= bucket.len();
        edit(bucket);
        self.count += bucket.len();
        if bucket.is_empty() {
            self.records.remove(&target);
        }
    }

    fn compact(&mut self, pinned: &BTreeSet<LiveEntityAddress>, age: impl Fn(&T) -> Option<u64>) {
        if self.count <= MAX_WRITE_RECORDS {
            return;
        }
        // The budget applies to replaceable history. Failures and overlapping
        // pending writes own their evidence until superseded or reconciled.
        let mut candidates = Vec::new();
        for (&target, records) in &self.records {
            if pinned.contains(&target) {
                continue;
            }
            let newest = records
                .iter()
                .try_fold(0, |last: u64, entry| Some(last.max(age(entry)?)));
            if let Some(newest) = newest {
                candidates.push((newest, target));
            }
        }
        candidates.sort_unstable();
        for (_, target) in candidates {
            if self.count <= MAX_WRITE_RECORDS * 3 / 4 {
                break;
            }
            self.count -= self.records.remove(&target).expect("unique target").len();
        }
    }
}

struct Outcome {
    tentative: Option<OperationKey>,
    scope: WriteScope,
    order: CausalOrder,
    rejected: bool,
}

#[derive(Default)]
pub(in crate::play) struct PendingWrites {
    batches: BTreeMap<OperationKey, PendingBatch>,
    sequence: u64,
    // Runtime op IDs are monotonic only within a caller. Once reconciled,
    // replaying that receipt must never become a new observation.
    settled: BTreeMap<u64, u64>,
    // A bridge error has no receipt and does not advance the caller's runtime
    // watermark. Preserve the original order for resubmission of the same key.
    unrecorded: VecDeque<(OperationKey, u64)>,
    // Successes are retained even when there has never been a rejection.
    outcomes: ScopeHistory<Outcome>,
}

/// Receipt state is independent of the last sampled field value.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LiveWriteState {
    Pending,
    Rejected,
}

impl crate::play::PlayModeSession {
    pub fn live_write_state(&self, field: &LiveFieldAddress) -> Option<LiveWriteState> {
        let writes = &self.snapshot.as_ref()?.writes;
        if writes
            .batches
            .values()
            .any(|batch| batch.effects.iter().any(|effect| effect.affects(field)))
        {
            Some(LiveWriteState::Pending)
        } else if writes.rejected(field) {
            Some(LiveWriteState::Rejected)
        } else {
            None
        }
    }
}

impl PendingWrites {
    pub(super) fn check_capacity(&self, key: OperationKey) -> Result<(), LiveRequestError> {
        if self.batches.len() == MAX_PENDING_WRITES && !self.batches.contains_key(&key) {
            return Err(LiveRequestError::UnresolvedWriteLimit);
        }
        Ok(())
    }

    pub(super) fn remember(&mut self, batch: &ReliableWriteBatch) {
        let key = batch.key;
        if self.batches.contains_key(&key)
            || self
                .settled
                .get(&key.caller_id)
                .is_some_and(|&last| last >= key.op_id)
        {
            return;
        }
        let submission = self
            .unrecorded
            .iter()
            .position(|(prior, _)| *prior == key)
            .and_then(|index| self.unrecorded.remove(index))
            .map_or_else(|| self.next_sequence(), |(_, sequence)| sequence);
        self.batches.insert(
            key,
            PendingBatch {
                effects: batch.effects.clone(),
                submission,
            },
        );
    }

    pub(super) fn next_sequence(&mut self) -> u64 {
        self.sequence += 1;
        self.sequence
    }

    pub(super) fn discard(&mut self, key: OperationKey) {
        self.take_unrecorded(key);
    }

    fn take_unrecorded(&mut self, key: OperationKey) -> Option<PendingBatch> {
        let batch = self.batches.remove(&key)?;
        if self.unrecorded.len() == MAX_WRITE_RECORDS {
            self.unrecorded.pop_front();
        }
        self.unrecorded.push_back((key, batch.submission));
        Some(batch)
    }

    fn rejected(&self, field: &LiveFieldAddress) -> bool {
        let outcomes = self.outcomes.for_target(field.target);
        let field = WriteScope::Field(field.clone());
        // For an enclosing Inspector row, any unmasked descendant failure
        // matters. A successful leaf cannot clear its siblings.
        outcomes
            .iter()
            .filter(|entry| entry.rejected)
            .any(|failure| {
                let overlap = if failure.scope.covers(&field) {
                    &field
                } else if field.covers(&failure.scope) {
                    &failure.scope
                } else {
                    return false;
                };
                let cleared = |scope: &WriteScope| {
                    outcomes.iter().any(|success| {
                        !success.rejected
                            && success.scope.covers(scope)
                            && success.order.newer_than(failure.order)
                    })
                };
                match overlap.axes() {
                    Some(axes) => axes.iter().any(|axis| {
                        !cleared(&WriteScope::Field(LiveFieldAddress {
                            target: overlap.target(),
                            component: ComponentTypeId::new(Transform::COMPONENT_ID),
                            path: ComponentFieldPath::from_fields(["translation", axis]),
                        }))
                    }),
                    _ => !cleared(overlap),
                }
            })
    }

    fn record_outcome(
        &mut self,
        effect: &WriteEffect,
        rejected: bool,
        order: CausalOrder,
        tentative: Option<OperationKey>,
    ) {
        let mut update = |scope: WriteScope| {
            self.outcomes.update(scope.target(), |records| {
                // A revocable bridge failure only replaces its own attempt.
                // Runtime watermarks compare by stamp, then submission/index.
                if records.iter().any(|prior| {
                    prior.tentative.is_none()
                        && prior.scope.covers(&scope)
                        && !order.newer_than(prior.order)
                }) {
                    return;
                }
                records.retain(|prior| {
                    if let Some(key) = tentative {
                        return prior.tentative != Some(key) || prior.order.index != order.index;
                    }
                    !(scope.covers(&prior.scope) && order.newer_than(prior.order))
                });
                records.push(Outcome {
                    tentative,
                    scope,
                    order,
                    rejected,
                });
            });
        };
        match effect {
            WriteEffect::Field { affected, .. } => update(WriteScope::Field(affected.clone())),
            WriteEffect::Component { targets, component } => {
                for &target in targets {
                    update(WriteScope::Field(LiveFieldAddress {
                        target,
                        component: component.clone(),
                        path: ComponentFieldPath::empty(),
                    }));
                }
            }
            WriteEffect::TranslationXy { targets } => {
                for &target in targets {
                    update(WriteScope::Xy(target));
                }
            }
        }
    }

    pub(super) fn reject_batch(&mut self, key: OperationKey) {
        if let Some(batch) = self.take_unrecorded(key) {
            for (index, effect) in batch.effects.iter().enumerate() {
                self.record_outcome(
                    effect,
                    true,
                    CausalOrder {
                        stamp: None,
                        submission: batch.submission,
                        index: index as u32,
                    },
                    Some(key),
                );
            }
        }
    }

    pub(super) fn reconcile(&mut self, receipt: ReliableWriteReceipt, cache: &mut LiveSampleCache) {
        let key = receipt.key;
        let Some(batch) = self.batches.get(&key) else {
            return;
        };
        if !valid_receipt(receipt, key, batch.effects.len() as u32) {
            return;
        }
        let batch = self.batches.remove(&key).expect("validated batch");
        // A recorded retry supersedes the whole provisional batch rejection,
        // even for operations in the unattempted suffix.
        for effect in batch.effects.iter() {
            for &target in effect.targets() {
                if self
                    .outcomes
                    .for_target(target)
                    .iter()
                    .any(|prior| prior.tentative == Some(key))
                {
                    self.outcomes.update(target, |entries| {
                        entries.retain(|prior| prior.tentative != Some(key))
                    });
                }
            }
        }
        let last = self.settled.entry(key.caller_id).or_default();
        *last = (*last).max(key.op_id);
        let order = |index| CausalOrder {
            stamp: Some(receipt.stamp),
            submission: batch.submission,
            index,
        };
        for (index, effect) in batch
            .effects
            .iter()
            .take(receipt.committed_prefix as usize)
            .enumerate()
        {
            let order = order(index as u32);
            self.record_outcome(effect, false, order, None);
            effect.apply(order, cache);
        }
        // The suffix was never attempted. Only the failing operation was rejected.
        if let Some(failed) = receipt.failed_op {
            self.record_outcome(
                &batch.effects[failed.index as usize],
                true,
                order(failed.index),
                None,
            );
        }
        // Pin complete entity histories across every outstanding lookup, even
        // when a packed write and a leaf write use different scope shapes.
        if self.outcomes.count > MAX_WRITE_RECORDS || cache.invalidations.count > MAX_WRITE_RECORDS
        {
            let pinned = self
                .batches
                .values()
                .flat_map(|batch| batch.effects.iter())
                .flat_map(WriteEffect::targets)
                .copied()
                .collect();
            self.outcomes.compact(&pinned, |entry| {
                (!entry.rejected).then_some(entry.order.submission)
            });
            cache
                .invalidations
                .compact(&pinned, |(_, order)| Some(order.submission));
        }
    }
}

#[derive(Clone, Debug)]
pub(super) enum WriteEffect {
    Field {
        affected: LiveFieldAddress,
        exact: Option<ComponentValue>,
    },
    Component {
        targets: Vec<LiveEntityAddress>,
        component: ComponentTypeId,
    },
    TranslationXy {
        targets: Vec<LiveEntityAddress>,
    },
}

impl From<&LiveWriteOp> for WriteEffect {
    fn from(operation: &LiveWriteOp) -> Self {
        match operation {
            LiveWriteOp::WriteField {
                target,
                component,
                path,
                value,
            } => {
                // Only scale is independent of both quaternion normalization and
                // the origin and spatial parent sampled by ReadField.
                let rotation = ComponentFieldPath::from_fields(["rotation"]);
                let quaternion = component.as_str() == Transform::COMPONENT_ID
                    && path.segments().starts_with(rotation.segments());
                use nara_reflect::ComponentFieldPathSegment::Field;
                let exact = if component.as_str() == Transform::COMPONENT_ID
                    && matches!(path.segments(), [Field(name), ..] if name == "scale")
                {
                    canonical_field(Transform::default(), path, value)
                } else {
                    None
                };
                // Quaternion normalization couples all four rotation channels.
                let path = if quaternion { rotation } else { path.clone() };
                Self::Field {
                    affected: LiveFieldAddress {
                        target: *target,
                        component: component.clone(),
                        path,
                    },
                    exact,
                }
            }
            LiveWriteOp::InsertComponent {
                target, component, ..
            }
            | LiveWriteOp::RemoveComponent { target, component } => Self::Component {
                targets: vec![*target],
                component: component.clone(),
            },
            LiveWriteOp::WriteTransformsXy { targets, .. } => Self::TranslationXy {
                targets: targets.clone(),
            },
            LiveWriteOp::WriteTransforms { targets, .. } => Self::Component {
                targets: targets.clone(),
                component: ComponentTypeId::new(Transform::COMPONENT_ID),
            },
        }
    }
}

fn covers(parent: &LiveFieldAddress, child: &LiveFieldAddress) -> bool {
    parent.target == child.target
        && parent.component == child.component
        && child.path.segments().starts_with(parent.path.segments())
}

impl WriteEffect {
    fn targets(&self) -> &[LiveEntityAddress] {
        match self {
            Self::Field { affected, .. } => std::slice::from_ref(&affected.target),
            Self::Component { targets, .. } | Self::TranslationXy { targets } => targets,
        }
    }

    fn affects(&self, field: &LiveFieldAddress) -> bool {
        match self {
            Self::Field { affected, .. } => super::review::fields_intersect(affected, field),
            Self::Component { targets, component } => {
                component == &field.component && targets.contains(&field.target)
            }
            Self::TranslationXy { targets } => {
                targets.contains(&field.target) && WriteScope::Xy(field.target).intersects(field)
            }
        }
    }

    fn apply(&self, order: CausalOrder, cache: &mut LiveSampleCache) {
        match self {
            Self::Field { affected, exact } => {
                if let Some(value) = exact {
                    cache.invalidate(affected, order);
                    cache.record_ordered(
                        LiveFieldSample {
                            field_version: None,
                            translation: None,
                            stamp: order.stamp.expect("committed receipt"),
                            field: affected.clone(),
                            value: value.clone(),
                        },
                        order,
                    );
                } else if affected.is_translation() {
                    cache.invalidate(affected, order);
                } else {
                    // An opaque codec can normalize sibling fields of the same record.
                    let mut root = affected.clone();
                    root.path = ComponentFieldPath::new(affected.path.segments().first().cloned());
                    cache.invalidate(&root, order);
                }
            }
            Self::Component { targets, component } => {
                for &target in targets {
                    cache.invalidate(
                        &LiveFieldAddress {
                            target,
                            component: component.clone(),
                            path: ComponentFieldPath::empty(),
                        },
                        order,
                    );
                }
            }
            Self::TranslationXy { targets } => {
                for &target in targets {
                    cache.invalidate_scope(WriteScope::Xy(target), order);
                }
            }
        }
    }
}

fn canonical_field<T: Schema>(
    mut component: T,
    path: &ComponentFieldPath,
    value: &ComponentValue,
) -> Option<ComponentValue> {
    component.set_field(path, value.clone()).ok()?;
    component.get_field(path).ok()
}

#[cfg(test)]
#[path = "../../../tests/unit/play/live/writes.rs"]
mod tests;
