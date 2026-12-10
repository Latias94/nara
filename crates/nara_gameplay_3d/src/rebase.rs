use nara_ecs::{
    QueryState, World,
    bevy_ecs::{
        entity_disabling::DefaultQueryFilters,
        query::{FilteredAccess, QueryBuilder, QueryData, QueryFilter},
    },
};

/// Build a barrier query that includes entities with any registered disabling component.
pub(crate) fn rebase_query<Data: QueryData, Filter: QueryFilter>(
    world: &mut World,
) -> QueryState<Data, Filter> {
    let mut access = FilteredAccess::default();
    if let Some(filters) = world.get_resource::<DefaultQueryFilters>() {
        for component in filters.disabling_ids() {
            access.access_mut().add_archetypal(component);
        }
    }
    let mut query = QueryBuilder::<Data, Filter>::new(world);
    query.extend_access(access);
    query.build()
}
