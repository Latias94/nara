use std::sync::atomic::{AtomicU64, Ordering};

use nara_app::SimClock;
use nara_ecs::bevy_ecs::{component::Mutable, lifecycle::HookContext, world::DeferredWorld};
use nara_ecs::{Component, Entity, Message, Messages, World};

use super::{TweenCore, TweenSequence, Tweens};
use crate::PropertyAnimationError;

/// Identity of one tween run. Restarting a tween assigns a new ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TweenId(u64);

impl TweenId {
    fn allocate() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(
            NEXT.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
                .expect("tween IDs exhausted"),
        )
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

pub(super) struct TweenLife {
    pub id: TweenId,
    pub ended: bool,
    pub cancellations: Vec<Cancellation>,
}

impl TweenLife {
    pub(super) fn new() -> Self {
        Self {
            id: TweenId::allocate(),
            ended: false,
            cancellations: Vec::new(),
        }
    }

    pub(super) fn cancel(&mut self, clock: SimClock) {
        if !self.ended {
            self.ended = true;
            self.cancellations.push((self.id, clock));
        }
    }

    pub(super) fn restart(&mut self, clock: SimClock) {
        self.cancel(clock);
        self.id = TweenId::allocate();
        self.ended = false;
    }

    pub(super) fn finish(&mut self, entity: Entity, clock: SimClock) -> TweenEvent {
        self.ended = true;
        TweenEvent::Completed {
            id: self.id,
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
            id: self.id,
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

fn write_cancellations(
    messages: &mut Messages<TweenEvent>,
    entity: Entity,
    cancellations: Vec<Cancellation>,
) {
    messages.write_batch(
        cancellations
            .into_iter()
            .map(|(id, clock)| TweenEvent::Cancelled { id, entity, clock }),
    );
}

pub(super) fn publish_cancellations(
    world: &mut World,
    entity: Entity,
    cancellations: Vec<Cancellation>,
) {
    if !cancellations.is_empty() {
        write_cancellations(&mut world.resource_mut(), entity, cancellations);
    }
}

pub(super) fn discard_single<T: SingleTween>(mut world: DeferredWorld, context: HookContext) {
    let cancellations = if let Some(mut tween) = world.get_mut::<T>(context.entity) {
        let clock = tween.clock();
        let life = &mut tween.core_mut().life;
        life.cancel(clock);
        std::mem::take(&mut life.cancellations)
    } else {
        return;
    };
    if let Some(mut messages) = world.get_resource_mut::<Messages<TweenEvent>>() {
        write_cancellations(&mut messages, context.entity, cancellations);
    }
}

pub(super) fn discard_concurrent(mut world: DeferredWorld, context: HookContext) {
    let cancellations = if let Some(mut tweens) = world.get_mut::<Tweens>(context.entity) {
        tweens.cancel_slots();
        std::mem::take(&mut tweens.cancellations)
    } else {
        return;
    };
    if let Some(mut messages) = world.get_resource_mut::<Messages<TweenEvent>>() {
        write_cancellations(&mut messages, context.entity, cancellations);
    }
}

pub(super) fn discard_sequence(mut world: DeferredWorld, context: HookContext) {
    let cancellations = if let Some(mut sequence) = world.get_mut::<TweenSequence>(context.entity) {
        sequence.cancel();
        std::mem::take(&mut sequence.life.cancellations)
    } else {
        return;
    };
    if let Some(mut messages) = world.get_resource_mut::<Messages<TweenEvent>>() {
        write_cancellations(&mut messages, context.entity, cancellations);
    }
}
