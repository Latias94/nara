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
            let (step_index, elapsed, consumed, progress, step_finished, tracks) = {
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
                let passes = match step.repeat {
                    TweenRepeat::Loop(Some(count)) | TweenRepeat::PingPong(Some(count)) => count,
                    _ => 1,
                };
                let total_step = step
                    .delay
                    .saturating_add(step.duration.saturating_mul(passes));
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

#[cfg(test)]
mod tests {
    use nara_app::App;
    use nara_core::{Vec2, Vec3};

    use super::*;
    use crate::{
        animation::{Easing, TweenPlugin},
        spatial::{Transform2d, Transform3d},
    };

    #[test]
    fn bounded_repeats_finish_and_carry_unused_time_to_the_next_step() {
        let mut app = App::new();
        app.add_plugin(TweenPlugin).unwrap();
        let mut entities = Vec::new();
        for repeat in [TweenRepeat::Loop(Some(2)), TweenRepeat::PingPong(Some(2))] {
            entities.push(
                app.world_mut()
                    .unwrap()
                    .spawn((
                        Transform2d::IDENTITY,
                        TweenSequence::new()
                            .then_2d(
                                Tween2d::new(Duration::from_millis(100), Easing::Linear)
                                    .with_delay(Duration::from_millis(50))
                                    .with_speed(2.0)
                                    .with_repeat(repeat)
                                    .with_translation(Vec2::ZERO, Vec2::X * 4.0),
                            )
                            .then_2d(
                                Tween2d::new(Duration::from_millis(100), Easing::Linear)
                                    .with_scale(Vec2::ONE, Vec2::splat(3.0)),
                            ),
                    ))
                    .id(),
            );
        }

        app.step_fixed(Duration::from_millis(75)).unwrap();
        for (entity, x) in [(entities[0], 0.0), (entities[1], 4.0)] {
            assert_eq!(
                app.world()
                    .get::<TweenSequence>(entity)
                    .unwrap()
                    .current_step(),
                0
            );
            assert_eq!(
                app.world()
                    .get::<Transform2d>(entity)
                    .unwrap()
                    .translation
                    .x,
                x
            );
        }
        app.step_fixed(Duration::from_millis(100)).unwrap();
        for (entity, x) in [(entities[0], 4.0), (entities[1], 0.0)] {
            let transform = app.world().get::<Transform2d>(entity).unwrap();
            assert_eq!(transform.translation.x, x);
            assert_eq!(transform.scale, Vec2::splat(2.0));
            assert_eq!(
                app.world()
                    .get::<TweenSequence>(entity)
                    .unwrap()
                    .current_step(),
                1
            );
        }
        app.step_fixed(Duration::from_millis(50)).unwrap();
        assert!(entities.iter().all(|&entity| {
            app.world()
                .get::<TweenSequence>(entity)
                .unwrap()
                .is_finished()
        }));
        assert_eq!(app.world().resource::<Messages<TweenFinished>>().len(), 2);
    }

    #[test]
    fn infinite_steps_play_once_and_the_sequence_continues() {
        let mut app = App::new();
        app.add_plugin(TweenPlugin).unwrap();
        let duration = Duration::from_millis(100);
        let entity = app
            .world_mut()
            .unwrap()
            .spawn((
                Transform2d::IDENTITY,
                Transform3d::IDENTITY,
                TweenSequence::new()
                    .then_2d(
                        Tween2d::new(duration, Easing::Linear)
                            .with_repeat(TweenRepeat::forever())
                            .with_translation(Vec2::ZERO, Vec2::X),
                    )
                    .then_3d(
                        Tween3d::new(duration, Easing::Linear)
                            .with_repeat(TweenRepeat::ping_pong_forever())
                            .with_translation(Vec3::ZERO, Vec3::Y),
                    ),
            ))
            .id();

        app.step_fixed(duration).unwrap();
        assert_eq!(
            app.world()
                .get::<TweenSequence>(entity)
                .unwrap()
                .current_step(),
            1
        );
        assert_eq!(
            app.world().get::<Transform2d>(entity).unwrap().translation,
            Vec2::X
        );
        app.step_fixed(duration).unwrap();
        assert!(
            app.world()
                .get::<TweenSequence>(entity)
                .unwrap()
                .is_finished()
        );
        assert_eq!(
            app.world().get::<Transform3d>(entity).unwrap().translation,
            Vec3::Y
        );
    }
}
