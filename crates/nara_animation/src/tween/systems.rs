use std::time::Duration;

use nara_ecs::{Entity, Local, Mut, QueryState, With, World};

use super::{
    ActiveConcurrentTweens, ActiveTweenSequences, SingleTween, TweenCore, TweenEvent, TweenId,
    TweenRepeat, TweenSequence, TweenTracks, Tweens,
    lifecycle::{publish_cancellations, take_cancellations},
};
use crate::{
    AnimationIds, ClockDeltas, PropertyAnimationError, SimClock, events::emit,
    player::is_native_transform_track,
};

const MAX_SEQUENCE_STEPS_PER_UPDATE: usize = 256;

struct TweenSample {
    id: TweenId,
    elapsed: Duration,
    progress: f32,
    finished: bool,
    tracks: TweenTracks,
}

impl TweenSample {
    fn prepare(
        core: &mut TweenCore,
        entity: Entity,
        clock: SimClock,
        delta: Duration,
    ) -> Result<Option<Self>, TweenEvent> {
        if core.life.ended {
            return Ok(None);
        }
        if let Some(error) = &core.error {
            return Err(core.life.fail(entity, clock, error.clone()));
        }
        if core.paused {
            return Ok(None);
        }
        let elapsed = core.elapsed.saturating_add(core.scaled_delta(delta));
        let Some((progress, finished)) = core.evaluate(elapsed) else {
            core.elapsed = elapsed;
            return Ok(None);
        };
        Ok(Some(Self {
            id: core.life.id.expect("scheduled tween has an ID"),
            elapsed,
            progress,
            finished,
            tracks: core.tracks.clone(),
        }))
    }

    fn commit(
        self,
        core: &mut TweenCore,
        entity: Entity,
        clock: SimClock,
        applied: Result<bool, PropertyAnimationError>,
    ) -> Option<TweenEvent> {
        if core.life.id != Some(self.id) || core.life.ended {
            return None;
        }
        match applied {
            Ok(true) => {
                core.elapsed = self.elapsed;
                core.finished = self.finished;
                self.finished.then(|| core.life.finish(entity, clock))
            }
            Ok(false) => None,
            Err(error) => {
                core.error = Some(error.clone());
                Some(core.life.fail(entity, clock, error))
            }
        }
    }
}

fn publish_event(world: &mut World, clock: SimClock, event: TweenEvent) {
    if let TweenEvent::Failed { entity, id, .. } = event {
        crate::MaterialAnimationSource::Tween(entity, id).release(world);
    }
    emit(world, clock, event);
}

fn advance_slot(
    world: &mut World,
    entity: Entity,
    deltas: ClockDeltas,
    get: impl Fn(&mut World) -> Option<(&mut TweenCore, SimClock)>,
) {
    let Some((core, clock)) = get(world) else {
        return;
    };
    let cancellations = take_cancellations(&mut core.life.cancellations, deltas);
    let active = !core.life.ended;
    publish_cancellations(world, entity, cancellations);
    let Some(delta) = deltas.get(clock).filter(|_| active) else {
        return;
    };
    let prepared = world.resource_scope(|world, mut ids: Mut<AnimationIds>| {
        let Some((core, _)) = get(world) else {
            return Ok(None);
        };
        core.life
            .id
            .get_or_insert_with(|| TweenId::allocate(&mut ids, clock));
        TweenSample::prepare(core, entity, clock, delta)
    });
    let sample = match prepared {
        Ok(Some(sample)) => sample,
        Ok(None) => return,
        Err(event) => {
            publish_event(world, clock, event);
            return;
        }
    };
    let applied =
        crate::MaterialAnimationSource::Tween(entity, sample.id).during(world, clock, |world| {
            sample
                .tracks
                .apply(world, entity, sample.progress, |world| {
                    get(world).is_some_and(|(core, current_clock)| {
                        core.life.id == Some(sample.id)
                            && current_clock == clock
                            && !core.life.ended
                            && !core.paused
                    })
                })
        });
    if let Some((core, current_clock)) = get(world)
        && current_clock == clock
        && let Some(event) = sample.commit(core, entity, clock, applied)
    {
        publish_event(world, clock, event);
    }
}

pub(super) fn advance_single<T: SingleTween, const FIXED: bool>(
    world: &mut World,
    query: &mut QueryState<Entity, With<T>>,
    mut scratch: Local<Vec<Entity>>,
) {
    let deltas = ClockDeltas::read::<FIXED>(world);
    scratch.clear();
    scratch.extend(query.iter(world));
    scratch.sort_unstable_by_key(|&e| crate::animation_order(world, e));
    for &entity in scratch.iter() {
        advance_slot(world, entity, deltas, |world| {
            let tween = world.get_mut::<T>(entity)?.into_inner();
            let clock = tween.clock();
            Some((tween.core_mut(), clock))
        });
    }
}

#[derive(Default)]
pub(super) struct ConcurrentScratch {
    entities: Vec<Entity>,
    ids: Vec<TweenId>,
}

pub(super) fn advance_concurrent_tweens<const FIXED: bool>(
    world: &mut World,
    query: &mut ActiveConcurrentTweens,
    mut scratch: Local<ConcurrentScratch>,
) {
    let deltas = ClockDeltas::read::<FIXED>(world);
    let ConcurrentScratch { entities, ids } = &mut *scratch;
    entities.clear();
    entities.extend(query.iter(world));
    entities.sort_unstable_by_key(|&e| crate::animation_order(world, e));
    for &entity in entities.iter() {
        ids.clear();
        let cancellations = world.resource_scope(|world, mut counters: Mut<AnimationIds>| {
            let Some(mut tweens) = world.get_mut::<Tweens>(entity) else {
                return Vec::new();
            };
            for slot in &mut tweens.slots {
                let core = &mut slot.core;
                if !core.life.ended && deltas.get(core.clock).is_some() {
                    core.life
                        .id
                        .get_or_insert_with(|| TweenId::allocate(&mut counters, core.clock));
                }
            }
            ids.extend(tweens.slots.iter().filter_map(|slot| slot.core.life.id));
            take_cancellations(&mut tweens.cancellations, deltas)
        });
        publish_cancellations(world, entity, cancellations);
        for (index, &id) in ids.iter().enumerate() {
            // A custom writer may remove, replace, or reorder slots during a sample.
            advance_slot(world, entity, deltas, |world| {
                let tweens = world.get_mut::<Tweens>(entity)?.into_inner();
                let index = if tweens
                    .slots
                    .get(index)
                    .is_some_and(|slot| slot.core.life.id == Some(id))
                {
                    index
                } else {
                    tweens
                        .slots
                        .iter()
                        .position(|slot| slot.core.life.id == Some(id))?
                };
                let core = &mut tweens.slots[index].core;
                let clock = core.clock;
                Some((core, clock))
            });
        }
        if let Some(mut tweens) = world.get_mut::<Tweens>(entity) {
            let cancellations = take_cancellations(&mut tweens.cancellations, deltas);
            publish_cancellations(world, entity, cancellations);
        }
    }
}

struct SequencePeriod {
    duration: Duration,
    passes: u8,
}

impl SequencePeriod {
    fn detect(world: &World, seq: &TweenSequence) -> Option<Self> {
        #[cfg(test)]
        PERIOD_DETECTIONS.with(|count| count.set(count.get() + 1));
        let passes = match seq.repeat {
            TweenRepeat::Once
            | TweenRepeat::Loop(Some(0 | 1))
            | TweenRepeat::PingPong(Some(0..=2)) => return None,
            TweenRepeat::Loop(_) => 1,
            TweenRepeat::PingPong(_) => 2,
        };
        let mut cycle = Duration::ZERO;
        for step in &seq.steps {
            if !step.valid
                || step.error.is_some()
                || step.speed <= 0.0
                || step
                    .tracks
                    .fields
                    .as_deref()
                    .into_iter()
                    .flatten()
                    .any(|track| {
                        !is_native_transform_track(
                            world,
                            &track.component,
                            &track.path,
                            &track.from,
                            &track.to,
                        )
                    })
            {
                return None;
            }
            cycle = cycle.checked_add(step.unscaled_time(step.sequence_duration())?)?;
        }
        let duration = cycle.checked_mul(u32::from(passes))?;
        if duration.is_zero()
            || seq
                .steps
                .iter()
                .any(|step| step.scaled_delta(duration) < step.sequence_duration())
        {
            return None;
        }
        Some(Self { duration, passes })
    }

    fn skip(&self, seq: &mut TweenSequence, remaining: &mut Duration) {
        let period = self.duration.as_nanos();
        let passes = u128::from(self.passes);
        let available = (*remaining).as_nanos() / period;
        let allowed = match seq.repeat {
            TweenRepeat::Once => 0,
            TweenRepeat::Loop(None) | TweenRepeat::PingPong(None) => u128::MAX,
            TweenRepeat::Loop(Some(max)) | TweenRepeat::PingPong(Some(max)) => {
                (u128::from(max) - seq.completed_cycles - 1) / passes
            }
        };
        // Keep the final period for ordinary sampling, including exact boundaries and
        // non-unit speeds whose rounded input duration may fall short of the endpoint.
        let skipped = available.saturating_sub(1).min(allowed);
        let nanos = remaining.as_nanos() - skipped * period;
        let nanos_per_second = Duration::from_secs(1).as_nanos();
        *remaining = Duration::new(
            (nanos / nanos_per_second) as u64,
            (nanos % nanos_per_second) as u32,
        );
        seq.completed_cycles = seq.completed_cycles.saturating_add(skipped * passes);
    }
}

pub(super) fn advance_tween_sequences<const FIXED: bool>(
    world: &mut World,
    query: &mut ActiveTweenSequences,
    mut scratch: Local<Vec<Entity>>,
) {
    let deltas = ClockDeltas::read::<FIXED>(world);
    scratch.clear();
    scratch.extend(query.iter(world));
    scratch.sort_unstable_by_key(|&e| crate::animation_order(world, e));
    for &entity in scratch.iter() {
        if let Some(mut seq) = world.get_mut::<TweenSequence>(entity) {
            let cancellations = take_cancellations(&mut seq.life.cancellations, deltas);
            publish_cancellations(world, entity, cancellations);
        }
        let Some(seq) = world.get::<TweenSequence>(entity) else {
            continue;
        };
        let clock = seq.life.clock(seq.clock);
        let Some(delta) = deltas.get(clock).filter(|_| !seq.paused && !seq.life.ended) else {
            continue;
        };
        let id = seq.life.id;
        let mut remaining = delta.saturating_add(seq.pending_delta);
        let mut period = None;
        let first = if seq.reverse {
            seq.steps.len().saturating_sub(1)
        } else {
            0
        };
        let mut sampled_passes = if seq.current == first
            && seq
                .steps
                .get(first)
                .is_some_and(|step| step.elapsed.is_zero())
        {
            Some(0)
        } else {
            None
        };
        let id = id
            .unwrap_or_else(|| TweenId::allocate(&mut world.resource_mut::<AnimationIds>(), clock));
        if let Some(mut seq) = world.get_mut::<TweenSequence>(entity) {
            seq.life.id = Some(id);
            seq.pending_delta = Duration::ZERO;
        }
        let mut zero_start = None;
        for iteration in 0..=MAX_SEQUENCE_STEPS_PER_UPDATE {
            let (step_index, elapsed, consumed, progress, step_finished, tracks) = {
                let Some(mut seq) = world.get_mut::<TweenSequence>(entity) else {
                    break;
                };
                if iteration == MAX_SEQUENCE_STEPS_PER_UPDATE {
                    seq.pending_delta = remaining;
                    break;
                }
                if seq.life.clock(seq.clock) != clock || seq.paused || seq.life.ended {
                    break;
                }
                let zero_limit = matches!(
                    seq.repeat,
                    TweenRepeat::Loop(Some(0)) | TweenRepeat::PingPong(Some(0))
                );
                if seq.steps.is_empty() || zero_limit {
                    seq.finished = true;
                    let event = seq.life.finish(entity, clock);
                    publish_event(world, clock, event);
                    break;
                }
                let step_index = seq.current;
                let reverse = seq.reverse;
                let Some(step) = seq.steps.get_mut(step_index) else {
                    seq.finished = true;
                    let event = seq.life.finish(entity, clock);
                    publish_event(world, clock, event);
                    break;
                };
                if let Some(error) = step.error.clone() {
                    seq.error = Some(error.clone());
                    let event = seq.life.fail(entity, clock, error);
                    publish_event(world, clock, event);
                    break;
                }
                let scaled = step.scaled_delta(remaining);
                let total_step = step.sequence_duration();
                let elapsed = step.elapsed.saturating_add(scaled);
                let (clamped_elapsed, consumed) = if elapsed >= total_step && step.speed > 0.0 {
                    let needed_scaled = total_step.saturating_sub(step.elapsed);
                    let consumed_unscaled = step
                        .unscaled_time(needed_scaled)
                        .unwrap_or(remaining)
                        .min(remaining);
                    (total_step, consumed_unscaled)
                } else {
                    (elapsed, remaining)
                };
                // Reverse the active timeline, including its repeat phases, after the delay.
                let sample_at = if reverse && clamped_elapsed >= step.delay {
                    step.delay
                        .saturating_add(total_step.saturating_sub(clamped_elapsed))
                } else {
                    clamped_elapsed
                };
                let Some((raw_progress, sample_finished)) = step.evaluate(sample_at) else {
                    step.elapsed = clamped_elapsed;
                    break;
                };
                let step_finished = clamped_elapsed >= total_step;
                let progress = if step_finished && reverse {
                    0.0
                } else if step_finished && !sample_finished {
                    // A duration that saturated still needs to sample its final endpoint.
                    match step.repeat {
                        TweenRepeat::PingPong(Some(count)) if count.is_multiple_of(2) => 0.0,
                        _ => 1.0,
                    }
                } else {
                    raw_progress
                };
                let tracks = step.tracks.clone();
                (
                    step_index,
                    clamped_elapsed,
                    consumed,
                    progress,
                    step_finished,
                    tracks,
                )
            };
            let is_current = |world: &mut World| {
                world.get::<TweenSequence>(entity).is_some_and(|seq| {
                    seq.life.id == Some(id)
                        && seq.life.clock(seq.clock) == clock
                        && !seq.life.ended
                        && !seq.paused
                        && seq.current == step_index
                })
            };
            let applied =
                crate::MaterialAnimationSource::Tween(entity, id).during(world, clock, |world| {
                    tracks.apply(world, entity, progress, is_current)
                });
            if matches!(applied, Ok(true))
                && step_finished
                && remaining > consumed
                && period.is_none()
            {
                period = Some(
                    world
                        .get::<TweenSequence>(entity)
                        .filter(|seq| seq.life.id == Some(id) && !seq.life.ended)
                        .and_then(|seq| SequencePeriod::detect(world, seq)),
                );
            }
            if !is_current(world) {
                break;
            }
            let Some(mut seq) = world.get_mut::<TweenSequence>(entity) else {
                break;
            };
            let Some(step) = seq.steps.get_mut(step_index) else {
                break;
            };
            match applied {
                Ok(true) => {}
                Ok(false) => break,
                Err(error) => {
                    seq.error = Some(error.clone());
                    let event = seq.life.fail(entity, clock, error);
                    publish_event(world, clock, event);
                    break;
                }
            }
            step.elapsed = elapsed;
            step.finished = step_finished;
            remaining = remaining.saturating_sub(consumed);
            if consumed.is_zero() {
                zero_start.get_or_insert((seq.current, seq.reverse));
            } else {
                zero_start = None;
            }
            if !step_finished {
                break;
            }
            let next_step = if seq.reverse {
                seq.current.checked_sub(1)
            } else if seq.current + 1 < seq.steps.len() {
                Some(seq.current + 1)
            } else {
                None
            };
            if let Some(next) = next_step {
                seq.current = next;
                seq.steps[next].reset_progress();
            } else {
                seq.completed_cycles = seq.completed_cycles.saturating_add(1);
                let repeat_again = match seq.repeat {
                    TweenRepeat::Once => false,
                    TweenRepeat::Loop(None) | TweenRepeat::PingPong(None) => true,
                    TweenRepeat::Loop(Some(max)) | TweenRepeat::PingPong(Some(max)) => {
                        seq.completed_cycles < u128::from(max)
                    }
                };
                if repeat_again {
                    if matches!(seq.repeat, TweenRepeat::PingPong(_)) {
                        seq.reverse = !seq.reverse;
                    }
                    seq.current = if seq.reverse { seq.steps.len() - 1 } else { 0 };
                    let current = seq.current;
                    seq.steps[current].reset_progress();
                    if let Some(Some(period)) = &period {
                        let passes = sampled_passes.map_or(0, |passes| passes + 1);
                        if passes == period.passes {
                            period.skip(&mut seq, &mut remaining);
                            sampled_passes = Some(0);
                        } else {
                            sampled_passes = Some(passes);
                        }
                    }
                } else {
                    seq.finished = true;
                    let event = seq.life.finish(entity, clock);
                    publish_event(world, clock, event);
                    break;
                }
            }
            if (remaining.is_zero() && !seq.steps[seq.current].sequence_duration().is_zero())
                // Only a full traversal returning to the same step and direction
                // without consuming time can spin indefinitely.
                || zero_start == Some((seq.current,seq.reverse))
            {
                break;
            }
        }
    }
}

#[cfg(test)]
thread_local! {
    static PERIOD_DETECTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
#[path = "../../tests/unit/animation/tween/systems/tests.rs"]
mod tests;
