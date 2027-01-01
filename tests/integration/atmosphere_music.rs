use PrimaryMusicObserver::*;
use nara::{asset::allocate_anonymous_handle, prelude::*, scene::spatial::AudioListenerPoses3d};
use std::time::Duration;

fn deck(world: &mut World) -> MusicDeck {
    let stems = [("calm", 1.), ("wind", 0.)].map(|(name, initial_weight)| {
        let clip = allocate_anonymous_handle().unwrap();
        let wav = b"RIFF\x28\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x80\xbb\0\0\0\x77\x01\0\x02\0\x10\0data\x04\0\0\0\x01\0\x02\0";
        world.resource_mut::<Assets<AudioClip>>().insert(clip, AudioClip::from_bytes(wav.as_slice()).unwrap());
        MusicStemSpec { name: name.into(), clip, initial_weight }
    });
    MusicDeck::new(
        MusicClock::new(120., 4).unwrap(),
        stems.into(),
        vec![
            MusicStateMix::new("base", [1., 0.]),
            MusicStateMix::new("zone", [0., 1.]),
            MusicStateMix::new("peak", [0.5, 0.5]),
            MusicStateMix::new("mirror", [0.75, 0.25]),
        ],
    )
    .unwrap()
}

fn volume(x: f32, priority: i32) -> (Transform, AtmosphereVolume) {
    (
        Transform::from_xyz(x, 0., 0.),
        AtmosphereVolume {
            priority,
            curve: VolumeCurve::Linear,
            blend_distance: 10.,
            ..Default::default()
        },
    )
}

fn setup() -> (App, Entity, Entity) {
    let mut app = App::new();
    app.add_plugins((DefaultPlugins::headless(), AtmosphereMusicPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    let music = deck(world);
    world.insert_resource(music);
    let player = world.spawn(Transform::default()).id();
    let zone = world.spawn(volume(0., 0)).id();
    world.spawn(volume(0., 100)); // An unmapped zone must never win.
    let config = AtmosphereMusic {
        states: [(zone, "zone".into())].into(),
        fallback: "base".into(),
        ..Default::default()
    };
    assert_eq!(config.fade_seconds, 0.35);
    world.insert_resource(config);
    world.insert_resource(Player(player));
    (app, player, zone)
}

#[track_caller]
fn frame(app: &mut App, expected: u64) {
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        app.world().resource::<AtmosphereMusicStatus>().requests,
        expected
    );
}

fn at(app: &mut App, id: Entity, x: f32) {
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(id)
        .unwrap()
        .translation
        .x = x;
}

#[track_caller]
fn mix(app: &mut App, ms: u64, expected: [f32; 2]) {
    app.world_mut()
        .unwrap()
        .resource_mut::<AudioMixer>()
        .advance_mock(Duration::from_millis(ms));
    let deck = app.world().resource::<MusicDeck>();
    assert!(deck.error().is_none());
    for (i, w) in expected.into_iter().enumerate() {
        assert!(
            (deck.stem_weight(i).unwrap() - w).abs() < 0.001,
            "stem {i} at {:?}",
            deck.clock()
        );
    }
}

#[test]
fn player_without_cameras_queues_on_last_without_extraction_and_fades_after_the_bar() {
    let (mut app, player, _) = setup();
    // Keep the lifecycle stage but remove all render extraction systems.
    *app.get_schedule_mut(RenderExtract).unwrap().unwrap() = Schedule::new(RenderExtract);
    at(&mut app, player, 12.);
    frame(&mut app, 1);
    at(&mut app, player, 0.);
    frame(&mut app, 2);
    mix(&mut app, 1980, [1., 0.]);
    mix(&mut app, 400, [0., 1.]);
    frame(&mut app, 2);
    at(&mut app, player, 12.);
    frame(&mut app, 3);
    mix(&mut app, 1500, [0., 1.]);
    mix(&mut app, 550, [1., 0.]);
}

#[test]
fn threshold_edges_and_leaving_before_bar_replace_pending_cue() {
    let (mut app, player, _) = setup();
    for (x, requests) in [(5.01, 1), (5., 2), (6., 2), (7., 2), (7.01, 3), (7., 3)] {
        at(&mut app, player, x);
        frame(&mut app, requests);
    }
    mix(&mut app, 2400, [1., 0.]);
}

#[test]
fn ranked_preemption_uses_names_and_inherited_origin_domains() {
    let (mut app, player, _) = setup();
    frame(&mut app, 1);
    let world = app.world_mut().unwrap();
    let high = world.spawn(volume(6., 1)).id();
    world
        .resource_mut::<AtmosphereMusic>()
        .states
        .insert(high, "peak".into());
    frame(&mut app, 1);
    at(&mut app, high, 5.);
    frame(&mut app, 2);
    mix(&mut app, 2400, [0.5, 0.5]);
    let world = app.world_mut().unwrap();
    let other = world.spawn(volume(0., 2)).id();
    world
        .resource_mut::<AtmosphereMusic>()
        .states
        .insert(other, "peak".into());
    frame(&mut app, 2);
    let world = app.world_mut().unwrap();
    let root = world.spawn((Transform::default(), OriginExempt)).id();
    world.entity_mut(player).insert(ChildOf(root));
    frame(&mut app, 3);
    mix(&mut app, 2100, [1., 0.]);
}

#[test]
fn invalid_observers_only_release_after_takeover_and_clear_hysteresis() {
    let (mut app, player, _) = setup();
    app.world_mut()
        .unwrap()
        .remove_resource::<PrimaryMusicObserver>();
    frame(&mut app, 0);
    for invalid in [Listener2d(player), Listener3d(player)] {
        app.world_mut().unwrap().insert_resource(invalid);
        frame(&mut app, 0);
    }
    let world = app.world_mut().unwrap();
    world.insert_resource(Listener2d(player));
    world.entity_mut(player).insert(AudioListener2d);
    frame(&mut app, 1);
    app.world_mut().unwrap().entity_mut(player).insert(Disabled);
    frame(&mut app, 2);
    frame(&mut app, 2);
    app.world_mut()
        .unwrap()
        .entity_mut(player)
        .remove::<Disabled>();
    at(&mut app, player, 6.);
    frame(&mut app, 2);
    at(&mut app, player, 0.);
    frame(&mut app, 3);
    let world = app.world_mut().unwrap();
    world.entity_mut(player).despawn();
    world.spawn(AudioListener2d);
    world.remove_resource::<AtmosphereMusic>();
    frame(&mut app, 4);
    frame(&mut app, 4);
    mix(&mut app, 2400, [1., 0.]);
}

#[test]
fn listener_pose_is_exclusive_to_the_selected_spatial_listener() {
    let (mut app, player, _) = setup();
    app.add_systems(
        RenderExtract,
        (move |mut poses: ResMut<AudioListenerPoses3d>| {
            poses.insert(
                player,
                GlobalTransform::from_transform(Transform::default()),
            );
        })
        .after(nara::scene::spatial::SpatialExtractSet::PublishViews),
    )
    .unwrap();
    at(&mut app, player, 20.);
    app.world_mut()
        .unwrap()
        .entity_mut(player)
        .insert(AudioListener3d);
    frame(&mut app, 1);
    app.world_mut().unwrap().insert_resource(Listener3d(player));
    frame(&mut app, 2);
    app.world_mut().unwrap().insert_resource(Player(player));
    frame(&mut app, 3);
}

#[test]
fn unknown_names_are_suppressed_per_configuration_and_deck_reinsertion_replays() {
    let (mut app, player, zone) = setup();
    let world = app.world_mut().unwrap();
    let mut config = world.remove_resource::<AtmosphereMusic>().unwrap();
    frame(&mut app, 0);
    config.states.insert(zone, "unknown".into());
    app.world_mut().unwrap().insert_resource(config);
    frame(&mut app, 1);
    assert_eq!(
        app.world().resource::<AtmosphereMusicStatus>().error,
        Some(MusicError::UnknownState)
    );
    frame(&mut app, 1);
    app.world_mut()
        .unwrap()
        .remove_resource::<PrimaryMusicObserver>();
    frame(&mut app, 1);
    app.world_mut().unwrap().insert_resource(Player(player));
    frame(&mut app, 1);
    app.world_mut()
        .unwrap()
        .resource_mut::<AtmosphereMusic>()
        .states
        .insert(zone, "zone".into());
    frame(&mut app, 2);
    assert!(
        app.world()
            .resource::<AtmosphereMusicStatus>()
            .error
            .is_none()
    );
    app.world_mut().unwrap().remove_resource::<MusicDeck>();
    frame(&mut app, 2);
    let world = app.world_mut().unwrap();
    let music = deck(world);
    world.insert_resource(music);
    frame(&mut app, 3);
    frame(&mut app, 3);
    mix(&mut app, 2400, [0., 1.]);
}

#[test]
fn direct_deck_overwrite_replays_once_and_normal_mutation_keeps_identity() {
    let (mut app, _, _) = setup();
    frame(&mut app, 1);
    let mut first = app.world_mut().unwrap().resource_mut::<MusicDeck>();
    let id = first.instance_id();
    first.set_stem_weight(0, 0.8, 0.).unwrap();
    assert_eq!(first.instance_id(), id);
    frame(&mut app, 1);
    let world = app.world_mut().unwrap();
    let replacement = deck(world);
    assert!(replacement.instance_id() > id);
    world.insert_resource(replacement);
    frame(&mut app, 2);
    frame(&mut app, 2);
    mix(&mut app, 2400, [0., 1.]);
}

#[test]
fn absent_observer_allows_correcting_a_rejected_release_then_stays_idle() {
    let (mut app, _, _) = setup();
    app.world_mut()
        .unwrap()
        .resource_mut::<AtmosphereMusic>()
        .fallback = "missing".into();
    frame(&mut app, 1);
    mix(&mut app, 2400, [0., 1.]);
    app.world_mut()
        .unwrap()
        .remove_resource::<PrimaryMusicObserver>();
    frame(&mut app, 2);
    frame(&mut app, 2);
    assert_eq!(
        app.world().resource::<AtmosphereMusicStatus>().error,
        Some(MusicError::UnknownState)
    );
    app.world_mut()
        .unwrap()
        .resource_mut::<AtmosphereMusic>()
        .fallback = "base".into();
    frame(&mut app, 3);
    assert!(
        app.world()
            .resource::<AtmosphereMusicStatus>()
            .error
            .is_none()
    );
    mix(&mut app, 2100, [1., 0.]);
    let world = app.world_mut().unwrap();
    world.resource_mut::<AtmosphereMusic>().fallback = "peak".into();
    let replacement = deck(world);
    world.insert_resource(replacement);
    frame(&mut app, 3);
}

#[test]
fn invalid_live_fade_does_not_poison_the_saved_release() {
    for remove_config in [false, true] {
        let (mut app, player, _) = setup();
        frame(&mut app, 1);
        mix(&mut app, 2400, [0., 1.]);
        app.world_mut()
            .unwrap()
            .resource_mut::<AtmosphereMusic>()
            .fade_seconds = -1.;
        at(&mut app, player, 20.);
        frame(&mut app, 2);
        frame(&mut app, 2);
        assert_eq!(
            app.world().resource::<AtmosphereMusicStatus>().error,
            Some(MusicError::InvalidFade)
        );
        let world = app.world_mut().unwrap();
        if remove_config {
            world.remove_resource::<AtmosphereMusic>();
        } else {
            world.remove_resource::<PrimaryMusicObserver>();
        }
        frame(&mut app, 3);
        frame(&mut app, 3);
        mix(&mut app, 2100, [1., 0.]);
    }
}

#[test]
fn deck_absence_preserves_only_uninterrupted_hysteresis() {
    for interruption in ["exit", "observer", "config", "none"] {
        let (mut app, player, _) = setup();
        frame(&mut app, 1);
        let world = app.world_mut().unwrap();
        world.remove_resource::<MusicDeck>();
        let config =
            (interruption == "config").then(|| world.remove_resource::<AtmosphereMusic>().unwrap());
        if interruption == "observer" {
            world.remove_resource::<PrimaryMusicObserver>();
        }
        if interruption == "exit" {
            at(&mut app, player, 20.);
        }
        frame(&mut app, 1);
        at(&mut app, player, 6.); // 0.50 cannot reacquire a lost zone.
        let world = app.world_mut().unwrap();
        world.insert_resource(Player(player));
        if let Some(config) = config {
            world.insert_resource(config);
        }
        let replacement = deck(world);
        world.insert_resource(replacement);
        frame(&mut app, 2);
        if interruption == "none" {
            mix(&mut app, 2400, [0., 1.]);
        } else {
            mix(&mut app, 2400, [1., 0.]);
            at(&mut app, player, 5.);
            frame(&mut app, 3);
            mix(&mut app, 2100, [0., 1.]);
        }
    }
}

#[test]
fn internal_reflection_producer_is_never_a_music_observer() {
    let (mut app, _, _) = setup();
    let mirror = app
        .world_mut()
        .unwrap()
        .spawn((
            Camera::pbr_3d().with_enabled(false),
            Transform::default(),
            nara::render_data::InternalViewProducer,
            AudioListener3d,
        ))
        .id();
    for observer in [Player(mirror), Listener3d(mirror)] {
        app.world_mut().unwrap().insert_resource(observer);
        frame(&mut app, 0);
    }
    app.world_mut()
        .unwrap()
        .entity_mut(mirror)
        .remove::<nara::render_data::InternalViewProducer>();
    frame(&mut app, 1);
}

#[cfg(feature = "replay")]
#[test]
fn historical_empty_frames_skip_music_until_the_next_live_boundary() {
    use nara::input::replay::{
        ReplayEmptyFrame, ReplayMetadata, ReplayObservation, run_app_replay,
    };
    let digest: nara::input::replay::SimulationObserver =
        |_| Ok(ReplayObservation::digest_only([0; 32]));
    let (mut recorder, _, _) = setup();
    recorder
        .world_mut()
        .unwrap()
        .resource_mut::<FixedInputReplay>()
        .start_recording(digest);
    recorder.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    recorder.update_display_boundary(false).unwrap();
    recorder.update_display_boundary(true).unwrap();
    recorder.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    let log = recorder
        .world_mut()
        .unwrap()
        .resource_mut::<FixedInputReplay>()
        .finish_recording()
        .unwrap();
    assert_eq!(
        log.ticks()[1].preceding_empty_frames,
        [ReplayEmptyFrame::Active, ReplayEmptyFrame::Paused]
    );

    let (mut app, player, _) = setup();
    let world = app.world_mut().unwrap();
    let peak = world.spawn(volume(30., 0)).id();
    world
        .resource_mut::<AtmosphereMusic>()
        .states
        .insert(peak, "peak".into());
    app.add_systems(
        FixedUpdate,
        move |mut poses: Query<&mut Transform>, time: Res<FixedTime>| {
            poses.get_mut(player).unwrap().translation.x = if time.tick() == 1 { 30. } else { 15. };
        },
    )
    .unwrap();
    frame(&mut app, 1);
    run_app_replay(&mut app, log, ReplayMetadata::default(), digest).unwrap();
    assert_eq!(app.world().resource::<AtmosphereMusicStatus>().requests, 1);
    mix(&mut app, 2400, [0., 1.]);
    frame(&mut app, 2);
    frame(&mut app, 2);
    mix(&mut app, 2100, [1., 0.]);
    app.world_mut().unwrap().insert_resource(Player(peak));
    app.update_display_boundary(true).unwrap();
    assert_eq!(app.world().resource::<AtmosphereMusicStatus>().requests, 3);
    mix(&mut app, 2000, [0.5, 0.5]);
}

#[test]
fn camera_order_rtt_reflection_pause_and_repeated_extract_do_not_drive_the_score() {
    #[cfg(feature = "camera-rig-2d")]
    check_repeated_extract(Camera::flat_2d());
    #[cfg(feature = "camera-rig-3d")]
    check_repeated_extract(Camera::pbr_3d());
}

fn check_repeated_extract(view: Camera) {
    use nara::render_core::{
        ViewportRect,
        view::{AdditionalViews, ViewDimension},
    };
    use nara::render_data::{CameraPipelines, InternalViewProducer, RenderTarget};
    #[derive(Resource, Default)]
    struct Extracts(Vec<u64>);
    let (mut app, player, _) = setup();
    app.init_resource::<Extracts>().unwrap();
    app.add_systems(
        RenderExtract,
        |time: Res<RealTime>, mut calls: ResMut<Extracts>| {
            calls.0.push(time.frame);
        },
    )
    .unwrap();
    // Run the real extraction schedule twice within its lifecycle permit.
    let mut extract = std::mem::replace(
        app.get_schedule_mut(RenderExtract).unwrap().unwrap(),
        Schedule::new(RenderExtract),
    );
    let world = app.world_mut().unwrap();
    for (x, state) in [(30., "peak"), (60., "base"), (90., "mirror")] {
        let zone = world.spawn(volume(x, 0)).id();
        world
            .resource_mut::<AtmosphereMusic>()
            .states
            .insert(zone, state.into());
    }
    assert_eq!(
        world.resource::<CameraPipelines>().require(view.kind()),
        Ok(())
    );
    world.init_resource::<nara::window::PrimaryWindowId>();
    let main_viewport = ViewportRect::new(0, 0, 640, 360).unwrap();
    let rtt_viewport = ViewportRect::new(0, 0, 256, 256).unwrap();
    let camera = world
        .spawn((
            view.with_viewport(main_viewport),
            Transform::from_xyz(30., 0., 0.),
        ))
        .id();
    let target = RenderTarget::Image(allocate_anonymous_handle().unwrap());
    let rtt = world
        .spawn((
            view.with_target(target).with_viewport(rtt_viewport),
            Transform::from_xyz(60., 0., 0.),
        ))
        .id();
    let mirror = world
        .spawn((
            view.with_viewport(main_viewport).with_enabled(false),
            Transform::from_xyz(90., 0., 0.),
            InternalViewProducer,
        ))
        .id();
    #[cfg(feature = "world-3d")]
    world
        .entity_mut(mirror)
        .insert(nara::world3d::PlanarReflectionGuard);
    world.remove_resource::<PrimaryMusicObserver>();
    let dimension = if view.flat().is_some() {
        ViewDimension::TwoD
    } else {
        ViewDimension::ThreeD
    };
    app.add_systems(RenderExtract, move |world: &mut World| {
        for _ in 0..2 {
            extract.run(world);
            let views = world
                .resource::<AdditionalViews>()
                .views(dimension)
                .unwrap();
            assert_eq!(views.len(), 2);
            for (entity, target, viewport) in [
                (camera, RenderTarget::PrimaryWindow, main_viewport),
                (rtt, target, rtt_viewport),
            ] {
                let extracted = views.iter().find(|v| v.camera_entity == entity).unwrap();
                assert_eq!(extracted.target, target);
                assert_eq!(extracted.viewport, viewport);
                assert_eq!(extracted.order, world.get::<Camera>(entity).unwrap().order);
            }
        }
    })
    .unwrap();
    frame(&mut app, 0);
    assert_eq!(app.world().resource::<Extracts>().0, [1, 1]);
    app.world_mut().unwrap().insert_resource(Player(player));
    frame(&mut app, 1);
    mix(&mut app, 2400, [0., 1.]);
    for (order, positions) in [(-1, [60., 90., 30.]), (1, [90., 30., 60.])] {
        for (id, x) in [camera, rtt, mirror].into_iter().zip(positions) {
            at(&mut app, id, x);
        }
        let world = app.world_mut().unwrap();
        world.get_mut::<Camera>(camera).unwrap().order = order;
        world.get_mut::<Camera>(rtt).unwrap().order = -order;
        frame(&mut app, 1);
        mix(&mut app, 1500, [0., 1.]);
        app.world_mut()
            .unwrap()
            .resource_mut::<RuntimeTimeSettings>()
            .set_paused(true);
        frame(&mut app, 1);
        mix(&mut app, 500, [0., 1.]);
        app.world_mut()
            .unwrap()
            .resource_mut::<RuntimeTimeSettings>()
            .set_paused(false);
    }
    assert_eq!(
        app.world().resource::<Extracts>().0,
        [1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6]
    );
}

#[test]
fn inactive_bridge_does_not_claim_a_deck_and_missing_plugins_are_rejected() {
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::headless()).unwrap();
    assert!(!app.has_plugin(AtmosphereMusicPlugin::declaration().id));
    for missing in [AudioPlugin::id(), CameraRigPlugin::declaration().id] {
        assert!(
            AtmosphereMusicPlugin::declaration()
                .requires_plugins
                .contains(&missing)
        );
    }
    let mut app = App::new();
    assert!(app.add_plugin(AtmosphereMusicPlugin).is_err());
}

#[test]
fn invalid_domain_nonfinite_point_and_stale_generation_cannot_take_over() {
    let (mut app, player, _) = setup();
    let world = app.world_mut().unwrap();
    let parent = world.spawn(Transform::default()).id();
    world
        .entity_mut(player)
        .insert((ChildOf(parent), OriginExempt));
    frame(&mut app, 0);
    let world = app.world_mut().unwrap();
    let bad = world
        .spawn(GlobalTransform::from_transform(Transform::from_xyz(
            f32::NAN,
            0.,
            0.,
        )))
        .id();
    world.insert_resource(Player(bad));
    frame(&mut app, 0);
    let world = app.world_mut().unwrap();
    let new = world.despawn_no_free(bad).unwrap();
    world
        .spawn_empty_at(new)
        .unwrap()
        .insert(Transform::default());
    assert_eq!(bad.index(), new.index());
    assert_ne!(bad, new);
    frame(&mut app, 0);
    app.world_mut().unwrap().insert_resource(Player(new));
    frame(&mut app, 1);
    app.world_mut()
        .unwrap()
        .remove_resource::<PrimaryMusicObserver>();
    frame(&mut app, 2);
    frame(&mut app, 2);
    mix(&mut app, 2400, [1., 0.]);
}

#[test]
fn authored_identity_preempts_an_equal_priority_runtime_zone_and_bits_break_ties() {
    let (mut app, _, _) = setup();
    frame(&mut app, 1);
    let world = app.world_mut().unwrap();
    let identity = EntityIdentity("0193a102-1111-7000-8000-000000000001".parse().unwrap());
    let a = world.spawn((volume(0., 0), identity)).id();
    let b = world.spawn((volume(0., 0), identity)).id();
    let mut pair = [a, b];
    pair.sort_by_key(|id| id.to_bits());
    world
        .resource_mut::<AtmosphereMusic>()
        .states
        .extend([(pair[1], "zone".into()), (pair[0], "peak".into())]);
    frame(&mut app, 2);
    mix(&mut app, 2400, [0.5, 0.5]);
    app.world_mut().unwrap().despawn(pair[0]);
    frame(&mut app, 3);
    mix(&mut app, 2100, [0., 1.]);
}

#[test]
fn rejected_state_retries_once_per_edit_and_recovers_on_a_new_deck() {
    let (mut app, player, zone) = setup();
    at(&mut app, player, 20.);
    frame(&mut app, 1);
    app.world_mut()
        .unwrap()
        .resource_mut::<AtmosphereMusic>()
        .states
        .insert(zone, "missing".into());
    at(&mut app, player, 0.);
    frame(&mut app, 2);
    at(&mut app, player, 20.);
    frame(&mut app, 2);
    at(&mut app, player, 0.);
    frame(&mut app, 2);
    app.world_mut()
        .unwrap()
        .resource_mut::<AtmosphereMusic>()
        .fade_seconds = 0.;
    frame(&mut app, 3);
    frame(&mut app, 3);
    let world = app.world_mut().unwrap();
    let stems = world.resource::<MusicDeck>().stems().to_vec();
    world.insert_resource(
        MusicDeck::new(
            MusicClock::new(120., 4).unwrap(),
            stems,
            vec![
                MusicStateMix::new("missing", [0., 1.]),
                MusicStateMix::new("base", [1., 0.]),
            ],
        )
        .unwrap(),
    );
    frame(&mut app, 4);
    mix(&mut app, 2100, [0., 1.]);
}
