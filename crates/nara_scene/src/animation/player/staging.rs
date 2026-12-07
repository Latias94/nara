use std::collections::HashMap;

use bevy_ecs::{
    change_detection::DetectChangesMut,
    component::{Component, Mutable},
    entity::Entity,
    world::World,
};
use nara_reflect::{
    ComponentFieldPath, ComponentTypeId, ComponentValue, Schema, TypeSchema,
    validate_component_value,
};

use super::{
    MorphWeights3d, PrepareProperty, PreparedPropertyWrite, PropertyAnimationError,
    PropertyApplier, PropertySample, Transform3d, prepare_schema_property,
    property3d::{TransformField3d, TransformWrite3d, morph_weight_index, prepare_morph_weight},
    read_rest_property,
};

pub(super) type CommitCallback = Box<dyn FnOnce(&mut World)>;
pub(super) type CheckedCallback = Box<dyn FnOnce(&mut World) -> bool>;

pub(crate) struct CommitProperty {
    write: Option<CommitWrite>,
    restore_field: Option<CommitCallback>,
    restore_component: Option<RestoreComponent>,
}

enum CommitWrite {
    Callback(CheckedCallback),
    Transform3d(Entity, TransformWrite3d),
    MorphWeights3d(Entity, HashMap<u32, f32>),
}

enum RestoreComponent {
    Schema(CommitCallback),
    Transform3d(Entity, Transform3d),
    MorphWeights3d(Entity, MorphWeights3d),
}

impl RestoreComponent {
    fn restore(self, world: &mut World) {
        match self {
            Self::Schema(restore) => restore(world),
            Self::Transform3d(entity, before) => restore_component(world, entity, before),
            Self::MorphWeights3d(entity, before) => restore_component(world, entity, before),
        }
    }
}

impl CommitProperty {
    fn new(write: CommitWrite, restore_component: RestoreComponent) -> Self {
        Self {
            write: Some(write),
            restore_field: None,
            restore_component: Some(restore_component),
        }
    }

    fn callback(write: CheckedCallback, restore_field: Option<CommitCallback>) -> Self {
        Self {
            write: Some(CommitWrite::Callback(write)),
            restore_field,
            restore_component: None,
        }
    }

    pub(super) fn schema(
        write: impl FnOnce(&mut World) -> bool + 'static,
        restore_field: impl FnOnce(&mut World) + 'static,
        reinsert: Option<CommitCallback>,
    ) -> Self {
        Self {
            write: Some(CommitWrite::Callback(Box::new(write))),
            restore_field: Some(Box::new(restore_field)),
            restore_component: reinsert.map(RestoreComponent::Schema),
        }
    }

    pub(super) fn placeholder() -> Self {
        Self {
            write: None,
            restore_field: None,
            restore_component: None,
        }
    }

    pub(super) fn can_restore(&self) -> bool {
        self.restore_field.is_some() || self.restore_component.is_some()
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
    is_current: impl Fn(&mut World) -> bool,
) -> bool {
    for (index, write) in writes.iter_mut().enumerate() {
        let applied = write.commit(world);
        let current = is_current(world);
        if !applied || !current {
            // Undo applied writes first. Their hooks can touch targets that were never reached.
            let pending = writes.split_off(index + usize::from(applied));
            let mut components = Vec::new();
            for write in writes.into_iter().rev().chain(pending) {
                if let Some(restore) = write.restore_field {
                    restore(world);
                }
                components.extend(write.restore_component);
            }
            for restore in components {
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
pub(crate) struct SchemaStage {
    pub(crate) value: Option<ComponentValue>,
    pub(crate) validated: Option<ValidatedSchemaSlot>,
}

pub(crate) type SchemaFieldWrite = (ComponentFieldPath, ComponentValue);
pub(crate) type ValidatedSchemaCommitBuilder = fn(
    Entity,
    TypeSchema,
    Vec<SchemaFieldWrite>,
    Vec<SchemaFieldWrite>,
    Option<CommitCallback>,
) -> CommitProperty;

pub(crate) struct ValidatedSchemaSlot {
    pub(crate) slot: usize,
    pub(crate) schema: TypeSchema,
    pub(crate) entries: Vec<SchemaFieldWrite>,
    pub(crate) restores: Vec<SchemaFieldWrite>,
    pub(crate) reinsert: Option<CommitCallback>,
    pub(crate) build: ValidatedSchemaCommitBuilder,
}

#[derive(Default)]
pub(super) struct PropertyBatch<'a> {
    schema: HashMap<(Entity, &'a ComponentTypeId), SchemaStage>,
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
            match (applier.prepare)(world, entity, path, value)? {
                PreparedPropertyWrite::Ready(_) => {
                    self.push_callback(checked_property(world, entity, sample, applier.prepare)?);
                    return Ok(true);
                }
                PreparedPropertyWrite::Reversible(write, restore) => {
                    self.push_callback(CommitProperty::callback(write, Some(restore)));
                    return Ok(true);
                }
                PreparedPropertyWrite::Unchanged => return Ok(true),
                PreparedPropertyWrite::Waiting => return Ok(false),
                PreparedPropertyWrite::Unhandled => {}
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
                    RestoreComponent::Transform3d(entity, *transform),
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
                let next_slot = self.writes.len();
                let staged = self.schema.entry((entity, component)).or_default();
                let had_validated = staged.validated.is_some();
                if let Some(write) =
                    prepare_schema_property(world, entity, sample, staged, next_slot)?
                {
                    self.push_callback(write);
                } else if !had_validated && staged.validated.is_some() {
                    self.push_callback(CommitProperty::placeholder());
                }
            }
        }
        Ok(true)
    }

    fn push_callback(&mut self, write: CommitProperty) {
        // Keep the order visible to callbacks that inspect the world during commit.
        self.morph_slots.clear();
        self.writes.push(write);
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
                RestoreComponent::MorphWeights3d(entity, morph.clone()),
            ));
            slot
        });
        let Some(CommitWrite::MorphWeights3d(_, weights)) = &mut self.writes[slot].write else {
            unreachable!("morph slots address only morph commits");
        };
        // Tracks can alias the same target and index. Keep the last validated value.
        weights.insert(index, value);
    }

    pub(super) fn finish(mut self) -> Result<Vec<CommitProperty>, PropertyAnimationError> {
        for ((entity, _), stage) in self.schema {
            if let Some(validated) = stage.validated {
                if let Some(candidate) = stage.value.as_ref() {
                    validate_component_value(&validated.schema, candidate)?;
                }
                self.writes[validated.slot] = (validated.build)(
                    entity,
                    validated.schema,
                    validated.entries,
                    validated.restores,
                    validated.reinsert,
                );
            }
        }
        Ok(self.writes)
    }
}

fn checked_property<T>(
    world: &World,
    entity: Entity,
    sample: &PropertySample<'_, T>,
    prepare: PrepareProperty,
) -> Result<CommitProperty, PropertyAnimationError> {
    let restore =
        match read_rest_property(world, entity, sample.component, sample.path, &sample.value) {
            Ok(before) => {
                let path = sample.path.clone();
                Some(Box::new(move |world: &mut World| {
                    apply_callback(world, prepare(world, entity, &path, &before));
                }) as CommitCallback)
            }
            Err(PropertyAnimationError::MissingApplier(_)) => None,
            Err(error) => return Err(error),
        };
    let after = sample.value.as_ref().clone();
    let path = sample.path.clone();
    Ok(CommitProperty::callback(
        Box::new(move |world| {
            world.get_entity(entity).is_ok()
                && apply_callback(world, prepare(world, entity, &path, &after))
                && world.get_entity(entity).is_ok()
        }),
        restore,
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
