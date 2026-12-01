use std::collections::HashMap;

use bevy_ecs::{change_detection::DetectChangesMut, entity::Entity, world::World};
use nara_reflect::{ComponentTypeId, ComponentValue, Schema};

use super::{
    MorphWeights3d, PreparedPropertyWrite, PropertyAnimationError, PropertyApplier, PropertySample,
    Transform3d, prepare_schema_property,
    property3d::{TransformField3d, TransformWrite3d, morph_weight_index, prepare_morph_weight},
};

pub(super) type CommitCallback = Box<dyn FnOnce(&mut World)>;

pub(in crate::animation) struct CommitProperty(CommitWrite);

enum CommitWrite {
    Callback(CommitCallback),
    Transform3d(Entity, TransformWrite3d),
    MorphWeights3d(Entity, HashMap<u32, f32>),
}

impl CommitProperty {
    pub(in crate::animation) fn commit(self, world: &mut World) {
        match self.0 {
            CommitWrite::Callback(write) => write(world),
            CommitWrite::Transform3d(entity, write) => {
                if let Some(transform) = world.get_mut::<Transform3d>(entity) {
                    write.commit(transform);
                }
            }
            CommitWrite::MorphWeights3d(entity, writes) => {
                if let Some(mut morph) = world.get_mut::<MorphWeights3d>(entity) {
                    let weights = &mut morph.bypass_change_detection().weights;
                    let mut changed = false;
                    for (index, value) in writes {
                        if let Some(weight) = weights.get_mut(index as usize)
                            && *weight != value
                        {
                            *weight = value;
                            changed = true;
                        }
                    }
                    if changed {
                        morph.set_changed();
                    }
                }
            }
        }
    }
}

#[derive(Default)]
pub(super) struct PropertyBatch<'a> {
    schema: HashMap<(Entity, &'a ComponentTypeId), Option<ComponentValue>>,
    writes: Vec<CommitProperty>,
    morph_slots: HashMap<Entity, usize>,
}

impl<'a> PropertyBatch<'a> {
    pub(super) fn stage<T>(
        &mut self,
        world: &World,
        entity: Entity,
        sample: &PropertySample<'a, T>,
        applier: Option<PropertyApplier>,
    ) -> Result<bool, PropertyAnimationError> {
        let (component, path, value) = (sample.component, sample.path, sample.value.as_ref());
        if let Some(PropertyApplier::Prepared { prepare, .. }) = applier {
            let result = prepare(world, entity, path, value)?;
            if !matches!(result, PreparedPropertyWrite::Unhandled) {
                return Ok(self.push_prepared(result));
            }
        }
        match component.as_str() {
            Transform3d::COMPONENT_ID if let Some(field) = TransformField3d::parse(path) => {
                let transform = world.get::<Transform3d>(entity).ok_or(
                    PropertyAnimationError::MissingComponent(Transform3d::COMPONENT_ID),
                )?;
                let write = field.prepare(transform, path, value)?;
                self.writes
                    .push(CommitProperty(CommitWrite::Transform3d(entity, write)));
            }
            MorphWeights3d::COMPONENT_ID if let Some(index) = morph_weight_index(path) => {
                let morph = world.get::<MorphWeights3d>(entity).ok_or(
                    PropertyAnimationError::MissingComponent(MorphWeights3d::COMPONENT_ID),
                )?;
                let value = prepare_morph_weight(morph, index, path, value)?;
                self.stage_morph_weight(entity, index, value);
            }
            _ => {
                let staged = self.schema.entry((entity, component)).or_default();
                let result = prepare_schema_property(world, entity, sample, staged)?;
                return Ok(self.push_prepared(result));
            }
        }
        Ok(true)
    }

    fn push_prepared(&mut self, result: PreparedPropertyWrite) -> bool {
        match result {
            PreparedPropertyWrite::Ready(write) => {
                // Keep the order visible to callbacks that inspect the world during commit.
                self.morph_slots = HashMap::new();
                self.writes
                    .push(CommitProperty(CommitWrite::Callback(write)));
            }
            PreparedPropertyWrite::Waiting => return false,
            PreparedPropertyWrite::Unchanged | PreparedPropertyWrite::Unhandled => {}
        }
        true
    }

    fn stage_morph_weight(&mut self, entity: Entity, index: u32, value: f32) {
        let slot = *self.morph_slots.entry(entity).or_insert_with(|| {
            let slot = self.writes.len();
            self.writes.push(CommitProperty(CommitWrite::MorphWeights3d(
                entity,
                HashMap::new(),
            )));
            slot
        });
        let CommitProperty(CommitWrite::MorphWeights3d(_, weights)) = &mut self.writes[slot] else {
            unreachable!("morph slots address only morph commits");
        };
        // Tracks can alias the same target and index. Keep the last validated value.
        weights.insert(index, value);
    }

    pub(super) fn into_writes(self) -> Vec<CommitProperty> {
        self.writes
    }

    pub(super) fn commit_and_clear(&mut self, world: &mut World) {
        for write in self.writes.drain(..) {
            write.commit(world);
        }
        self.schema.clear();
        self.morph_slots.clear();
    }
}
