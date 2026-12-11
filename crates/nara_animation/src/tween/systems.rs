use std::time::Duration;

use bevy_ecs::{
    change_detection::DetectChangesMut,
    entity::Entity,
    prelude::{Local, Messages, World},
};

use super::{
    ActiveConcurrentTweens, ActiveTweenSequences, ActiveTweens2d, ActiveTweens3d, Tween2d, Tween3d,
    TweenFinished, TweenRepeat, TweenSequence, Tweens,
};
use crate::{AnimationClock, PropertyAnimationError, player::is_native_transform_track};

const MAX_SEQUENCE_STEPS_PER_UPDATE: usize = 256;

pub(super) fn advance_tweens_2d(
    world: &mut World,
    query: &mut ActiveTweens2d,
    mut scratch: Local<Vec<Entity>>,
    clock: AnimationClock,
    delta: Duration,
) {
    scratch.clear();
    scratch.extend(query.iter(world));
    for &entity in scratch.iter() {
        let Some(mut tween) = world.get_mut::<Tween2d>(entity) else {
            continue;
        };
        if tween.clock != clock
            || tween.core.paused
            || tween.core.finished
            || tween.core.error.is_some()
        {
            continue;
        }
        let elapsed = tween
            .core
            .elapsed
            .saturating_add(tween.core.scaled_delta(delta));
        let Some((progress, finished)) = tween.core.evaluate(elapsed) else {
            tween.core.elapsed = elapsed;
            continue;
        };
        let tracks = tween.core.tracks.clone();
        tween.bypass_change_detection().core.sampling = true;
        let applied = tracks.apply(world, entity, progress);
        let Some(mut tween) = world.get_mut::<Tween2d>(entity) else {
            continue;
        };
        if !tween.core.sampling {
            continue;
        }
        tween.bypass_change_detection().core.sampling = false;
        match applied {
            Ok(true) => {}
            Ok(false) => continue,
            Err(error) => {
                tween.core.error = Some(error);
                continue;
            }
        }
        tween.core.elapsed = elapsed;
        tween.core.finished = finished;
        if finished {
            world
                .resource_mut::<Messages<TweenFinished>>()
                .write(TweenFinished { entity });
        }
    }
}

pub(super) fn advance_tweens_3d(
    world: &mut World,
    query: &mut ActiveTweens3d,
    mut scratch: Local<Vec<Entity>>,
    clock: AnimationClock,
    delta: Duration,
) {
    scratch.clear();
    scratch.extend(query.iter(world));
    for &entity in scratch.iter() {
        let Some(mut tween) = world.get_mut::<Tween3d>(entity) else {
            continue;
        };
        if tween.clock != clock
            || tween.core.paused
            || tween.core.finished
            || tween.core.error.is_some()
        {
            continue;
        }
        let elapsed = tween
            .core
            .elapsed
            .saturating_add(tween.core.scaled_delta(delta));
        let Some((progress, finished)) = tween.core.evaluate(elapsed) else {
            tween.core.elapsed = elapsed;
            continue;
        };
        let tracks = tween.core.tracks.clone();
        tween.bypass_change_detection().core.sampling = true;
        let applied = tracks.apply(world, entity, progress);
        let Some(mut tween) = world.get_mut::<Tween3d>(entity) else {
            continue;
        };
        if !tween.core.sampling {
            continue;
        }
        tween.bypass_change_detection().core.sampling = false;
        match applied {
            Ok(true) => {}
            Ok(false) => continue,
            Err(error) => {
                tween.core.error = Some(error);
                continue;
            }
        }
        tween.core.elapsed = elapsed;
        tween.core.finished = finished;
        if finished {
            world
                .resource_mut::<Messages<TweenFinished>>()
                .write(TweenFinished { entity });
        }
    }
}

pub(super) fn advance_concurrent_tweens(
    world: &mut World,
    query: &mut ActiveConcurrentTweens,
    mut scratch: Local<Vec<Entity>>,
    clock: AnimationClock,
    delta: Duration,
) {
    scratch.clear();
    scratch.extend(query.iter(world));
    for &entity in scratch.iter() {
        let slot_count = world.get::<Tweens>(entity).map_or(0, |t| t.slots.len());
        let mut any_finished = false;
        for index in 0..slot_count {
            let (elapsed, progress, finished, tracks) = {
                let Some(mut tweens) = world.get_mut::<Tweens>(entity) else {
                    break;
                };
                let Some(slot) = tweens.slots.get_mut(index) else {
                    break;
                };
                if slot.core.clock != clock
                    || slot.core.paused
                    || slot.core.finished
                    || slot.core.error.is_some()
                {
                    continue;
                }
                let elapsed = slot
                    .core
                    .elapsed
                    .saturating_add(slot.core.scaled_delta(delta));
                let Some((progress, finished)) = slot.core.evaluate(elapsed) else {
                    slot.core.elapsed = elapsed;
                    continue;
                };
                let tracks = slot.core.tracks.clone();
                slot.core.sampling = true;
                (elapsed, progress, finished, tracks)
            };
            let applied = tracks.apply(world, entity, progress);
            let Some(mut tweens) = world.get_mut::<Tweens>(entity) else {
                break;
            };
            let Some(slot) = tweens.slots.get_mut(index) else {
                break;
            };
            if !slot.core.sampling {
                continue;
            }
            slot.core.sampling = false;
            match applied {
                Ok(true) => {}
                Ok(false) => continue,
                Err(error) => {
                    slot.core.error = Some(error);
                    continue;
                }
            }
            slot.core.elapsed = elapsed;
            slot.core.finished = finished;
            if finished {
                any_finished = true;
            }
        }
        if any_finished {
            world
                .resource_mut::<Messages<TweenFinished>>()
                .write(TweenFinished { entity });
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

pub(super) fn advance_tween_sequences(
    world: &mut World,
    query: &mut ActiveTweenSequences,
    mut scratch: Local<Vec<Entity>>,
    clock: AnimationClock,
    delta: Duration,
) {
    scratch.clear();
    scratch.extend(query.iter(world));
    for &entity in scratch.iter() {
        let Some(seq) = world.get::<TweenSequence>(entity) else {
            continue;
        };
        if seq.clock != clock || seq.paused || seq.finished || seq.error.is_some() {
            continue;
        }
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
        if !seq.pending_delta.is_zero()
            && let Some(mut seq) = world.get_mut::<TweenSequence>(entity)
        {
            seq.pending_delta = Duration::ZERO;
        }
        let mut zero_progress_steps = 0usize;
        for iteration in 0..=MAX_SEQUENCE_STEPS_PER_UPDATE {
            let (step_index, elapsed, consumed, progress, step_finished, tracks) = {
                let Some(mut seq) = world.get_mut::<TweenSequence>(entity) else {
                    break;
                };
                if iteration == MAX_SEQUENCE_STEPS_PER_UPDATE {
                    seq.pending_delta = remaining;
                    break;
                }
                if seq.clock != clock || seq.paused || seq.finished || seq.error.is_some() {
                    break;
                }
                let zero_limit = matches!(
                    seq.repeat,
                    TweenRepeat::Loop(Some(0)) | TweenRepeat::PingPong(Some(0))
                );
                if seq.steps.is_empty() || zero_limit {
                    seq.finished = true;
                    world
                        .resource_mut::<Messages<TweenFinished>>()
                        .write(TweenFinished { entity });
                    break;
                }
                let step_index = seq.current;
                let reverse = seq.reverse;
                let Some(step) = seq.steps.get_mut(step_index) else {
                    seq.finished = true;
                    break;
                };
                if !step.valid {
                    seq.error = Some(PropertyAnimationError::InvalidTweenEndpoints);
                    break;
                }
                if step.error.is_some() {
                    seq.error = step.error.take();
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
                step.sampling = true;
                (
                    step_index,
                    clamped_elapsed,
                    consumed,
                    progress,
                    step_finished,
                    tracks,
                )
            };
            let applied = tracks.apply(world, entity, progress);
            if matches!(applied, Ok(true))
                && step_finished
                && remaining > consumed
                && period.is_none()
            {
                period = Some(
                    world
                        .get::<TweenSequence>(entity)
                        .and_then(|seq| SequencePeriod::detect(world, seq)),
                );
            }
            let Some(mut seq) = world.get_mut::<TweenSequence>(entity) else {
                break;
            };
            let Some(step) = seq.steps.get_mut(step_index) else {
                break;
            };
            if !step.sampling {
                break;
            }
            step.sampling = false;
            match applied {
                Ok(true) => {}
                Ok(false) => break,
                Err(error) => {
                    seq.error = Some(error);
                    break;
                }
            }
            step.elapsed = elapsed;
            step.finished = step_finished;
            remaining = remaining.saturating_sub(consumed);
            if consumed.is_zero() {
                zero_progress_steps += 1;
            } else {
                zero_progress_steps = 0;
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
                seq.steps[next].restart();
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
                    seq.steps[current].restart();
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
                    world
                        .resource_mut::<Messages<TweenFinished>>()
                        .write(TweenFinished { entity });
                    break;
                }
            }
            if remaining.is_zero() || zero_progress_steps > seq.steps.len() {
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
