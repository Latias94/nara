use std::any::TypeId;

use nara_ecs::{Resource, World, bevy_ecs::world::DeferredWorld, lifecycle::HookContext};

use crate::{AssetHandleId, AssetServer, AssetState, AssetStateTable};

pub(crate) trait PublicationStates {
    fn publication_state(&self, id: AssetHandleId) -> Option<&AssetState>;
}

impl<E> PublicationStates for AssetStateTable<E> {
    fn publication_state(&self, id: AssetHandleId) -> Option<&AssetState> {
        self.state(id)
    }
}

type ReadState = fn(&World, AssetHandleId) -> Option<&AssetState>;

/// Borrows the live asset identities and publication states from a world.
#[derive(Default, Resource)]
pub struct AssetWorldView {
    identities: Option<fn(&World) -> Option<&AssetServer>>,
    states: Vec<(TypeId, ReadState)>,
}

impl AssetWorldView {
    /// Registers a resource that owns core identities. Attach this to its ECS add hook.
    pub fn register_server<R: Resource + AsRef<AssetServer>>(
        mut world: DeferredWorld,
        _: HookContext,
    ) {
        if let Some(mut view) = world.get_resource_mut::<Self>() {
            view.identities = Some(Self::read_server::<R>);
        } else {
            world.commands().queue(|world: &mut World| {
                world.init_resource::<Self>();
                world.resource_mut::<Self>().identities = Some(Self::read_server::<R>);
            });
        }
    }

    fn read_server<R: Resource + AsRef<AssetServer>>(world: &World) -> Option<&AssetServer> {
        world.get_resource::<R>().map(AsRef::as_ref)
    }

    pub(crate) fn register_states<R: Resource + PublicationStates>(
        mut world: DeferredWorld,
        _: HookContext,
    ) {
        let reader: ReadState = |world, id| world.get_resource::<R>()?.publication_state(id);
        let id = TypeId::of::<R>();
        if let Some(view) = world.get_resource::<Self>()
            && view.states.iter().any(|(key, _)| *key == id)
        {
            return;
        }
        world.commands().queue(move |world: &mut World| {
            world.init_resource::<Self>();
            let mut view = world.resource_mut::<Self>();
            if !view.states.iter().any(|(key, _)| *key == id) {
                view.states.push((id, reader));
            }
        });
    }

    /// The current identity index, including resource replacements and removals.
    pub fn server(world: &World) -> Option<&AssetServer> {
        world
            .get_resource::<Self>()
            .and_then(|view| (view.identities?)(world))
            .or_else(|| world.get_resource::<AssetServer>())
    }

    /// The current publication state independently of the resource's typed load error.
    pub fn state<T: 'static>(world: &World, id: AssetHandleId) -> Option<&AssetState> {
        world
            .get_resource::<Self>()?
            .states
            .iter()
            .rev()
            .filter_map(|(_, read)| read(world, id))
            // An unpublished state must still hide the value when both tables are present.
            .min_by_key(|state| state.usable_version_for::<T>().is_some())
    }
}
