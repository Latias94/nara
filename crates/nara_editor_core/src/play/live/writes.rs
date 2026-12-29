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
mod tests {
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
}
