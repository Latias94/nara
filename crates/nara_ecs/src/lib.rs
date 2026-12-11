//! Native Bevy ECS types with Nara's selected authoring surface.
//!
//! Use the crate root or [`prelude`] for ordinary components, resources, queries, messages,
//! commands and system composition. The six selected derives resolve a direct `nara` or
//! `nara_ecs` dependency, including renamed dependencies, without requiring a direct Bevy
//! dependency.
//!
//! [`bevy_ecs`] exposes the complete substrate for advanced integration. Its API follows the
//! bound Bevy version; upstream derives outside the selected six do not receive Nara's dependency
//! resolution guarantee. All re-exported runtime types are the original Bevy types.

// The explicit type list is separate so facade derives can shadow the upstream macros while
// retaining the traits with the same names.
mod authoring {
    pub use crate::{SystemResult, conditions::*};
    pub use bevy_ecs::{
        bundle::Bundle,
        change_detection::{DetectChanges, DetectChangesMut, Mut, Ref},
        component::Component,
        entity::Entity,
        error::Result as EcsResult,
        hierarchy::{ChildOf, Children},
        message::{Message, MessageReader, MessageWriter, Messages},
        query::{Added, AnyOf, Changed, Has, Or, QueryState, With, Without},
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

/// Bundles and their facade-aware derive.
pub mod bundle {
    pub use crate::Bundle;
}

/// Buffered messages. The upstream derive resolves `bevy_ecs` in the caller's scope.
/// With only the facade prelude, implement the marker trait directly.
///
/// ```
/// use nara_ecs::prelude::*;
///
/// struct Jump;
/// impl Message for Jump {}
/// ```
///
/// To use the derive with a facade dependency, import the Bevy crate re-export in that module.
///
/// ```
/// use nara_ecs::{bevy_ecs, prelude::*};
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
    pub use nara_ecs_derive::{Bundle, Component, Resource, ScheduleLabel, SystemParam, SystemSet};
}

#[cfg(test)]
mod tests {
    use super::prelude::*;

    #[derive(Message)]
    struct Hit(u32);

    #[derive(Resource, Default)]
    struct Total(u32);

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
