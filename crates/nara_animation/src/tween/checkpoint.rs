use super::*;
use nara_app::{FixedBytes, FixedCheckpoint, FixedComponentRestore, FixedRestorePhase};
fn repeat(out: &mut FixedBytes<'_>, repeat: TweenRepeat) {
    match repeat {
        TweenRepeat::Once => out.tag(0),
        TweenRepeat::Loop(n) | TweenRepeat::PingPong(n) => {
            out.tag(if matches!(repeat, TweenRepeat::Loop(_)) {
                1
            } else {
                2
            });
            out.option(n, |out, n| out.u64(n.into()));
        }
    }
}
fn cancellation(out: &mut FixedBytes<'_>, (id, clock): Cancellation) {
    id.encode(out);
    out.tag(clock as u8);
}
fn life(out: &mut FixedBytes<'_>, life: &TweenLife) {
    out.option(life.id, |out, id| {
        id.encode(out);
    });
    out.flag(life.ended);
    out.len_prefix(fixed_events(life).count());
    for v in fixed_events(life) {
        cancellation(out, v);
    }
}
impl TweenCore {
    fn encode(&self, out: &mut FixedBytes<'_>) {
        life(out, &self.life);
        out.duration(self.duration);
        out.duration(self.delay);
        out.duration(self.elapsed);
        out.tag(self.easing as u8);
        repeat(out, self.repeat);
        out.f32(self.speed);
        out.tag(self.clock as u8);
        for v in [self.paused, self.finished, self.valid] {
            out.flag(v);
        }
        out.option(self.error.as_ref(), |o, e| o.text(&e.to_string()));
        for v in self.tracks.translation_offset {
            out.f64(v);
        }
        out.option(self.tracks.fields.as_deref(), |out, fields| {
            out.len_prefix(fields.len());
            for f in fields {
                out.text(f.component.as_str());
                out.text(&f.path.to_string());
                crate::checkpoint::value(out, &f.from);
                crate::checkpoint::value(out, &f.to);
            }
        });
    }
}
fn fixed_events(life: &TweenLife) -> impl Iterator<Item = Cancellation> + '_ {
    life.cancellations
        .iter()
        .copied()
        .filter(|c| c.1 == SimClock::Fixed)
}

// The run and its pending terminal events have independent clock ownership.
macro_rules! run_checkpoint {
    ($($field:ident).+) => {
        fn fixed(&self) -> bool {
            self.$($field).+.clock(self.clock) == SimClock::Fixed || fixed_events(&self.$($field).+).next().is_some()
        }

        fn same_fixed_state(&self, saved: &Self) -> bool {
            let live_fixed = self.$($field).+.clock(self.clock) == SimClock::Fixed;
            let saved_fixed = saved.$($field).+.clock(saved.clock) == SimClock::Fixed;
            if !live_fixed || !saved_fixed {
                return live_fixed == saved_fixed
                    && fixed_events(&self.$($field).+).eq(fixed_events(&saved.$($field).+));
            }
            if self.$($field).+.cancellations == saved.$($field).+.cancellations {
                return self == saved;
            }
            let mut live = self.clone();
            let mut snapshot = saved.clone();
            live.$($field).+.cancellations.retain(|c| c.1 == SimClock::Fixed);
            snapshot.$($field).+.cancellations.retain(|c| c.1 == SimClock::Fixed);
            live == snapshot
        }

        fn restore(&mut self, saved: &Self) {
            let mut events = std::mem::take(&mut self.$($field).+.cancellations);
            events.retain(|c| c.1 != SimClock::Fixed);
            events.extend(fixed_events(&saved.$($field).+));
            if saved.$($field).+.clock(saved.clock) == SimClock::Fixed {
                self.clone_from(saved);
            } else if self.$($field).+.clock(self.clock) == SimClock::Fixed {
                self.clock = saved.$($field).+.clock(saved.clock);
                self.$($field).+.ended = true;
                self.$($field).+.id = None;
            }
            self.$($field).+.cancellations = events;
        }

        fn restore_missing(&self) -> Option<Self> {
            let mut restored = self.clone();
            restored.$($field).+.cancellations.retain(|c| c.1 == SimClock::Fixed);
            if self.$($field).+.clock(self.clock) != SimClock::Fixed {
                restored.clock = self.$($field).+.clock(self.clock);
                restored.$($field).+.ended = true;
                restored.$($field).+.id = None;
            }
            Some(restored)
        }

        fn prune(&mut self) -> bool {
            self.$($field).+.cancellations.retain(|c| c.1 != SimClock::Fixed);
            if self.$($field).+.clock(self.clock) != SimClock::Fixed {
                return true;
            }
            if self.$($field).+.cancellations.is_empty() {
                return false;
            }
            self.$($field).+.ended = true;
            self.$($field).+.id = None;
            self.clock = SimClock::Real;
            true
        }
    };
}

fn encode_run(clock: SimClock, life: &TweenLife, out: &mut FixedBytes<'_>) -> bool {
    let fixed = life.clock(clock) == SimClock::Fixed;
    out.flag(fixed);
    if !fixed {
        for event in fixed_events(life) {
            out.flag(true);
            cancellation(out, event);
        }
        out.flag(false);
    }
    fixed
}
macro_rules! single {
    ($t:ty,$key:literal) => {
        impl FixedCheckpoint for $t {
            const KEY: &'static str = $key;
            run_checkpoint!(core.life);
            fn encode(&self, _: &World, _: Entity, out: &mut FixedBytes<'_>) {
                if encode_run(self.clock, &self.core.life, out) {
                    self.core.encode(out);
                }
            }
        }
    };
}
single!(Tween2d, "nara.tween2d.v1");
single!(Tween3d, "nara.tween3d.v1");
impl FixedCheckpoint for TweenSequence {
    const KEY: &'static str = "nara.tween-sequence.v1";
    run_checkpoint!(life);
    fn encode(&self, _: &World, _: Entity, out: &mut FixedBytes<'_>) {
        if !encode_run(self.clock, &self.life, out) {
            return;
        }
        life(out, &self.life);
        out.len_prefix(self.current);
        out.flag(self.reverse);
        repeat(out, self.repeat);
        out.bytes(&self.completed_cycles.to_le_bytes());
        out.duration(self.pending_delta);
        out.flag(self.paused);
        out.flag(self.finished);
        out.option(self.error.as_ref(), |o, e| o.text(&e.to_string()));
        out.len_prefix(self.steps.len());
        for step in &self.steps {
            step.encode(out);
        }
    }
}
impl FixedCheckpoint for Tweens {
    const KEY: &'static str = "nara.tweens.v1";
    fn same_fixed_state(&self, saved: &Self) -> bool {
        self.slots
            .iter()
            .filter(|s| s.core.clock == SimClock::Fixed)
            .eq(saved
                .slots
                .iter()
                .filter(|s| s.core.clock == SimClock::Fixed))
            && self
                .cancellations
                .iter()
                .filter(|c| c.1 == SimClock::Fixed)
                .eq(saved
                    .cancellations
                    .iter()
                    .filter(|c| c.1 == SimClock::Fixed))
    }
    fn prune(&mut self) -> bool {
        self.slots.retain(|s| s.core.clock != SimClock::Fixed);
        self.cancellations.retain(|c| c.1 != SimClock::Fixed);
        !self.slots.is_empty() || !self.cancellations.is_empty()
    }
    fn restore_missing(&self) -> Option<Self> {
        let mut fixed = Self::default();
        fixed.restore(self);
        Some(fixed)
    }
    fn restore(&mut self, saved: &Self) {
        self.prune();
        for (index, slot) in saved
            .slots
            .iter()
            .enumerate()
            .filter(|(_, s)| s.core.clock == SimClock::Fixed)
        {
            if let Some(name) = &slot.name {
                self.remove_named(name);
            }
            self.slots.insert(index.min(self.slots.len()), slot.clone());
        }
        self.cancellations.extend(
            saved
                .cancellations
                .iter()
                .filter(|c| c.1 == SimClock::Fixed)
                .copied(),
        );
    }
    fn fixed(&self) -> bool {
        self.slots.iter().any(|s| s.core.clock == SimClock::Fixed)
            || self.cancellations.iter().any(|c| c.1 == SimClock::Fixed)
    }
    fn encode(&self, _: &World, _: Entity, out: &mut FixedBytes<'_>) {
        for slot in self
            .slots
            .iter()
            .filter(|s| s.core.clock == SimClock::Fixed)
        {
            out.flag(true);
            out.option(slot.name.as_deref(), |o, s| o.text(s));
            slot.core.encode(out);
        }
        out.flag(false);
        for &v in self.cancellations.iter().filter(|c| c.1 == SimClock::Fixed) {
            out.flag(true);
            cancellation(out, v);
        }
        out.flag(false);
    }
    fn capture_related_restore(w: &World, _: &[Entity]) -> FixedComponentRestore {
        let next = w.resource::<crate::AnimationIds>().tween[SimClock::Fixed as usize];
        let discarded = w.resource::<DiscardedTweens>().clone();
        Box::new(move |world, phase, _| {
            match phase {
                FixedRestorePhase::Write => {
                    world.resource_mut::<crate::AnimationIds>().tween[SimClock::Fixed as usize] =
                        next;
                }
                FixedRestorePhase::Prune => {}
                FixedRestorePhase::Finalize => {
                    // Removing abandoned tweens can enqueue cancellations through ECS hooks.
                    let mut live = world.resource_mut::<DiscardedTweens>();
                    live.0
                        .retain(|(_, _, (_, clock))| *clock != SimClock::Fixed);
                    live.0.extend(
                        discarded
                            .0
                            .iter()
                            .filter(|(_, _, (_, clock))| *clock == SimClock::Fixed)
                            .copied(),
                    );
                }
            }
            Ok(())
        })
    }
    fn encode_shared(w: &World, out: &mut FixedBytes<'_>) {
        out.u64(w.resource::<crate::AnimationIds>().tween[SimClock::Fixed as usize]);
        let mut pending: Vec<_> = w
            .resource::<DiscardedTweens>()
            .0
            .iter()
            .copied()
            .filter(|(_, _, c)| c.1 == SimClock::Fixed)
            .collect();
        pending.sort_unstable_by_key(|&(key, _, (id, _))| (key, id.1));
        for (_, e, c) in pending {
            out.flag(true);
            out.entity(e);
            cancellation(out, c);
        }
        out.flag(false);
    }
}

#[test]
fn fixed_equality_ignores_frame_tweens_and_signed_zero() {
    let tween = |clock| Tween2d {
        core: TweenCore::new(Duration::from_secs(1), Easing::Linear),
        clock,
    };
    let mut saved = Tweens::new().with_2d(tween(SimClock::Fixed));
    saved.slots[0].core.speed = 0.0;
    let mut current = saved.clone().with_2d(tween(SimClock::Virtual));
    current.slots[0].core.speed = -0.0;
    current.slots[1].core.elapsed = Duration::from_millis(50);
    assert!(current.same_fixed_state(&saved));
    current.slots[0].core.elapsed = Duration::from_millis(1);
    assert!(!current.same_fixed_state(&saved));
    current.restore(&saved);
    assert!(current.same_fixed_state(&saved));
    assert_eq!(current.slots[1].core.elapsed, Duration::from_millis(50));
}
