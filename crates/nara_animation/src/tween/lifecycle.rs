use nara_app::SimClock;
use nara_ecs::bevy_ecs::{component::Mutable, lifecycle::HookContext, world::DeferredWorld};
use nara_ecs::{Component, Entity, Message, Resource, World};

use super::{TweenCore, TweenSequence, Tweens};
use crate::{AnimationIds, ClockDeltas, PropertyAnimationError};

/// Identity of one tween run. Restarting a tween assigns a new ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TweenId(pub(super) SimClock, pub(super) u64);

impl TweenId {
    pub(crate) fn encode(self, out: &mut nara_app::FixedBytes<'_>) {
        out.tag(self.0 as u8);
        out.u64(self.1);
    }

    pub(super) fn allocate(ids: &mut AnimationIds, clock: SimClock) -> Self {
        let last = &mut ids.tween[clock as usize];
        *last = last.checked_add(1).expect("tween IDs exhausted");
        Self(clock, *last)
    }
}

/// A terminal outcome for an independent tween or an entire sequence.
#[derive(Clone, Debug, PartialEq, Eq, Message)]
pub enum TweenEvent {
    Completed {
        id: TweenId,
        entity: Entity,
        clock: SimClock,
    },
    Cancelled {
        id: TweenId,
        entity: Entity,
        clock: SimClock,
    },
    Failed {
        id: TweenId,
        entity: Entity,
        clock: SimClock,
        error: PropertyAnimationError,
    },
}

pub(super) type Cancellation = (TweenId, SimClock);

#[derive(Resource, Clone, Default)]
pub(super) struct DiscardedTweens(
    pub(super) Vec<(nara_scene_data::EntityOrderKey, Entity, Cancellation)>,
    Vec<(nara_scene_data::EntityOrderKey, Entity, Cancellation)>,
);

#[derive(Clone, PartialEq)]
pub(super) struct TweenLife {
    pub id: Option<TweenId>,
    pub ended: bool,
    pub cancellations: Vec<Cancellation>,
}

impl TweenLife {
    pub(super) fn new() -> Self {
        Self {
            id: None,
            ended: false,
            cancellations: Vec::new(),
        }
    }

    pub(super) fn clock(&self, configured: SimClock) -> SimClock {
        self.id.map_or(configured, |id| id.0)
    }

    // A stopped tween can be inserted as a new slot with a different clock. Its
    // queued cancellation still belongs to the allocated run.
    pub(super) fn slot_clock(&self, configured: SimClock) -> SimClock {
        if self.ended {
            configured
        } else {
            self.clock(configured)
        }
    }

    pub(super) fn cancel(&mut self) {
        if !self.ended {
            self.ended = true;
            if let Some(id) = self.id {
                self.cancellations.push((id, id.0));
            }
        }
    }

    pub(super) fn restart(&mut self) {
        self.cancel();
        self.id = None;
        self.ended = false;
    }

    pub(super) fn finish(&mut self, entity: Entity, clock: SimClock) -> TweenEvent {
        self.ended = true;
        TweenEvent::Completed {
            id: self.id.expect("scheduled tween has an ID"),
            entity,
            clock,
        }
    }

    pub(super) fn fail(
        &mut self,
        entity: Entity,
        clock: SimClock,
        error: PropertyAnimationError,
    ) -> TweenEvent {
        self.ended = true;
        TweenEvent::Failed {
            id: self.id.expect("scheduled tween has an ID"),
            entity,
            clock,
            error,
        }
    }
}

pub(super) trait SingleTween: Component<Mutability = Mutable> {
    fn clock(&self) -> SimClock;
    fn core_mut(&mut self) -> &mut TweenCore;
}

pub(super) fn take_cancellations(
    cancellations: &mut Vec<Cancellation>,
    deltas: ClockDeltas,
) -> Vec<Cancellation> {
    cancellations
        .extract_if(.., |&mut (_, clock)| deltas.get(clock).is_some())
        .collect()
}

pub(super) fn publish_cancellations(
    world: &mut World,
    entity: Entity,
    cancellations: Vec<Cancellation>,
) {
    for (id, clock) in cancellations {
        crate::MaterialAnimationSource::Tween(entity, id).release(world);
        crate::events::emit(world, clock, TweenEvent::Cancelled { id, entity, clock });
    }
}

pub(super) fn publish_discarded(world: &mut World, deltas: ClockDeltas) {
    let mut queue = world.resource_mut::<DiscardedTweens>();
    let mut ready = std::mem::take(&mut queue.1);
    ready.extend(
        queue
            .0
            .extract_if(.., |&mut (_, _, (_, clock))| deltas.get(clock).is_some()),
    );
    ready.sort_unstable_by_key(|&(order, _, (id, _))| (order, id.0 as u8, id.1));
    for (_, entity, (id, clock)) in ready.drain(..) {
        crate::MaterialAnimationSource::Tween(entity, id).release(world);
        crate::events::emit(world, clock, TweenEvent::Cancelled { id, entity, clock });
    }
    world.resource_mut::<DiscardedTweens>().1 = ready;
}

fn queue_discarded(world: &mut DeferredWorld, entity: Entity, cancellations: Vec<Cancellation>) {
    let order = nara_scene_data::EntityOrderKey::new(entity, world.get(entity));
    if let Some(mut queue) = world.get_resource_mut::<DiscardedTweens>() {
        queue.0.extend(
            cancellations
                .into_iter()
                .map(|event| (order, entity, event)),
        );
    }
}

pub(super) fn discard_single<T: SingleTween>(mut world: DeferredWorld, context: HookContext) {
    let cancellations = if let Some(mut tween) = world.get_mut::<T>(context.entity) {
        let life = &mut tween.core_mut().life;
        life.cancel();
        std::mem::take(&mut life.cancellations)
    } else {
        return;
    };
    queue_discarded(&mut world, context.entity, cancellations);
}

pub(super) fn discard_concurrent(mut world: DeferredWorld, context: HookContext) {
    let cancellations = if let Some(mut tweens) = world.get_mut::<Tweens>(context.entity) {
        tweens.cancel_slots();
        std::mem::take(&mut tweens.cancellations)
    } else {
        return;
    };
    queue_discarded(&mut world, context.entity, cancellations);
}

pub(super) fn discard_sequence(mut world: DeferredWorld, context: HookContext) {
    let cancellations = if let Some(mut sequence) = world.get_mut::<TweenSequence>(context.entity) {
        sequence.cancel();
        std::mem::take(&mut sequence.life.cancellations)
    } else {
        return;
    };
    queue_discarded(&mut world, context.entity, cancellations);
}
