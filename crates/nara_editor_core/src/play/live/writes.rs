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
    fn xy_member(target: LiveEntityAddress, field: &LiveFieldAddress) -> bool {
        use nara_reflect::ComponentFieldPathSegment::Field;
        field.target == target
            && field.component.as_str() == Transform::COMPONENT_ID
            && matches!(field.path.segments(),[Field(name),Field(axis)] if name=="translation" && matches!(axis.as_str(),"x"|"y"))
    }

    fn xy_parent(target: LiveEntityAddress, field: &LiveFieldAddress) -> bool {
        field.target == target
            && field.component.as_str() == Transform::COMPONENT_ID
            && (field.path.is_empty() || field.path.top_level_field() == Some("translation"))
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

/// Effects for writes whose outcome may still need a receipt lookup.
#[derive(Default)]
pub(in crate::play) struct PendingWrites {
    batches: BTreeMap<OperationKey, std::sync::Arc<[WriteEffect]>>,
    // Per-address outcomes. Successful descendants mask a broader rejection
    // without clearing the error on sibling properties.
    outcomes: VecDeque<(WriteScope, bool)>,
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
            .any(|batch| batch.iter().any(|effect| effect.affects(field)))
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
        self.batches.insert(batch.key, batch.effects.clone());
    }

    pub(super) fn discard(&mut self, key: OperationKey) {
        self.batches.remove(&key);
    }

    fn rejected(&self, field: &LiveFieldAddress) -> bool {
        let field = WriteScope::Field(field.clone());
        for (address, rejected) in self.outcomes.iter().rev() {
            if address.covers(&field) || (*rejected && field.covers(address)) {
                return *rejected;
            }
        }
        false
    }

    fn record_outcome(&mut self, effect: &WriteEffect, rejected: bool) {
        if !rejected && self.outcomes.is_empty() {
            return;
        }
        let mut update = |field: WriteScope| {
            self.outcomes
                .retain(|(previous, _)| !field.covers(previous));
            if rejected
                || self
                    .outcomes
                    .iter()
                    .any(|(previous, failed)| *failed && previous.covers(&field))
            {
                if self.outcomes.len() == MAX_WRITE_RECORDS {
                    self.outcomes.pop_front();
                }
                self.outcomes.push_back((field, rejected));
            }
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
        if let Some(effects) = self.batches.remove(&key) {
            for effect in effects.iter() {
                self.record_outcome(effect, true);
            }
        }
    }

    pub(super) fn reconcile(&mut self, receipt: ReliableWriteReceipt, cache: &mut LiveSampleCache) {
        let Some(effects) = self.batches.get(&receipt.key) else {
            return;
        };
        if !valid_receipt(receipt, receipt.key, effects.len() as u32) {
            return;
        }
        let effects = self.batches.remove(&receipt.key).expect("validated batch");
        for effect in effects.iter().take(receipt.committed_prefix as usize) {
            self.record_outcome(effect, false);
            effect.apply(receipt.stamp, cache);
        }
        // The suffix was never attempted. Only the failing operation was rejected.
        if let Some(failed) = receipt.failed_op {
            self.record_outcome(&effects[failed.index as usize], true);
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

    fn apply(&self, stamp: LiveSampleStamp, cache: &mut LiveSampleCache) {
        match self {
            Self::Field { affected, exact } => {
                if let Some(value) = exact {
                    cache.invalidate(affected, stamp);
                    cache.record(LiveFieldSample {
                        field_version: None,
                        translation: None,
                        stamp,
                        field: affected.clone(),
                        value: value.clone(),
                    });
                } else if affected.is_translation() {
                    cache.invalidate(affected, stamp);
                } else {
                    // An opaque codec can normalize sibling fields of the same record.
                    let mut root = affected.clone();
                    root.path = ComponentFieldPath::new(affected.path.segments().first().cloned());
                    cache.invalidate(&root, stamp);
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
                        stamp,
                    );
                }
            }
            Self::TranslationXy { targets } => {
                for &target in targets {
                    cache.invalidate_scope(WriteScope::Xy(target), stamp);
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
                cache.samples.iter().any(|(cached, _)| cached == sample),
                !*affected
            );
        }
        let full = packed(LiveWriteOp::WriteTransforms {
            targets: targets.to_vec(),
            values: [1.0, 2.0, 3.0, 0.0, 0.0, 0.0, 1.0, 2.0, 3.0, 4.0].repeat(2),
        });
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
                cache.samples.iter().any(|(cached, _)| cached == &sample),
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
        writes.record_outcome(&full.effects[0], true);
        let retry = WriteEffect::TranslationXy {
            targets: vec![targets[0]],
        };
        writes.record_outcome(&retry, false);
        assert!(!writes.rejected(&field(targets[0], "translation.x")));
        assert!(!writes.rejected(&field(targets[0], "translation.y")));
        for path in ["translation.z", "rotation", "scale.z"] {
            assert!(writes.rejected(&field(targets[0], path)));
        }
        assert!(writes.rejected(&field(targets[1], "translation.x")));
        writes.record_outcome(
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
        writes.record_outcome(&batch(vec![a, b, c]), true);
        writes.record_outcome(&batch(vec![b]), false);
        assert!(writes.rejected(&field(a, "scale")));
        assert!(!writes.rejected(&field(b, "scale")));
        let scale = WriteEffect::Field {
            affected: field(c, "scale"),
            exact: None,
        };
        writes.record_outcome(&scale, false);
        assert!(!writes.rejected(&field(c, "scale")));
        assert!(writes.rejected(&field(c, "translation")));
        writes.record_outcome(&batch(vec![c, a]), false);
        assert!(writes.outcomes.is_empty());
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
        assert_eq!(writes.outcomes.len(), 4096);
        assert!(writes.rejected(&field(target(1), "translation.x")));
        assert!(!writes.rejected(&field(target(1), "translation.z")));
        batch.effects[0].apply(
            LiveSampleStamp {
                fixed_tick: 3,
                ..stamp
            },
            &mut cache,
        );
        assert_eq!(cache.invalidations.len(), 4096);
        cache.record(sample);
        assert_eq!(cache.samples.len(), 1);
        let z = &cache.samples[0].0;
        assert_eq!(z.field, field(target(1), "translation.z"));
        assert_eq!(z.stamp, stamp);
        assert_eq!(z.value.as_f64(), Some(30.));
    }
}
