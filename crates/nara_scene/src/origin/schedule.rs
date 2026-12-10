use std::any::TypeId;

use bevy_ecs::{
    change_detection::{CheckChangeTicks, Mut, Tick},
    entity_disabling::DefaultQueryFilters,
    schedule::{ApplyDeferred, ConditionWithAccess, InternedSystemSet, SystemWithAccess},
    system::{
        IntoSystem, ReadOnlySystem, RunSystemError, System, SystemAccess, SystemIn,
        SystemStateFlags,
    },
    utils::prelude::DebugName,
    world::{DeferredWorld, World, unsafe_world_cell::UnsafeWorldCell},
};
use nara_app::PluginError;

use super::{SPATIAL_3D_PLUGIN_ID, WorldOriginRebase};

pub(super) fn include_disabled_entities(world: &mut World) -> Result<(), PluginError> {
    world
        .try_schedule_scope(WorldOriginRebase, |_, schedule| {
            let graph = schedule.graph_mut();
            let keys: Vec<_> = graph.systems.iter().map(|(key, _, _)| key).collect();
            for key in keys {
                let node = &mut graph.systems[key];
                if node.access().is_none() && node.system_type() != TypeId::of::<ApplyDeferred>() {
                    let placeholder =
                        SystemWithAccess::new(Box::new(IntoSystem::into_system(|| ())));
                    let system = std::mem::replace(node, placeholder);
                    *node = SystemWithAccess::new(Box::new(AllEntities(Box::new(system))));
                }
                include_conditions(graph.systems.get_conditions_mut(key).map(Vec::as_mut_slice));
            }
            let keys: Vec<_> = graph.system_sets.iter().map(|(key, _, _)| key).collect();
            for key in keys {
                include_conditions(
                    graph
                        .system_sets
                        .get_conditions_mut(key)
                        .map(Vec::as_mut_slice),
                );
            }
        })
        .map_err(|error| PluginError::SetupFailed {
            plugin: SPATIAL_3D_PLUGIN_ID,
            message: error.to_string(),
        })
}

fn include_conditions(conditions: Option<&mut [ConditionWithAccess]>) {
    if let Some(conditions) = conditions {
        for condition in conditions {
            let placeholder = Box::new(IntoSystem::into_system(|| false));
            let system = std::mem::replace(&mut condition.condition, placeholder);
            condition.condition = Box::new(AllEntities(system));
        }
    }
}

/// Changes query construction only. The app still owns schedule initialization and fault handling.
struct AllEntities<S: ?Sized>(Box<S>);

impl<S: System + ?Sized> System for AllEntities<S> {
    type In = S::In;
    type Out = S::Out;

    fn name(&self) -> DebugName {
        self.0.name()
    }

    fn system_type(&self) -> TypeId {
        self.0.system_type()
    }

    fn flags(&self) -> SystemStateFlags {
        self.0.flags()
    }

    unsafe fn run_unsafe(
        &mut self,
        input: SystemIn<'_, Self>,
        world: UnsafeWorldCell,
    ) -> Result<Self::Out, RunSystemError> {
        // SAFETY: The scheduler uses the access and flags returned by the inner system.
        unsafe { self.0.run_unsafe(input, world) }
    }

    fn apply_deferred(&mut self, world: &mut World) {
        self.0.apply_deferred(world);
    }

    fn queue_deferred(&mut self, world: DeferredWorld) {
        self.0.queue_deferred(world);
    }

    fn initialize(&mut self, world: &mut World) -> SystemAccess {
        if world.contains_resource::<DefaultQueryFilters>() {
            world.resource_scope(|world, _: Mut<DefaultQueryFilters>| self.0.initialize(world))
        } else {
            self.0.initialize(world)
        }
    }

    fn check_change_tick(&mut self, check: CheckChangeTicks) {
        self.0.check_change_tick(check);
    }

    fn default_system_sets(&self) -> Vec<InternedSystemSet> {
        self.0.default_system_sets()
    }

    fn get_last_run(&self) -> Tick {
        self.0.get_last_run()
    }

    fn set_last_run(&mut self, tick: Tick) {
        self.0.set_last_run(tick);
    }
}

// SAFETY: Only initialization changes, and the inner system is read-only.
unsafe impl<S: ReadOnlySystem + ?Sized> ReadOnlySystem for AllEntities<S> {}
