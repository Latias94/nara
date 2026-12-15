use bevy_ecs::{
    entity::Entity,
    query::{QueryFilter, QueryState, ReadOnlyQueryData},
    world::{World, WorldId},
};

/// Caches a read-only query for callers that extract from a shared `World` reference.
///
/// `Default` initializes lazily with [`QueryState::try_new`] on `&World`, as do accesses
/// after clearing the cache or switching worlds. All required components, including those
/// in filters such as `Without<T>` and `Or<(With<A>, With<B>)>`, must already be registered.
/// Otherwise the query returns no results and retries on the next access. Use
/// [`Self::new_in`] to register those components up front.
pub struct CachedQuery<D: ReadOnlyQueryData, F: QueryFilter = ()>(
    Option<(WorldId, QueryState<D, F>)>,
);

impl<D: ReadOnlyQueryData, F: QueryFilter> Default for CachedQuery<D, F> {
    fn default() -> Self {
        Self(None)
    }
}

impl<D: ReadOnlyQueryData, F: QueryFilter> CachedQuery<D, F> {
    /// Initializes the query and registers its data and filter components in this world.
    pub fn new_in(world: &mut World) -> Self {
        Self(Some((world.id(), QueryState::new(world))))
    }

    /// Rebuilds the query when extraction switches worlds.
    pub fn iter<'w, 's>(&'s mut self, world: &'w World) -> impl Iterator<Item = D::Item<'w, 's>> {
        self.state(world)
            .into_iter()
            .flat_map(move |state| state.iter_manual(world))
    }

    /// Returns a matching entity's data if the query can be initialized in this world.
    pub fn get<'w, 's>(&'s mut self, world: &'w World, entity: Entity) -> Option<D::Item<'w, 's>> {
        self.state(world)?.get_manual(world, entity).ok()
    }

    /// Returns the result when exactly one entity matches the query.
    pub fn single<'w, 's>(&'s mut self, world: &'w World) -> Option<D::Item<'w, 's>> {
        self.state(world)?.query_manual(world).single_inner().ok()
    }

    pub fn clear(&mut self) {
        self.0 = None;
    }

    fn state(&mut self, world: &World) -> Option<&QueryState<D, F>> {
        let id = world.id();
        match &mut self.0 {
            Some((cached, state)) if *cached == id => state.update_archetypes(world),
            slot => *slot = QueryState::try_new(world).map(|state| (id, state)),
        }
        self.0.as_ref().map(|(_, state)| state)
    }
}

#[cfg(test)]
mod tests {
    use crate::prelude::*;

    #[test]
    fn new_in_registers_without_filters_before_the_first_tag_is_spawned() {
        #[derive(Component)]
        struct Tag;

        let mut world = World::new();
        let untagged = world.spawn_empty().id();
        let mut lazy = CachedQuery::<Entity, Without<Tag>>::default();
        assert_eq!(lazy.iter(&world).next(), None);
        let mut query = CachedQuery::<Entity, Without<Tag>>::new_in(&mut world);
        assert_eq!(query.get(&world, untagged), Some(untagged));
        assert_eq!(lazy.get(&world, untagged), Some(untagged));
        let tagged = world.spawn(Tag).id();
        assert_eq!(query.get(&world, tagged), None);
    }

    #[test]
    fn filtered_queries_follow_new_archetypes_and_world_changes() {
        #[derive(Component)]
        struct Filter;

        let mut query = CachedQuery::<Entity, With<Filter>>::default();
        let mut world = World::new();
        let excluded = world.spawn_empty().id();
        assert_eq!(query.single(&world), None);

        let first = world.spawn(Filter).id();
        assert_eq!(query.single(&world), Some(first));
        assert_eq!(query.get(&world, excluded), None);
        assert_eq!(query.get(&world, first), Some(first));

        world.spawn(Filter);
        assert_eq!(query.single(&world), None);
        assert_eq!(query.iter(&world).count(), 2);

        let mut other = World::new();
        assert_eq!(query.single(&other), None);
        let entity = other.spawn(Filter).id();
        assert_eq!(query.single(&other), Some(entity));
        query.clear();
        assert_eq!(query.get(&other, entity), Some(entity));
    }
}
