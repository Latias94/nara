use crate::{SimClock, TweenId};
use nara_ecs::{Entity, Resource, World};

/// Identifies the writer of a transient material override. A later writer can take
/// ownership of one field without losing the entity's authored value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MaterialAnimationSource {
    Clip(Entity),
    Graph(Entity),
    Timeline(Entity),
    Tween(Entity, TweenId),
}

type Release = fn(&mut World, MaterialAnimationSource, &dyn Fn(Entity, &str) -> bool);

/// Renderer hook for returning fields to their authored bindings at end of playback.
#[derive(Resource)]
pub struct MaterialAnimationScope {
    current: Option<(MaterialAnimationSource, SimClock)>,
    release: Release,
}

impl MaterialAnimationScope {
    pub fn new(release: Release) -> Self {
        Self {
            current: None,
            release,
        }
    }

    pub fn current(world: &World) -> Option<(MaterialAnimationSource, SimClock)> {
        world.get_resource::<Self>()?.current
    }
}

pub(crate) fn discard_clip(
    world: nara_ecs::bevy_ecs::world::DeferredWorld,
    context: nara_ecs::bevy_ecs::lifecycle::HookContext,
) {
    MaterialAnimationSource::Clip(context.entity).queue_release(world);
}

pub(crate) fn discard_graph(
    world: nara_ecs::bevy_ecs::world::DeferredWorld,
    context: nara_ecs::bevy_ecs::lifecycle::HookContext,
) {
    MaterialAnimationSource::Graph(context.entity).queue_release(world);
}

impl MaterialAnimationSource {
    fn queue_release(self, mut world: nara_ecs::bevy_ecs::world::DeferredWorld) {
        if world.contains_resource::<MaterialAnimationScope>() {
            world
                .commands()
                .queue(move |world: &mut World| self.release(world));
        }
    }

    pub(crate) fn during<T>(
        self,
        world: &mut World,
        clock: SimClock,
        write: impl FnOnce(&mut World) -> T,
    ) -> T {
        let Some(mut scope) = world.get_resource_mut::<MaterialAnimationScope>() else {
            return write(world);
        };
        let previous = scope.current.replace((self, clock));
        let result = write(world);
        if let Some(mut scope) = world.get_resource_mut::<MaterialAnimationScope>() {
            scope.current = previous;
        }
        result
    }

    pub(crate) fn release(self, world: &mut World) {
        if let Some(scope) = world.get_resource::<MaterialAnimationScope>() {
            (scope.release)(world, self, &|_, _| true);
        }
    }

    pub(crate) fn retain_fields(
        self,
        world: &mut World,
        fields: &std::collections::BTreeMap<Entity, std::collections::BTreeSet<String>>,
    ) {
        if let Some(scope) = world.get_resource::<MaterialAnimationScope>() {
            (scope.release)(world, self, &|entity, key| {
                !fields.get(&entity).is_some_and(|keys| keys.contains(key))
            });
        }
    }

    pub fn encode(self, out: &mut nara_app::FixedBytes<'_>) {
        match self {
            Self::Clip(entity) => {
                out.tag(0);
                out.entity(entity);
            }
            Self::Graph(entity) => {
                out.tag(1);
                out.entity(entity);
            }
            Self::Timeline(entity) => {
                out.tag(2);
                out.entity(entity);
            }
            Self::Tween(entity, id) => {
                out.tag(3);
                out.entity(entity);
                id.encode(out);
            }
        }
    }
}
