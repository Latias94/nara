//! Native Bevy ECS types with Nara's selected authoring surface.
//!
//! Use the crate root or [`prelude`] for ordinary components, resources, queries, events,
//! messages, commands and system composition. The selected derives resolve a direct `nara` or
//! `nara_ecs` dependency, including renamed dependencies, without requiring a direct Bevy
//! dependency. If both are declared, derives prefer `nara`. Use
//! `#[nara_ecs(crate = "::renamed_ecs")]` to select a different path to the ECS facade.
//! Unquoted module paths such as `#[nara_ecs(crate = ::renamed_ecs)]` work too.
//!
//! [`bevy_ecs`] exposes the complete substrate for advanced integration. Its API follows the
//! bound Bevy version; upstream derives not re-exported here do not receive Nara's dependency
//! resolution guarantee. All re-exported runtime types are the original Bevy types.

// The explicit type list is separate so facade derives can shadow the upstream macros while
// retaining the traits with the same names.
mod authoring {
    pub use crate::{
        SystemResult, cached_query::CachedQuery, conditions::*, query_including_disabled,
    };
    pub use bevy_ecs::{
        bundle::Bundle,
        change_detection::{DetectChanges, DetectChangesMut, Mut, Ref},
        children,
        component::Component,
        entity::{Entity, EntityHashMap, EntityHashSet},
        entity_disabling::Disabled,
        error::{BevyError, Result as EcsResult},
        event::{EntityEvent, Event},
        hierarchy::{ChildOf, Children},
        lifecycle::RemovedComponents,
        message::{Message, MessageCursor, MessageReader, MessageWriter, Messages},
        observer::On,
        query::{Added, Allow, AnyOf, Changed, Has, Or, QueryState, With, Without},
        related,
        resource::Resource,
        schedule::{
            IntoScheduleConfigs, IntoSystemSet, Schedule, ScheduleLabel, SystemCondition, SystemSet,
        },
        spawn::SpawnRelated,
        system::{
            Command, Commands, EntityCommand, EntityCommands, In, InMut, InRef, IntoSystem, Local,
            NonSend, NonSendMut, ParamSet, Populated, Query, Res, ResMut, Single, SystemParam,
        },
        world::{EntityMut, EntityRef, EntityWorldMut, FromWorld, World},
    };
}

mod cached_query;
mod mutate;

pub use mutate::mutate_component;
pub use prelude::*;

/// Component hooks and lifecycle patterns for observers such as `On<Add<Player>>`.
/// Bevy calls the pre-replacement (including removal) pattern `Discard`.
///
/// ```compile_fail,E0432
/// use nara_ecs::lifecycle::Replace;
/// ```
pub mod lifecycle {
    pub use bevy_ecs::lifecycle::{
        Add, ComponentHooks, Despawn, Discard, HookContext, Insert, Remove,
    };
}

/// Relationship components and their inverse collections.
///
/// ```
/// use nara_ecs::prelude::*;
/// #[derive(Component)] struct Parent;
/// #[derive(Component)] struct ChildA;
/// #[derive(Component)] struct ChildB;
/// let mut world = World::new();
/// let parent = world.spawn((Parent, children![ChildA, ChildB])).id();
/// assert_eq!(world.get::<Children>(parent).unwrap().len(), 2);
/// ```
pub mod relationship {
    pub use bevy_ecs::{
        children, related,
        relationship::{Relationship, RelationshipTarget},
        spawn::SpawnRelated,
    };
}

/// The return type of a fallible system or command.
pub type SystemResult<T = ()> = bevy_ecs::error::Result<T>;

/// The complete Bevy ECS substrate, coupled to the version selected by Nara.
///
/// Use this path for component metadata, custom parameter implementations, observers,
/// raw scheduling configuration and other advanced integration. Upgrades can require upstream
/// API migrations even when the selected Nara authoring imports remain unchanged.
///
/// The complete substrate has one explicit public name:
///
/// ```compile_fail,E0432
/// use nara_ecs::upstream;
/// ```
pub use bevy_ecs;

extern crate self as nara_ecs;

use bevy_ecs::{
    entity_disabling::DefaultQueryFilters,
    query::{FilteredAccess, QueryBuilder, QueryData, QueryFilter},
};

/// Creates a query that includes entities with built-in or custom disabling components.
///
/// The returned state uses the explicit filter `F`. Other queries retain the world's default
/// filters. Use [`Allow`] to include one disabling component in a system query.
pub fn query_including_disabled<D: QueryData, F: QueryFilter>(
    world: &mut World,
) -> QueryState<D, F> {
    let mut builder = QueryBuilder::<D, F>::new(world);
    if let Some(filters) = builder.world().get_resource::<DefaultQueryFilters>() {
        let mut access = FilteredAccess::default();
        for id in filters.disabling_ids() {
            access.access_mut().add_archetypal(id);
        }
        builder.extend_access(access);
    }
    builder.build()
}

/// Read-only query parameter that includes entities with built-in or custom disabling components
/// registered in [`DefaultQueryFilters`] when the system parameter state initializes.
pub struct InclusiveQuery<'w, 's, D: bevy_ecs::query::ReadOnlyQueryData, F: QueryFilter = ()>(
    pub Query<'w, 's, D, F>,
);

impl<'w, 's, D: bevy_ecs::query::ReadOnlyQueryData, F: QueryFilter> std::ops::Deref
    for InclusiveQuery<'w, 's, D, F>
{
    type Target = Query<'w, 's, D, F>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<'w, 's, D: bevy_ecs::query::ReadOnlyQueryData, F: QueryFilter> std::ops::DerefMut
    for InclusiveQuery<'w, 's, D, F>
{
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

// SAFETY: Query registers and checks access for the inclusive QueryState used for every fetch.
unsafe impl<D: bevy_ecs::query::ReadOnlyQueryData + 'static, F: QueryFilter + 'static>
    bevy_ecs::system::SystemParam for InclusiveQuery<'_, '_, D, F>
{
    type State = QueryState<D, F>;
    type Item<'w, 's> = InclusiveQuery<'w, 's, D, F>;

    fn init_state(world: &mut World) -> Self::State {
        query_including_disabled(world)
    }

    fn init_access(
        state: &Self::State,
        meta: &mut bevy_ecs::system::SystemMeta,
        access: &mut bevy_ecs::system::SystemAccess,
        world: &mut World,
    ) {
        Query::<D, F>::init_access(state, meta, access, world);
    }

    unsafe fn get_param<'w, 's>(
        state: &'s mut Self::State,
        meta: &bevy_ecs::system::SystemMeta,
        world: bevy_ecs::world::unsafe_world_cell::UnsafeWorldCell<'w>,
        tick: bevy_ecs::change_detection::Tick,
    ) -> Result<Self::Item<'w, 's>, bevy_ecs::system::SystemParamValidationError> {
        // SAFETY: The caller provides the access registered for this query state.
        unsafe { Query::<D, F>::get_param(state, meta, world, tick) }.map(InclusiveQuery)
    }
}

// SAFETY: Both the data and filter delegate to the read-only Query implementation.
unsafe impl<D: bevy_ecs::query::ReadOnlyQueryData + 'static, F: QueryFilter + 'static>
    bevy_ecs::system::ReadOnlySystemParam for InclusiveQuery<'_, '_, D, F>
{
}

/// Bundles and their facade-aware derive.
pub mod bundle {
    pub use crate::Bundle;
}

/// Buffered messages and their facade-aware derive.
///
/// ```
/// use nara_ecs::prelude::*;
///
/// #[derive(Message)]
/// struct Jump;
/// ```
pub mod message {
    pub use crate::{Message, MessageCursor, MessageReader, MessageWriter, Messages};
}

/// Errors and results for fallible systems and commands.
pub mod error {
    pub use bevy_ecs::error::{BevyError, Result};
}

/// Common run conditions for scheduling systems.
pub mod conditions {
    pub use bevy_ecs::schedule::common_conditions::{
        any_match_filter, any_with_component, not, on_message, resource_added, resource_changed,
        resource_equals, resource_exists, resource_exists_and_changed, resource_removed,
    };
}

/// Common system authoring types, traits and the facade-aware parameter derive.
pub mod system {
    pub use crate::{
        Command, Commands, EcsResult, EntityCommand, EntityCommands, In, InMut, InRef, IntoSystem,
        Local, NonSend, NonSendMut, ParamSet, Populated, Query, Res, ResMut, Single, SystemParam,
        SystemResult,
    };
}

/// Ordinary schedule composition and facade-aware label derives.
pub mod schedule {
    pub use crate::{
        IntoScheduleConfigs, IntoSystemSet, Schedule, ScheduleLabel, SystemCondition, SystemSet,
        conditions::{self, *},
    };
}

/// Nara's maintained ordinary ECS authoring surface.
///
/// This is an explicit selection, independent of additions to Bevy's prelude. Advanced substrate
/// APIs remain available through [`crate::bevy_ecs`].
pub mod prelude {
    pub use crate::authoring::*;
    pub use nara_ecs_derive::{
        Bundle, Component, EntityEvent, Event, Message, Resource, ScheduleLabel, SystemParam,
        SystemSet,
    };
}

#[cfg(test)]
mod tests {
    use super::prelude::*;

    #[derive(Message)]
    struct Hit(u32);

    #[derive(Event)]
    struct Award<T>(T);

    #[derive(EntityEvent)]
    struct AwardTarget {
        entity: Entity,
        #[event_target]
        recipient: Entity,
        points: u32,
    }

    #[derive(Resource, Default)]
    struct Total(u32);

    #[derive(Component, Default)]
    struct Alive;

    #[derive(Component)]
    #[require(Alive)]
    struct Player;

    #[test]
    fn prelude_spawns_linked_children_in_declaration_order() {
        #[derive(Component)]
        struct Parent;
        #[derive(Component)]
        struct ChildA;
        #[derive(Component)]
        struct ChildB;

        let mut world = World::new();
        let parent = world.spawn((Parent, children![ChildA, ChildB])).id();
        let children = world.get::<Children>(parent).unwrap();
        assert_eq!(children.len(), 2);
        let (a, b) = (children[0], children[1]);
        assert!(world.get::<ChildA>(a).is_some());
        assert!(world.get::<ChildB>(b).is_some());
        assert_eq!(world.get::<ChildOf>(a).unwrap().parent(), parent);
        assert!(world.despawn(parent));
        assert!(world.get_entity(a).is_err() && world.get_entity(b).is_err());

        let other = world.spawn(related!(Children[ChildA])).id();
        assert_eq!(world.get::<Children>(other).unwrap().len(), 1);
        let single = world.spawn(Children::spawn_one(ChildB)).id();
        let child = world.get::<Children>(single).unwrap()[0];
        assert!(world.get::<ChildB>(child).is_some());
    }

    #[test]
    fn required_components_are_installed_by_both_batch_paths() {
        let mut world = World::new();
        let players: Vec<_> = world.spawn_batch([Player, Player]).collect();
        assert_eq!(players.len(), 2);
        assert!(players.iter().all(|&id| world.get::<Alive>(id).is_some()));
        world.commands().spawn_batch([Player, Player]);
        world.flush();
        let mut query = world.query_filtered::<Entity, (With<Player>, With<Alive>)>();
        assert_eq!(query.iter(&world).count(), 4);
    }

    #[test]
    fn add_observer_ignores_replacement() {
        use crate::lifecycle::Add;

        let mut world = World::new();
        world.init_resource::<Total>();
        world.add_observer(|_: On<Add<Player>>, mut total: ResMut<Total>| {
            total.0 += 1;
        });
        world.spawn(Player).insert(Player);
        assert_eq!(world.resource::<Total>().0, 1);
    }

    #[test]
    fn prelude_derives_events_for_global_and_targeted_observers() {
        let mut world = World::new();
        world.init_resource::<Total>();
        world.add_observer(|award: On<Award<u32>>, mut total: ResMut<Total>| {
            total.0 += award.event().0;
        });
        let recipient = world
            .spawn_empty()
            .observe(|award: On<AwardTarget>, mut total: ResMut<Total>| {
                assert_eq!(award.event().event_target(), award.event().recipient);
                assert_ne!(award.event().entity, award.event().recipient);
                total.0 += award.event().points;
            })
            .id();

        world.trigger(Award(2_u32));
        let other = world.spawn_empty().id();
        world.trigger(AwardTarget {
            entity: recipient,
            recipient: other,
            points: 100,
        });
        world.trigger(AwardTarget {
            entity: other,
            recipient,
            points: 5,
        });
        assert_eq!(world.resource::<Total>().0, 7);
    }

    #[test]
    fn query_can_include_builtin_and_custom_disabled_entities() {
        #[derive(Component)]
        struct Hidden;
        #[derive(Component)]
        struct Marker;

        let mut world = World::new();
        world.register_disabling_component::<Hidden>();
        world.spawn(Marker);
        world.spawn((Marker, Disabled));
        world.spawn((Marker, Hidden));
        world.spawn((Marker, Disabled, Hidden));
        world.spawn_empty();

        let mut query = query_including_disabled::<Entity, With<Marker>>(&mut world);
        assert_eq!(query.iter(&world).count(), 4);
        assert_eq!(world.query::<&Marker>().iter(&world).count(), 1);
        assert_eq!(
            world
                .query_filtered::<&Marker, Allow<Disabled>>()
                .iter(&world)
                .count(),
            2
        );
    }

    #[test]
    fn query_including_disabled_is_isolated_from_queued_queries() {
        #[derive(Component)]
        struct Hidden;
        #[derive(Resource)]
        struct NormalQuery(QueryState<Entity>);

        let mut world = World::new();
        world.register_disabling_component::<Hidden>();
        let visible = world.spawn_empty().id();
        let disabled = world.spawn(Disabled).id();
        let hidden = world.spawn(Hidden).id();
        world.commands().queue(|world: &mut World| {
            let query = world.query::<Entity>();
            world.insert_resource(NormalQuery(query));
        });

        let mut inclusive = query_including_disabled::<Entity, ()>(&mut world);
        world.flush();
        assert!(inclusive.get(&world, disabled).is_ok());
        assert!(inclusive.get(&world, hidden).is_ok());
        let NormalQuery(mut normal) = world.remove_resource::<NormalQuery>().unwrap();
        assert!(normal.get(&world, visible).is_ok());
        assert!(normal.get(&world, disabled).is_err());
        assert!(normal.get(&world, hidden).is_err());
    }

    #[test]
    fn event_derives_accept_static_borrowed_payloads() {
        #[derive(Event)]
        struct Notice<'a: 'static>(&'a str);

        #[derive(EntityEvent)]
        #[entity_event(propagate)]
        struct Targeted<'a: 'static, '__nara_event_trigger: 'static>(
            &'a str,
            #[event_target] Entity,
            &'__nara_event_trigger str,
        );

        let mut world = World::new();
        world.add_observer(|notice: On<Notice<'static>>| assert_eq!(notice.event().0, "global"));
        let target = world
            .spawn_empty()
            .observe(|notice: On<Targeted<'static, 'static>>| {
                assert_eq!(notice.event().0, "entity");
                assert_eq!(notice.event().2, "payload");
            })
            .id();
        world.trigger(Notice("global"));
        world.trigger(Targeted("entity", target, "payload"));
    }

    fn send_hit(mut messages: MessageWriter<Hit>) -> SystemResult {
        messages.write(Hit(12));
        Ok(())
    }

    fn count_hits(mut messages: MessageReader<Hit>, mut total: ResMut<Total>) -> EcsResult {
        total.0 += messages.read().map(|hit| hit.0).sum::<u32>();
        Ok(())
    }

    #[test]
    fn prelude_composes_messages_and_run_conditions() -> Result<(), Box<dyn std::error::Error>> {
        let mut world = World::new();
        world.init_resource::<Messages<Hit>>();
        let mut schedule = Schedule::default();
        schedule.add_systems(
            (
                send_hit.run_if(not(resource_exists::<Total>)),
                count_hits.run_if(resource_exists::<Total>),
            )
                .chain(),
        );
        schedule.run(&mut world);
        world.init_resource::<Total>();
        schedule.run(&mut world);
        schedule.run(&mut world);
        assert_eq!(world.resource::<Total>().0, 12);
        Ok(())
    }
}
