#![cfg(feature = "sprites")]

use nara_app::{App, FixedBytes};
use nara_asset::allocate_anonymous_handle;
use nara_core::Vec2;
use nara_ecs::{Entity, Mut};
use nara_render_2d::{
    camera::ParallaxLayer2d,
    particles::{
        ParticleClock2d, ParticleEmitter2d, ParticleEmitterConfig, ParticleEmitterState2d,
        ParticlePlugin, ParticleRenderInstance,
    },
};
use nara_scene::spatial::{GlobalTransform, SpatialPlugin, Transform};
use std::time::Duration;

const STEP: Duration = Duration::from_millis(50);

fn fixture(local_space: bool, clock: ParticleClock2d) -> (App, Entity) {
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, ParticlePlugin)).unwrap();
    let emitter = ParticleEmitter2d::new(ParticleEmitterConfig {
        clock,
        seed: 17,
        burst: 3,
        rate: 13.,
        gravity: Vec2::new(1., -2.),
        lifetime_range: (0.3..=0.7).into(),
        speed_range: (1.0..=3.0).into(),
        angular_velocity_range: (-1.0..=1.0).into(),
        local_space,
        ..Default::default()
    })
    .unwrap();
    let id = app
        .world_mut()
        .unwrap()
        .spawn((
            emitter,
            Transform::from_xy(4., 3.),
            ParallaxLayer2d {
                offset: Vec2::X,
                ..Default::default()
            },
        ))
        .id();
    if clock == ParticleClock2d::Fixed {
        app.step_fixed(STEP).unwrap();
    } else {
        app.update_with_delta(STEP).unwrap();
    }
    (app, id)
}

fn digest(app: &App, id: Entity) -> Vec<u8> {
    let mut bytes = FixedBytes::new(&|_| Some(0));
    app.encode_fixed_checkpoints(&[id], &mut bytes);
    bytes.try_finish().unwrap()
}

fn state(app: &mut App, id: Entity) -> Mut<'_, ParticleEmitterState2d> {
    app.world_mut()
        .unwrap()
        .get_mut::<ParticleEmitterState2d>(id)
        .unwrap()
}

fn instances(app: &App, id: Entity) -> Vec<ParticleRenderInstance> {
    let world = app.world();
    world
        .get::<ParticleEmitterState2d>(id)
        .unwrap()
        .render_instances(
            world.get::<ParticleEmitter2d>(id).unwrap(),
            world.get::<GlobalTransform>(id).unwrap(),
        )
        .collect()
}

#[test]
fn rollback_replays_fractional_emission_random_births_motion_and_deaths() {
    for local in [false, true] {
        let (mut app, id) = fixture(local, ParticleClock2d::Fixed);
        let initial = digest(&app, id);
        state(&mut app, id).burst(2);
        let queued = digest(&app, id);
        assert_ne!(initial, queued);
        let saved = app.capture_fixed_timeline().unwrap();
        let run = |app: &mut App| {
            (0..18)
                .map(|_| {
                    app.step_fixed_simulation(STEP).unwrap();
                    (digest(app, id), instances(app, id))
                })
                .collect::<Vec<_>>()
        };
        let expected = run(&mut app);
        assert_eq!(expected[0].1.len(), 6);
        assert_ne!(digest(&app, id), queued);
        app.restore_fixed_timeline(&saved).unwrap();
        assert_eq!(digest(&app, id), queued);
        assert_eq!(run(&mut app), expected);
    }
}

#[test]
fn runtime_emitter_edits_change_the_digest_and_replay_from_saved_settings() {
    let (mut app, id) = fixture(false, ParticleClock2d::Fixed);
    let original = app.world().get::<ParticleEmitter2d>(id).unwrap().clone();
    let initial = digest(&app, id);
    let saved = app.capture_fixed_timeline().unwrap();
    app.step_fixed_simulation(STEP).unwrap();
    let expected = (digest(&app, id), instances(&app, id));
    app.restore_fixed_timeline(&saved).unwrap();

    app.world_mut()
        .unwrap()
        .get_mut::<ParticleEmitter2d>(id)
        .unwrap()
        .set_rate(0.)
        .unwrap();
    let stopped = digest(&app, id);
    assert_ne!(stopped, initial);
    app.world_mut()
        .unwrap()
        .get_mut::<ParticleEmitter2d>(id)
        .unwrap()
        .set_gravity(Vec2::Y)
        .unwrap();
    assert_ne!(digest(&app, id), stopped);
    app.restore_fixed_timeline(&saved).unwrap();
    assert_eq!(app.world().get::<ParticleEmitter2d>(id), Some(&original));

    let world = app.world_mut().unwrap();
    let (mut emitter, mut pool) = world
        .query::<(&mut ParticleEmitter2d, &mut ParticleEmitterState2d)>()
        .get_mut(world, id)
        .unwrap();
    let config = ParticleEmitterConfig {
        max_particles: 1,
        seed: 42,
        local_space: true,
        ..Default::default()
    };
    pool.apply_config(&mut emitter, config).unwrap();
    app.step_fixed_simulation(STEP).unwrap();
    app.restore_fixed_timeline(&saved).unwrap();
    assert_eq!(digest(&app, id), initial);
    assert_eq!(app.world().get::<ParticleEmitter2d>(id), Some(&original));
    app.step_fixed_simulation(STEP).unwrap();
    assert_eq!((digest(&app, id), instances(&app, id)), expected);
}

#[test]
fn switching_to_virtual_then_restoring_resumes_fixed_emission_with_live_texture() {
    let (mut app, id) = fixture(false, ParticleClock2d::Fixed);
    let initial = digest(&app, id);
    let saved = app.capture_fixed_timeline().unwrap();
    let texture = allocate_anonymous_handle().unwrap();
    state(&mut app, id).set_texture(Some(texture));
    app.world_mut()
        .unwrap()
        .get_mut::<ParticleEmitter2d>(id)
        .unwrap()
        .config
        .clock = ParticleClock2d::Virtual;
    assert_ne!(digest(&app, id), initial);
    app.update_with_delta(STEP).unwrap();
    app.restore_fixed_timeline(&saved).unwrap();
    assert_eq!(digest(&app, id), initial);
    assert_eq!(
        app.world()
            .get::<ParticleEmitter2d>(id)
            .unwrap()
            .config
            .clock,
        ParticleClock2d::Fixed
    );
    app.step_fixed_simulation(STEP).unwrap();
    assert_eq!(instances(&app, id).len(), 4);
    assert_eq!(instances(&app, id)[0].texture, Some(texture));
}

#[test]
fn removed_emitter_and_pool_are_restored_together() {
    let (mut app, id) = fixture(false, ParticleClock2d::Fixed);
    let initial = digest(&app, id);
    let expected = instances(&app, id);
    let saved = app.capture_fixed_timeline().unwrap();
    app.world_mut()
        .unwrap()
        .entity_mut(id)
        .remove::<ParticleEmitter2d>();
    app.step_fixed_simulation(STEP).unwrap();
    assert!(app.world().get::<ParticleEmitterState2d>(id).is_none());
    app.restore_fixed_timeline(&saved).unwrap();
    assert_eq!(digest(&app, id), initial);
    assert_eq!(instances(&app, id), expected);
}

#[test]
fn restore_keeps_live_textures_and_never_resurrects_removed_handles() {
    let (mut app, id) = fixture(false, ParticleClock2d::Fixed);
    let original = allocate_anonymous_handle().unwrap();
    let replacement = allocate_anonymous_handle().unwrap();
    state(&mut app, id).pause();
    let paused = digest(&app, id);
    state(&mut app, id).set_texture(Some(original));
    assert_eq!(digest(&app, id), paused);
    let saved = app.capture_fixed_timeline().unwrap();
    state(&mut app, id).clear();
    state(&mut app, id).resume();
    state(&mut app, id).set_texture(Some(replacement));
    app.restore_fixed_timeline(&saved).unwrap();
    assert!(state(&mut app, id).is_paused());
    assert_eq!(digest(&app, id), paused);
    assert_eq!(instances(&app, id)[0].texture, Some(replacement));
    app.world_mut()
        .unwrap()
        .entity_mut(id)
        .remove::<ParticleEmitterState2d>();
    app.restore_fixed_timeline(&saved).unwrap();
    assert_eq!(digest(&app, id), paused);
    assert_eq!(instances(&app, id)[0].texture, None);
}

#[test]
fn virtual_emitters_remain_outside_fixed_history() {
    let (mut app, id) = fixture(false, ParticleClock2d::Virtual);
    assert!(!instances(&app, id).is_empty());
    let saved = app.capture_fixed_timeline().unwrap();
    let initial = digest(&app, id);
    state(&mut app, id).clear();
    assert_eq!(digest(&app, id), initial);
    app.restore_fixed_timeline(&saved).unwrap();
    assert!(instances(&app, id).is_empty());
}
