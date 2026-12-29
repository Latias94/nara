use super::{
    ConcurrentSlot, Tween2d, Tween3d, TweenCore, TweenId, TweenLife, TweenRepeat, TweenSequence,
    Tweens,
};
use crate::{PropertyAnimationError, SimClock};

impl Tweens {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_2d(mut self, tween: Tween2d) -> Self {
        self.add_2d(tween);
        self
    }

    #[must_use]
    pub fn with_3d(mut self, tween: Tween3d) -> Self {
        self.add_3d(tween);
        self
    }

    #[must_use]
    pub fn with_named_2d(mut self, name: impl Into<String>, tween: Tween2d) -> Self {
        self.set_named_2d(name, tween);
        self
    }

    #[must_use]
    pub fn with_named_3d(mut self, name: impl Into<String>, tween: Tween3d) -> Self {
        self.set_named_3d(name, tween);
        self
    }

    pub fn add_2d(&mut self, mut tween: Tween2d) {
        tween.core.clock = tween.core.life.slot_clock(tween.clock);
        self.insert_slot(None, tween.core);
    }

    pub fn add_3d(&mut self, mut tween: Tween3d) {
        tween.core.clock = tween.core.life.slot_clock(tween.clock);
        self.insert_slot(None, tween.core);
    }

    /// Inserts or replaces only the slot matching `name`, leaving other concurrent tweens intact.
    pub fn set_named_2d(&mut self, name: impl Into<String>, mut tween: Tween2d) {
        tween.core.clock = tween.core.life.slot_clock(tween.clock);
        self.insert_slot(Some(name.into()), tween.core);
    }

    /// Inserts or replaces only the slot matching `name`, leaving other concurrent tweens intact.
    pub fn set_named_3d(&mut self, name: impl Into<String>, mut tween: Tween3d) {
        tween.core.clock = tween.core.life.slot_clock(tween.clock);
        self.insert_slot(Some(name.into()), tween.core);
    }

    fn insert_slot(&mut self, name: Option<String>, mut core: TweenCore) {
        // A pending cancellation belongs to the clock of the old run. Checkpoint that
        // event in the shared queue even when the incoming slot uses another clock.
        if let Some(name) = name.as_deref()
            && let Some(slot) = self
                .slots
                .iter_mut()
                .find(|slot| slot.name.as_deref() == Some(name))
        {
            slot.core.life.cancel();
            self.cancellations.append(&mut slot.core.life.cancellations);
            self.cancellations.append(&mut core.life.cancellations);
            slot.core = core;
        } else {
            self.cancellations.append(&mut core.life.cancellations);
            self.slots.push(ConcurrentSlot { name, core });
        }
    }

    pub fn remove_named(&mut self, name: &str) -> bool {
        self.remove_slot(|slot| slot.name.as_deref() == Some(name))
    }

    /// Stops a specific tween without disturbing the other slots.
    pub fn cancel(&mut self, id: TweenId) -> bool {
        self.remove_slot(|slot| slot.core.life.id == Some(id))
    }

    /// IDs of runs that have reached their first scheduled update, in slot order.
    pub fn ids(&self) -> impl Iterator<Item = TweenId> + '_ {
        self.slots.iter().filter_map(|slot| slot.core.life.id)
    }

    fn remove_slot(&mut self, matches: impl Fn(&ConcurrentSlot) -> bool) -> bool {
        let Some(index) = self.slots.iter().position(matches) else {
            return false;
        };
        let mut slot = self.slots.remove(index);
        slot.core.life.cancel();
        self.cancellations.append(&mut slot.core.life.cancellations);
        true
    }

    pub fn clear(&mut self) {
        self.cancel_slots();
        self.slots.clear();
    }

    pub(super) fn cancel_slots(&mut self) {
        for slot in &mut self.slots {
            slot.core.life.cancel();
            self.cancellations.append(&mut slot.core.life.cancellations);
        }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.slots.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    #[must_use]
    pub fn all_finished(&self) -> bool {
        self.slots
            .iter()
            .all(|slot| slot.core.life.ended || slot.core.error.is_some())
    }

    #[must_use]
    pub fn has_error(&self) -> bool {
        self.slots.iter().any(|slot| slot.core.error.is_some())
    }

    pub fn retain_active(&mut self) {
        self.slots.retain_mut(|slot| {
            self.cancellations.append(&mut slot.core.life.cancellations);
            !slot.core.life.ended
        });
    }
}

impl Default for TweenSequence {
    fn default() -> Self {
        Self::new()
    }
}

impl TweenSequence {
    #[must_use]
    pub fn new() -> Self {
        Self {
            life: TweenLife::new(),
            steps: Vec::new(),
            current: 0,
            reverse: false,
            repeat: TweenRepeat::Once,
            completed_cycles: 0,
            pending_delta: std::time::Duration::ZERO,
            paused: false,
            finished: false,
            error: None,
            clock: SimClock::Fixed,
        }
    }

    #[must_use]
    pub const fn with_clock(mut self, clock: SimClock) -> Self {
        self.clock = clock;
        self
    }

    #[must_use]
    pub const fn with_repeat(mut self, repeat: TweenRepeat) -> Self {
        self.repeat = repeat;
        self
    }

    /// Appends a step. Indefinite repeats use [`TweenRepeat::Once`] within a sequence.
    #[must_use]
    pub fn then_2d(mut self, tween: Tween2d) -> Self {
        self.push_step(tween.core);
        self
    }

    /// Appends a step. Indefinite repeats use [`TweenRepeat::Once`] within a sequence.
    #[must_use]
    pub fn then_3d(mut self, tween: Tween3d) -> Self {
        self.push_step(tween.core);
        self
    }

    fn push_step(&mut self, mut step: TweenCore) {
        step.clock = self.clock;
        if matches!(
            step.repeat,
            TweenRepeat::Loop(None) | TweenRepeat::PingPong(None)
        ) {
            step.repeat = TweenRepeat::Once;
        }
        self.steps.push(step);
    }

    #[must_use]
    pub const fn current_step(&self) -> usize {
        self.current
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.steps.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.steps.is_empty()
    }

    #[must_use]
    pub const fn is_finished(&self) -> bool {
        self.finished
    }

    #[must_use]
    pub const fn paused(&self) -> bool {
        self.paused
    }

    pub fn pause(&mut self) {
        self.paused = true;
    }

    pub fn resume(&mut self) {
        self.paused = false;
    }

    pub fn restart(&mut self) {
        self.life.restart();
        self.current = 0;
        self.reverse = false;
        self.completed_cycles = 0;
        self.pending_delta = std::time::Duration::ZERO;
        self.finished = false;
        self.error = None;
        for step in &mut self.steps {
            step.reset_progress();
        }
    }

    #[must_use]
    pub const fn id(&self) -> Option<TweenId> {
        self.life.id
    }

    /// Stops the sequence and queues a cancellation for the tween schedule.
    pub fn cancel(&mut self) {
        self.life.cancel();
    }

    #[must_use]
    pub const fn error(&self) -> Option<&PropertyAnimationError> {
        self.error.as_ref()
    }
}
