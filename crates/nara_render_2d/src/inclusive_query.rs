use nara_ecs::bevy_ecs::{
    change_detection::Tick,
    query::{QueryFilter, ReadOnlyQueryData},
    system::{
        ReadOnlySystemParam, SystemAccess, SystemMeta, SystemParam, SystemParamValidationError,
    },
    world::unsafe_world_cell::UnsafeWorldCell,
};
use nara_ecs::{Query, QueryState, World, query_including_disabled};

pub(crate) struct InclusiveQuery<'w, 's, D: ReadOnlyQueryData, F: QueryFilter = ()>(
    pub(crate) Query<'w, 's, D, F>,
);

// SAFETY: Query registers and checks access for the inclusive state used for every fetch.
unsafe impl<D: ReadOnlyQueryData + 'static, F: QueryFilter + 'static> SystemParam
    for InclusiveQuery<'_, '_, D, F>
{
    type State = QueryState<D, F>;
    type Item<'w, 's> = InclusiveQuery<'w, 's, D, F>;

    fn init_state(world: &mut World) -> Self::State {
        query_including_disabled(world)
    }

    fn init_access(
        state: &Self::State,
        meta: &mut SystemMeta,
        access: &mut SystemAccess,
        world: &mut World,
    ) {
        Query::<D, F>::init_access(state, meta, access, world);
    }

    unsafe fn get_param<'w, 's>(
        state: &'s mut Self::State,
        meta: &SystemMeta,
        world: UnsafeWorldCell<'w>,
        tick: Tick,
    ) -> Result<Self::Item<'w, 's>, SystemParamValidationError> {
        // SAFETY: The caller provides the access registered for this query state.
        unsafe { Query::<D, F>::get_param(state, meta, world, tick) }.map(InclusiveQuery)
    }
}

// SAFETY: Both the data and filter delegate to the read-only Query implementation.
unsafe impl<D: ReadOnlyQueryData + 'static, F: QueryFilter + 'static> ReadOnlySystemParam
    for InclusiveQuery<'_, '_, D, F>
{
}
