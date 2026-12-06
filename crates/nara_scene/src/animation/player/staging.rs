use std::collections::HashMap;

use bevy_ecs::{
    change_detection::DetectChangesMut,
    component::{Component, Mutable},
    entity::Entity,
    world::World,
};
use nara_reflect::{ComponentTypeId, ComponentValue, Schema};

use super::{
    MorphWeights3d, PrepareProperty, PreparedPropertyWrite, PropertyAnimationError,
    PropertyApplier, PropertySample, Transform3d, prepare_schema_property,
    property3d::{TransformField3d, TransformWrite3d, morph_weight_index, prepare_morph_weight},
    read_rest_property,
};

pub(super) type CommitCallback = Box<dyn FnOnce(&mut World)>;
pub(super) type CheckedCallback = Box<dyn FnOnce(&mut World) -> bool>;

pub(in crate::animation) struct CommitProperty {
    write: Option<CommitWrite>,
    restore: RestoreWrite,
}

enum CommitWrite {
    Callback(CheckedCallback),
    Transform3d(Entity, TransformWrite3d),
    MorphWeights3d(Entity, HashMap<u32, f32>),
}

enum RestoreWrite {
    Callback(CommitCallback),
    Transform3d(Entity, Transform3d),
    MorphWeights3d(Entity, MorphWeights3d),
}

impl RestoreWrite {
    fn restore(self, world: &mut World) {
        match self {
            Self::Callback(restore) => restore(world),
            Self::Transform3d(entity, before) => restore_component(world, entity, before),
            Self::MorphWeights3d(entity, before) => restore_component(world, entity, before),
        }
    }
}

impl CommitProperty {
    fn new(write: CommitWrite, restore: RestoreWrite) -> Self {
        Self {
            write: Some(write),
            restore,
        }
    }

    pub(in crate::animation) fn commit(&mut self, world: &mut World) -> bool {
        match self.write.take().expect("each prepared write commits once") {
            CommitWrite::Callback(write) => return write(world),
            CommitWrite::Transform3d(entity, write) => {
                let Some(transform) = world.get_mut::<Transform3d>(entity) else {
                    return false;
                };
                write.commit(transform);
            }
            CommitWrite::MorphWeights3d(entity, writes) => {
                let Some(mut morph) = world.get_mut::<MorphWeights3d>(entity) else {
                    return false;
                };
                let weights = &mut morph.bypass_change_detection().weights;
                if writes.keys().any(|&index| index as usize >= weights.len()) {
                    return false;
                }
                let mut changed = false;
                for (index, value) in writes {
                    let weight = &mut weights[index as usize];
                    if *weight != value {
                        *weight = value;
                        changed = true;
                    }
                }
                if changed {
                    morph.set_changed();
                }
            }
        }
        true
    }
}

pub(in crate::animation) fn commit_properties(
    world: &mut World,
    mut writes: Vec<CommitProperty>,
    is_current: impl Fn(&World) -> bool,
) -> bool {
    for (index, write) in writes.iter_mut().enumerate() {
        let applied = write.commit(world);
        if !applied || !is_current(world) {
            // Undo applied writes first. Their hooks can touch targets that were never reached.
            let pending = writes.split_off(index + usize::from(applied));
            let mut native = Vec::new();
            for write in writes.into_iter().rev().chain(pending) {
                match write.restore {
                    RestoreWrite::Callback(restore) => restore(world),
                    restore => native.push(restore),
                }
            }
            for restore in native {
                restore.restore(world);
            }
            return false;
        }
    }
    true
}

pub(super) fn restore_component<T: Component<Mutability = Mutable> + PartialEq>(
    world: &mut World,
    entity: Entity,
    before: T,
) {
    if let Some(mut component) = world.get_mut::<T>(entity) {
        component.set_if_neq(before);
    } else if let Ok(mut entity) = world.get_entity_mut(entity) {
        entity.insert(before);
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
        if let Some(applier) = applier {
            let mut result = (applier.prepare)(world, entity, path, value)?;
            if matches!(result, PreparedPropertyWrite::Ready(_)) {
                result = checked_property(world, entity, sample, applier.prepare)?;
            }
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
                self.writes.push(CommitProperty::new(
                    CommitWrite::Transform3d(entity, write),
                    RestoreWrite::Transform3d(entity, *transform),
                ));
            }
            MorphWeights3d::COMPONENT_ID if let Some(index) = morph_weight_index(path) => {
                let morph = world.get::<MorphWeights3d>(entity).ok_or(
                    PropertyAnimationError::MissingComponent(MorphWeights3d::COMPONENT_ID),
                )?;
                let value = prepare_morph_weight(morph, index, path, value)?;
                self.stage_morph_weight(entity, morph, index, value);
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
            PreparedPropertyWrite::Reversible(write, restore) => {
                // Keep the order visible to callbacks that inspect the world during commit.
                self.morph_slots = HashMap::new();
                self.writes.push(CommitProperty::new(
                    CommitWrite::Callback(write),
                    RestoreWrite::Callback(restore),
                ));
            }
            PreparedPropertyWrite::Ready(_) => {
                unreachable!("callback requires a pre-commit restore")
            }
            PreparedPropertyWrite::Waiting => return false,
            PreparedPropertyWrite::Unchanged | PreparedPropertyWrite::Unhandled => {}
        }
        true
    }

    fn stage_morph_weight(
        &mut self,
        entity: Entity,
        morph: &MorphWeights3d,
        index: u32,
        value: f32,
    ) {
        let slot = *self.morph_slots.entry(entity).or_insert_with(|| {
            let slot = self.writes.len();
            self.writes.push(CommitProperty::new(
                CommitWrite::MorphWeights3d(entity, HashMap::new()),
                RestoreWrite::MorphWeights3d(entity, morph.clone()),
            ));
            slot
        });
        let Some(CommitWrite::MorphWeights3d(_, weights)) = &mut self.writes[slot].write else {
            unreachable!("morph slots address only morph commits");
        };
        // Tracks can alias the same target and index. Keep the last validated value.
        weights.insert(index, value);
    }

    pub(super) fn into_writes(self) -> Vec<CommitProperty> {
        self.writes
    }
}

fn checked_property<T>(
    world: &World,
    entity: Entity,
    sample: &PropertySample<'_, T>,
    prepare: PrepareProperty,
) -> Result<PreparedPropertyWrite, PropertyAnimationError> {
    let before = read_rest_property(world, entity, sample.component, sample.path, &sample.value)?;
    let after = sample.value.as_ref().clone();
    let path = sample.path.clone();
    let restore_path = path.clone();
    Ok(PreparedPropertyWrite::reversible(
        move |world| {
            world.get_entity(entity).is_ok()
                && apply_callback(world, prepare(world, entity, &path, &after))
                && world.get_entity(entity).is_ok()
        },
        move |world| {
            // The original value is captured before any writes, including other appliers' hooks.
            apply_callback(world, prepare(world, entity, &restore_path, &before));
        },
    ))
}

fn apply_callback(
    world: &mut World,
    prepared: Result<PreparedPropertyWrite, PropertyAnimationError>,
) -> bool {
    match prepared {
        Ok(PreparedPropertyWrite::Ready(write)) => {
            write(world);
            true
        }
        Ok(PreparedPropertyWrite::Reversible(write, _)) => write(world),
        Ok(PreparedPropertyWrite::Unchanged) => true,
        _ => false,
    }
}
