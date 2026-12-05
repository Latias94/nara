use nara_reflect::Schema;
use nara_scene::spatial::{Transform2d, Transform3d};

use super::{protocol::valid_receipt, *};

const MAX_PENDING_WRITES: usize = 256;

/// Effects for writes whose outcome may still need a receipt lookup.
#[derive(Default)]
pub(in crate::play) struct PendingWrites(BTreeMap<OperationKey, std::sync::Arc<[WriteEffect]>>);

impl PendingWrites {
    pub(super) fn check_capacity(&self, key: OperationKey) -> Result<(), LiveRequestError> {
        if self.0.len() == MAX_PENDING_WRITES && !self.0.contains_key(&key) {
            return Err(LiveRequestError::UnresolvedWriteLimit);
        }
        Ok(())
    }

    pub(super) fn remember(&mut self, batch: &ReliableWriteBatch) {
        self.0.insert(batch.key, batch.effects.clone());
    }

    pub(super) fn discard(&mut self, key: OperationKey) {
        self.0.remove(&key);
    }

    pub(super) fn reconcile(&mut self, receipt: ReliableWriteReceipt, cache: &mut LiveSampleCache) {
        let Some(effects) = self.0.get(&receipt.key) else {
            return;
        };
        if !valid_receipt(receipt, receipt.key, effects.len() as u32) {
            return;
        }
        for effect in effects.iter().take(receipt.committed_prefix as usize) {
            effect.apply(receipt.stamp, cache);
        }
        self.0.remove(&receipt.key);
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
                let exact = match component.as_str() {
                    Transform2d::COMPONENT_ID => {
                        canonical_field(Transform2d::default(), path, value)
                    }
                    Transform3d::COMPONENT_ID
                        if !path.segments().starts_with(
                            ComponentFieldPath::from_fields(["rotation"]).segments(),
                        ) =>
                    {
                        canonical_field(Transform3d::default(), path, value)
                    }
                    _ => None,
                };
                let path = if exact.is_some() {
                    path.clone()
                } else {
                    ComponentFieldPath::new(path.segments().first().cloned())
                };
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

impl WriteEffect {
    fn apply(&self, stamp: LiveSampleStamp, cache: &mut LiveSampleCache) {
        match self {
            Self::Field { affected, exact } => {
                cache.invalidate(affected, stamp);
                if let Some(value) = exact {
                    cache.record(LiveFieldSample {
                        stamp,
                        field: affected.clone(),
                        value: value.clone(),
                    });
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
