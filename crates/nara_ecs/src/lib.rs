//! Native Bevy ECS types with Nara's selected authoring surface.
//!
//! Use the crate root or [`prelude`] for ordinary components, resources, queries, events,
//! messages, commands and system composition. The selected derives resolve a direct `nara` or
//! `nara_ecs` dependency, including renamed dependencies, without requiring a direct Bevy
//! dependency.
//!
//! [`bevy_ecs`] exposes the complete substrate for advanced integration. Its API follows the
//! bound Bevy version; upstream derives not re-exported here do not receive Nara's dependency
//! resolution guarantee. All re-exported runtime types are the original Bevy types.

// The explicit type list is separate so facade derives can shadow the upstream macros while
// retaining the traits with the same names.
mod authoring {
    pub use crate::{SystemResult, conditions::*, query_including_disabled};
    pub use bevy_ecs::{
        bundle::Bundle,
        change_detection::{DetectChanges, DetectChangesMut, Mut, Ref},
        component::Component,
        entity::Entity,
        entity_disabling::Disabled,
        error::Result as EcsResult,
        event::{EntityEvent, Event},
        hierarchy::{ChildOf, Children},
        message::{Message, MessageReader, MessageWriter, Messages},
        observer::On,
        query::{Added, Allow, AnyOf, Changed, Has, Or, QueryState, With, Without},
        resource::Resource,
        schedule::{
            IntoScheduleConfigs, IntoSystemSet, Schedule, ScheduleLabel, SystemCondition, SystemSet,
        },
        system::{
            Command, Commands, EntityCommand, EntityCommands, In, IntoSystem, Local, NonSend,
            NonSendMut, ParamSet, Populated, Query, Res, ResMut, Single, SystemParam,
        },
        world::{EntityMut, EntityRef, EntityWorldMut, FromWorld, World},
    };
}

pub use prelude::*;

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

use bevy_ecs::{
    entity_disabling::DefaultQueryFilters,
    query::{QueryData, QueryFilter},
};

/// Creates a query that includes entities with built-in or custom disabling components.
///
/// The returned state uses the explicit filter `F`. Other queries retain the world's default
/// filters. Use [`Allow`] to include one disabling component in a system query.
pub fn query_including_disabled<D: QueryData, F: QueryFilter>(
    world: &mut World,
) -> QueryState<D, F> {
    world
        .try_resource_scope::<DefaultQueryFilters, _>(|world, _| world.query_filtered())
        .unwrap_or_else(|| world.query_filtered())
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
    pub use crate::{Message, MessageReader, MessageWriter, Messages};
}

/// Errors and results for fallible systems and commands.
pub mod error {
    pub use bevy_ecs::error::{BevyError, Result};
}

/// Common run conditions for scheduling systems.
pub mod conditions {
    pub use bevy_ecs::schedule::common_conditions::{
        not, resource_added, resource_changed, resource_exists, resource_removed,
    };
}

/// Common system authoring types, traits and the facade-aware parameter derive.
pub mod system {
    pub use crate::{
        Command, Commands, EcsResult, EntityCommand, EntityCommands, In, IntoSystem, Local,
        NonSend, NonSendMut, ParamSet, Populated, Query, Res, ResMut, Single, SystemParam,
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
        #[event_target]
        recipient: Entity,
        points: u32,
    }

    #[derive(Resource, Default)]
    struct Total(u32);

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
                total.0 += award.event().points;
            })
            .id();

        world.trigger(Award(2_u32));
        let other = world.spawn_empty().id();
        world.trigger(AwardTarget {
            recipient: other,
            points: 100,
        });
        world.trigger(AwardTarget {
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
