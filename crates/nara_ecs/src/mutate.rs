use crate::{Component, Entity, World};
use bevy_ecs::{component::ComponentMutability, world::error::EntityMutableFetchError};

/// Applies a typed edit to an existing component, returning `Ok(None)` if it is absent.
///
/// Mutable components are marked changed in place, without replacement hooks or a flush.
/// Immutable components use [`World::modify_component`] so their lifecycle hooks run.
#[inline]
pub fn mutate_component<T: Component, R>(
    world: &mut World,
    entity: Entity,
    f: impl FnOnce(&mut T) -> R,
) -> Result<Option<R>, EntityMutableFetchError> {
    if T::Mutability::MUTABLE {
        let mut entity_mut = world.get_entity_mut(entity)?;
        // SAFETY: Bevy seals ComponentMutability. Only Mutable sets MUTABLE to true,
        // and the typed fetch uses the same T checked above.
        let component = unsafe { entity_mut.get_mut_assume_mutable::<T>() };
        Ok(component.map(|mut component| f(&mut component)))
    } else {
        world.modify_component::<T, R>(entity, f)
    }
}

#[cfg(test)]
mod tests {
    use crate::{Component, World, mutate_component};

    #[derive(Component)]
    struct Count(u32);

    #[test]
    fn typed_mutation_distinguishes_absence_and_never_flushes_mutable_edits() {
        let mut world = World::new();
        let empty = world.spawn_empty().id();
        let entity = world.spawn(Count(2)).id();
        world.commands().entity(entity).despawn();
        let result = mutate_component(&mut world, entity, |count: &mut Count| {
            count.0 += 1;
            count.0
        });
        assert_eq!(result.unwrap(), Some(3));
        assert_eq!(world.get::<Count>(entity).unwrap().0, 3);
        assert_eq!(
            mutate_component::<Count, ()>(&mut world, empty, |_| panic!()).unwrap(),
            None
        );
        world.flush();
        assert!(mutate_component::<Count, ()>(&mut world, entity, |_| panic!()).is_err());
    }
}
