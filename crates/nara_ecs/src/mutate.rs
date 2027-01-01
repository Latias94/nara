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
    let mut entity_mut = world.get_entity_mut(entity)?;
    if T::Mutability::MUTABLE {
        // SAFETY: Bevy seals ComponentMutability. Only Mutable sets MUTABLE to true,
        // and the typed fetch uses the same T checked above.
        let component = unsafe { entity_mut.get_mut_assume_mutable::<T>() };
        Ok(component.map(|mut component| f(&mut component)))
    } else if entity_mut.contains::<T>() {
        Ok(entity_mut.modify_component::<T, R>(f))
    } else {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use crate::{Component, Resource, World, mutate_component};

    #[derive(Component)]
    struct Count(u32);

    #[derive(Component)]
    #[component(immutable)]
    struct ImmutableCount(u32);

    #[test]
    fn immutable_mutation_rejects_despawned_entities_without_flushing() {
        for registered in [false, true] {
            let mut world = World::new();
            if registered {
                world.register_component::<ImmutableCount>();
            }
            let entity = world.spawn_empty().id();
            world.despawn(entity);
            let pending = world.spawn_empty().id();
            world.commands().entity(pending).despawn();

            assert!(
                mutate_component::<ImmutableCount, ()>(&mut world, entity, |_| panic!()).is_err()
            );
            assert!(world.get_entity(pending).is_ok());
            world.flush();
            assert!(world.get_entity(pending).is_err());
        }
    }

    #[test]
    fn immutable_mutation_skips_absent_components_without_flushing() {
        for registered in [false, true] {
            let mut world = World::new();
            if registered {
                world.register_component::<ImmutableCount>();
            }
            let entity = world.spawn_empty().id();
            world.commands().entity(entity).despawn();

            assert_eq!(
                mutate_component::<ImmutableCount, ()>(&mut world, entity, |_| panic!()).unwrap(),
                None
            );
            assert!(world.get_entity(entity).is_ok());
            world.flush();
            assert!(world.get_entity(entity).is_err());
        }
    }

    #[test]
    fn immutable_mutation_runs_discard_and_insert_hooks() {
        #[derive(Resource, Default)]
        struct Hooks(Vec<(&'static str, u32)>);

        let mut world = World::new();
        world.init_resource::<Hooks>();
        world
            .register_component_hooks::<ImmutableCount>()
            .on_discard(|mut world, context| {
                let value = world.get::<ImmutableCount>(context.entity).unwrap().0;
                world.resource_mut::<Hooks>().0.push(("discard", value));
            })
            .on_insert(|mut world, context| {
                let value = world.get::<ImmutableCount>(context.entity).unwrap().0;
                world.resource_mut::<Hooks>().0.push(("insert", value));
            });
        let entity = world.spawn(ImmutableCount(2)).id();
        world.resource_mut::<Hooks>().0.clear();
        let result = mutate_component(&mut world, entity, |count: &mut ImmutableCount| {
            count.0 += 1;
            count.0
        });
        assert_eq!(result.unwrap(), Some(3));
        assert_eq!(world.get::<ImmutableCount>(entity).unwrap().0, 3);
        assert_eq!(world.resource::<Hooks>().0, [("discard", 2), ("insert", 3)]);
    }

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
