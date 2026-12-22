use std::collections::BTreeMap;

use nara_ecs::{Component, DetectChangesMut, Entity, World, bevy_ecs::component::Mutable};
use nara_reflect::{
    ComponentFieldPath, ComponentTypeId, ComponentValue, Schema, SchemaPropertyOps,
};

use nara_scene::spatial::{MorphWeights3d, RenderOrder2d, Transform};

use super::{
    PrepareProperty, PreparedPropertyWrite, PropertyAnimationError, PropertyApplier,
    PropertySample,
    property3d::{
        OrderField, OrderWrite, RotationFamily, TransformField3d, TransformWrite3d,
        morph_weight_index, prepare_morph_weight,
    },
    read_rest_property,
    schema::prepare_schema_property,
};

pub(super) type CommitCallback = Box<dyn FnOnce(&mut World)>;
pub(super) type CheckedCallback = Box<dyn FnOnce(&mut World) -> bool>;

pub(crate) struct CommitProperty {
    write: Option<CommitWrite>,
    restore_field: Option<CommitCallback>,
    restore_component: Option<RestoreComponent>,
    unrestorable: Option<(ComponentTypeId, ComponentFieldPath)>,
}

enum CommitWrite {
    Callback(CheckedCallback),
    Transform(Entity, TransformWrite3d),
    RenderOrder(Entity, OrderWrite),
    MorphWeights3d(Entity, BTreeMap<u32, f32>),
}

enum RestoreComponent {
    Schema(CommitCallback),
    Transform(Entity, Transform),
    RenderOrder(Entity, RenderOrder2d),
    MorphWeights3d(Entity, MorphWeights3d),
}

impl RestoreComponent {
    fn restore(self, world: &mut World) {
        match self {
            Self::Schema(restore) => restore(world),
            Self::Transform(entity, before) => restore_component(world, entity, before),
            Self::RenderOrder(entity, before) => restore_component(world, entity, before),
            Self::MorphWeights3d(entity, before) => restore_component(world, entity, before),
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum NativeRest {
    CameraHeight(Option<f32>),
    Rotation(nara_core::Quat),
    Order(OrderWrite),
}

impl NativeRest {
    pub(crate) fn stage(self, world: &World, entity: Entity) -> Option<CommitProperty> {
        Some(match self {
            Self::CameraHeight(height) => {
                use nara_scene::components::CameraSource;
                let old = world.get::<CameraSource>(entity)?.orthographic_height;
                CommitProperty::callback(
                    Box::new(move |world| {
                        let Some(mut c) = world.get_mut::<CameraSource>(entity) else {
                            return false;
                        };
                        c.orthographic_height = height;
                        true
                    }),
                    Some(Box::new(move |world| {
                        if let Some(mut c) = world.get_mut::<CameraSource>(entity) {
                            c.orthographic_height = old;
                        }
                    })),
                )
            }
            Self::Rotation(rotation) => CommitProperty::new(
                CommitWrite::Transform(entity, TransformWrite3d::Rotation(rotation)),
                RestoreComponent::Transform(entity, *world.get::<Transform>(entity)?),
            ),
            Self::Order(write) => CommitProperty::new(
                CommitWrite::RenderOrder(entity, write),
                RestoreComponent::RenderOrder(entity, *world.get::<RenderOrder2d>(entity)?),
            ),
        })
    }
}

impl CommitProperty {
    pub(super) fn transform(entity: Entity, before: Transform, write: TransformWrite3d) -> Self {
        Self::new(
            CommitWrite::Transform(entity, write),
            RestoreComponent::Transform(entity, before),
        )
    }

    fn new(write: CommitWrite, restore_component: RestoreComponent) -> Self {
        Self {
            write: Some(write),
            restore_field: None,
            restore_component: Some(restore_component),
            unrestorable: None,
        }
    }

    fn callback(write: CheckedCallback, restore_field: Option<CommitCallback>) -> Self {
        Self {
            write: Some(CommitWrite::Callback(write)),
            restore_field,
            restore_component: None,
            unrestorable: None,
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
            unrestorable: None,
        }
    }

    pub(super) fn placeholder() -> Self {
        Self {
            write: None,
            restore_field: None,
            restore_component: None,
            unrestorable: None,
        }
    }

    fn commit(&mut self, world: &mut World) -> bool {
        match self.write.take().expect("each prepared write commits once") {
            CommitWrite::Callback(write) => return write(world),
            CommitWrite::Transform(entity, write) => {
                let Some(transform) = world.get_mut::<Transform>(entity) else {
                    return false;
                };
                write.commit(transform);
            }
            CommitWrite::RenderOrder(entity, write) => {
                let Some(order) = world.get_mut::<RenderOrder2d>(entity) else {
                    return false;
                };
                write.commit(order);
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

pub(crate) fn commit_properties(
    world: &mut World,
    mut writes: impl AsMut<[CommitProperty]>,
    require_restore: bool,
    is_current: impl Fn(&mut World) -> bool,
) -> Result<bool, PropertyAnimationError> {
    let writes = writes.as_mut();
    world.flush();
    if !is_current(world) {
        return Ok(false);
    }
    if (require_restore || writes.len() > 1)
        && let Some((component, path)) = writes.iter().find_map(|write| write.unrestorable.as_ref())
    {
        return Err(PropertyAnimationError::UnrestorableProperty {
            component: component.clone(),
            path: path.clone(),
        });
    }
    for (index, write) in writes.iter_mut().enumerate() {
        let applied = write.commit(world);
        world.flush();
        let current = is_current(world);
        if !applied || !current {
            // A failed writer can have side effects. Restore its field as well, and restore
            // captured components even when a hook touched one whose write was never reached.
            let (attempted, pending) = writes.split_at_mut(index + 1);
            for write in attempted.iter_mut().rev() {
                if let Some(restore) = write.restore_field.take() {
                    restore(world);
                }
            }
            for write in attempted.iter_mut().rev().chain(pending) {
                if let Some(restore) = write.restore_component.take() {
                    restore.restore(world);
                }
            }
            world.flush();
            return Ok(false);
        }
    }
    Ok(true)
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

type SchemaFieldWrite = (ComponentFieldPath, ComponentValue);

pub(crate) struct ValidatedSchemaSlot {
    pub(crate) slot: usize,
    pub(crate) entries: Vec<SchemaFieldWrite>,
    pub(crate) restores: Vec<SchemaFieldWrite>,
    pub(crate) reinsert: Option<CommitCallback>,
    pub(super) ops: SchemaPropertyOps,
}

#[derive(Default)]
pub(super) struct PropertyBatch<'a> {
    schema: BTreeMap<(Entity, &'a ComponentTypeId), SchemaStage>,
    writes: Vec<CommitProperty>,
    morph_slots: BTreeMap<Entity, usize>,
    rotation_families: BTreeMap<Entity, RotationFamily>,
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
        if component.as_str() == Transform::COMPONENT_ID
            && let Some(family) =
                TransformField3d::parse(path).and_then(TransformField3d::rotation_family)
            && self
                .rotation_families
                .insert(entity, family)
                .is_some_and(|earlier| earlier != family)
        {
            return Err(PropertyAnimationError::CompetingRotationTracks { entity });
        }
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
            Transform::COMPONENT_ID if let Some(field) = TransformField3d::parse(path) => {
                let transform = world.get::<Transform>(entity).ok_or(
                    PropertyAnimationError::MissingComponent(Transform::COMPONENT_ID),
                )?;
                let write = field.prepare(transform, path, value)?;
                self.writes
                    .push(CommitProperty::transform(entity, *transform, write));
            }
            RenderOrder2d::COMPONENT_ID if let Some(field) = OrderField::parse(path) => {
                let order = world.get::<RenderOrder2d>(entity).ok_or(
                    PropertyAnimationError::MissingComponent(RenderOrder2d::COMPONENT_ID),
                )?;
                self.writes.push(CommitProperty::new(
                    CommitWrite::RenderOrder(entity, field.prepare(path, value)?),
                    RestoreComponent::RenderOrder(entity, *order),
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
                CommitWrite::MorphWeights3d(entity, BTreeMap::new()),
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
                    validated.ops.validate_candidate(candidate)?;
                }
                let slot = validated.slot;
                self.writes[slot] = validated.into_commit(entity);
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
    let unrestorable = restore
        .is_none()
        .then(|| (sample.component.clone(), path.clone()));
    let mut property = CommitProperty::callback(
        Box::new(move |world| {
            world.get_entity(entity).is_ok()
                && apply_callback(world, prepare(world, entity, &path, &after))
                && world.get_entity(entity).is_ok()
        }),
        restore,
    );
    property.unrestorable = unrestorable;
    Ok(property)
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
