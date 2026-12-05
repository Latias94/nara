use std::time::Duration;

use bevy_ecs::{
    change_detection::DetectChangesMut,
    entity::Entity,
    prelude::{Local, Messages, World},
};

use super::{
    ActiveConcurrentTweens, ActiveTweenSequences, ActiveTweens2d, ActiveTweens3d, Tween2d, Tween3d,
    TweenCore, TweenFinished, TweenRepeat, TweenSequence, Tweens,
};
use crate::animation::{AnimationClock, PropertyAnimationError};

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
        let applied = TweenCore::apply_tracks(&tracks, world, entity, progress);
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
        let applied = TweenCore::apply_tracks(&tracks, world, entity, progress);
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
            let applied = TweenCore::apply_tracks(&tracks, world, entity, progress);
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
        let mut remaining = delta;
        let mut zero_progress_steps = 0usize;
        loop {
            let (step_index, reverse, elapsed, consumed, progress, step_finished, tracks) = {
                let Some(mut seq) = world.get_mut::<TweenSequence>(entity) else {
                    break;
                };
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
                let total_step = step.delay.saturating_add(step.duration);
                let elapsed = step.elapsed.saturating_add(scaled);
                let (clamped_elapsed, consumed) = if elapsed >= total_step && step.speed > 0.0 {
                    let needed_scaled = total_step.saturating_sub(step.elapsed);
                    let consumed_unscaled = if step.speed == 1.0 {
                        needed_scaled
                    } else {
                        Duration::try_from_secs_f64(
                            needed_scaled.as_secs_f64() / f64::from(step.speed),
                        )
                        .unwrap_or(remaining)
                        .min(remaining)
                    };
                    (total_step, consumed_unscaled)
                } else {
                    (elapsed, remaining)
                };
                let Some((raw_progress, step_finished)) = step.evaluate(clamped_elapsed) else {
                    step.elapsed = clamped_elapsed;
                    break;
                };
                let progress = if reverse {
                    if step_finished {
                        0.0
                    } else {
                        let active = clamped_elapsed.saturating_sub(step.delay);
                        let linear = if step.duration.is_zero() {
                            0.0
                        } else {
                            1.0 - active.div_duration_f32(step.duration)
                        };
                        step.easing.sample(linear)
                    }
                } else {
                    raw_progress
                };
                let tracks = step.tracks.clone();
                step.sampling = true;
                (
                    step_index,
                    reverse,
                    clamped_elapsed,
                    consumed,
                    progress,
                    step_finished,
                    tracks,
                )
            };
            let _ = reverse;
            let applied = TweenCore::apply_tracks(&tracks, world, entity, progress);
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
                        seq.completed_cycles < max
                    }
                };
                if repeat_again {
                    if matches!(seq.repeat, TweenRepeat::PingPong(_)) {
                        seq.reverse = !seq.reverse;
                    }
                    seq.current = if seq.reverse { seq.steps.len() - 1 } else { 0 };
                    for s in &mut seq.steps {
                        s.restart();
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
