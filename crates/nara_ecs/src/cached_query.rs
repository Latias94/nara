use bevy_ecs::{
    query::{QueryState, ReadOnlyQueryData},
    world::{World, WorldId},
};

/// Caches a read-only query for callers that extract from a shared `World` reference.
pub struct CachedQuery<D: ReadOnlyQueryData>(Option<(WorldId, QueryState<D>)>);

impl<D: ReadOnlyQueryData> Default for CachedQuery<D> {
    fn default() -> Self {
        Self(None)
    }
}

impl<D: ReadOnlyQueryData> CachedQuery<D> {
    /// Rebuilds the query when extraction switches worlds.
    pub fn iter<'w, 's>(&'s mut self, world: &'w World) -> impl Iterator<Item = D::Item<'w, 's>> {
        let id = world.id();
        match &mut self.0 {
            Some((cached, state)) if *cached == id => state.update_archetypes(world),
            slot => *slot = QueryState::try_new(world).map(|state| (id, state)),
        }
        self.0
            .iter()
            .flat_map(move |(_, state)| state.iter_manual(world))
    }
}
