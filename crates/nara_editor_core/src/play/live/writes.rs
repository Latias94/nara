use nara_reflect::Schema;
use nara_scene::spatial::{Transform2d, Transform3d};

use super::{protocol::valid_receipt, *};

const MAX_PENDING_WRITES: usize = 256;

/// Effects for writes whose outcome may still need a receipt lookup.
#[derive(Default)]
pub(in crate::play) struct PendingWrites {
    batches: BTreeMap<OperationKey, std::sync::Arc<[WriteEffect]>>,
    // Per-address outcomes. Successful descendants mask a broader rejection
    // without clearing the error on sibling properties.
    outcomes: VecDeque<(LiveFieldAddress, bool)>,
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
        for (address, rejected) in self.outcomes.iter().rev() {
            if covers(address, field) || (*rejected && covers(field, address)) {
                return *rejected;
            }
        }
        false
    }

    fn record_outcome(&mut self, effect: &WriteEffect, rejected: bool) {
        if !rejected && self.outcomes.is_empty() {
            return;
        }
        let mut update = |field: LiveFieldAddress| {
            self.outcomes
                .retain(|(previous, _)| !covers(&field, previous));
            if rejected
                || self
                    .outcomes
                    .iter()
                    .any(|(previous, failed)| *failed && covers(previous, &field))
            {
                if self.outcomes.len() == MAX_PENDING_WRITES {
                    self.outcomes.pop_front();
                }
                self.outcomes.push_back((field, rejected));
            }
        };
        match effect {
            WriteEffect::Field { affected, .. } => update(affected.clone()),
            WriteEffect::Component { targets, component } => {
                for &target in targets {
                    update(LiveFieldAddress {
                        target,
                        component: component.clone(),
                        path: ComponentFieldPath::empty(),
                    });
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
                // The built-in transform codecs let us compute the exact typed value. For
                // arbitrary codecs and quaternion writes, the receipt only proves commitment.
                let rotation = ComponentFieldPath::from_fields(["rotation"]);
                let quaternion = component.as_str() == Transform3d::COMPONENT_ID
                    && path.segments().starts_with(rotation.segments());
                let exact = match component.as_str() {
                    Transform2d::COMPONENT_ID => {
                        canonical_field(Transform2d::default(), path, value)
                    }
                    Transform3d::COMPONENT_ID if !quaternion => {
                        canonical_field(Transform3d::default(), path, value)
                    }
                    _ => None,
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
            LiveWriteOp::WriteTransforms2d { targets, .. } => Self::Component {
                targets: targets.clone(),
                component: ComponentTypeId::new(Transform2d::COMPONENT_ID),
            },
            LiveWriteOp::WriteTransforms3d { targets, .. } => Self::Component {
                targets: targets.clone(),
                component: ComponentTypeId::new(Transform3d::COMPONENT_ID),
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
        }
    }

    fn apply(&self, stamp: LiveSampleStamp, cache: &mut LiveSampleCache) {
        match self {
            Self::Field { affected, exact } => {
                if let Some(value) = exact {
                    cache.invalidate(affected, stamp);
                    cache.record(LiveFieldSample {
                        stamp,
                        field: affected.clone(),
                        value: value.clone(),
                    });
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

    #[test]
    fn transform_retries_prune_only_committed_entities_and_paths() {
        let address = |index| LiveEntityAddress {
            instance: LiveSceneInstanceId(1),
            entity: format!("90b87da8-b82a-4a5f-90d0-ab6ea378{index:04x}")
                .parse()
                .unwrap(),
        };
        let [a, b, c] = [1, 2, 3].map(address);
        let component = ComponentTypeId::new(Transform3d::COMPONENT_ID);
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
}
