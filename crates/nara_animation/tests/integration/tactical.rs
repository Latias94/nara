use super::animation_graph::fixtures::*;
use nara_animation::{
    AnimationPlayer, HitStopRequest, PropertyPlaybackMode, TimeScaleBank, TimeScaleChannel::*,
    graph::AnimationGraphPlayer, timeline::*,
};
use nara_asset::add_asset;
use nara_core::Vec3;
use nara_ecs::{Messages, World as EcsWorld};
use nara_scene::spatial::{SpatialPlugin, Transform};

fn freeze() -> HitStopRequest {
    HitStopRequest {
        channel: Actor,
        entity: None,
        scale: 0.,
        duration_secs: 0.065,
        priority: 2,
    }
}

#[test]
fn independent_overlays_expire_even_when_masked_and_replay_exactly() {
    let mut world = EcsWorld::new();
    let a = Some(world.spawn_empty().id());
    let b = Some(world.spawn_empty().id());
    let mut bank = TimeScaleBank::default();
    for request in [
        HitStopRequest {
            scale: 0.5,
            duration_secs: 0.1,
            priority: 0,
            ..freeze()
        },
        HitStopRequest {
            entity: a,
            scale: 0.05,
            ..freeze()
        },
        HitStopRequest {
            entity: b,
            ..freeze()
        },
        HitStopRequest {
            entity: a,
            duration_secs: 0.02,
            ..freeze()
        },
        HitStopRequest {
            scale: 0.75,
            priority: 3,
            duration_secs: 0.01,
            ..freeze()
        },
    ] {
        assert!(bank.request(request));
    }
    assert_eq!(bank.scale(Actor, a), 0.75);
    bank.tick(0.01);
    let saved = bank.snapshot();
    for _ in 0..2 {
        bank.restore(&saved);
        assert_eq!(bank.scale(Actor, a), 0.0);
        bank.tick(0.01);
        assert_eq!(bank.scale(Actor, a), 0.05);
        assert_eq!(bank.scale(Actor, b), 0.0);
        assert_eq!(bank.scale(Actor, None), 0.5);
        for channel in [Camera, Ui, World, Particles, Custom(7)] {
            assert_eq!(bank.effective_dt(0.25, channel, b), 0.25);
        }
        for _ in 0..5 {
            bank.tick(0.01);
        }
        assert_eq!(bank.scale(Actor, a), 0.5);
        for _ in 0..3 {
            bank.tick(0.01);
        }
        assert_eq!(bank, TimeScaleBank::default());
    }
}

#[test]
fn invalid_stops_and_ticks_cannot_poison_playback() {
    let mut bank = TimeScaleBank::default();
    assert!(bank.request(HitStopRequest {
        channel: Custom(9),
        scale: 2.,
        ..freeze()
    }));
    let saved = bank.snapshot();
    for bad in [-1., f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        assert!(!bank.request(HitStopRequest {
            scale: bad,
            ..freeze()
        }));
        assert!(!bank.request(HitStopRequest {
            duration_secs: bad,
            ..freeze()
        }));
        bank.tick(bad);
        assert_eq!(bank.effective_dt(bad, Custom(9), None), 0.0);
    }
    assert!(!bank.request(HitStopRequest {
        duration_secs: 0.,
        ..freeze()
    }));
    assert_eq!(bank.snapshot(), saved);
    assert_eq!(bank.effective_dt(f32::MAX, Custom(9), None), f32::MAX);
}

#[test]
fn graph_and_clip_clocks_respect_entity_channels_and_fixed_restore() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let node = once(
        world,
        100,
        [translation(None, [(0, Vec3::ZERO), (100, Vec3::X)])],
    );
    let graph = graph(world, node, []);
    let actor = world
        .spawn((Transform::IDENTITY, AnimationGraphPlayer::new(graph)))
        .id();
    let clip = add_asset(world, clip(100, PropertyPlaybackMode::Once, [], &[])).unwrap();
    let camera = world.spawn((Camera, AnimationPlayer::new(clip))).id();
    let other = world.spawn(AnimationPlayer::new(clip)).id();
    let mut bank = TimeScaleBank::default();
    bank.request(HitStopRequest {
        entity: Some(actor),
        ..freeze()
    });
    bank.request(HitStopRequest {
        scale: 0.5,
        priority: 1,
        ..freeze()
    });
    world.insert_resource(bank);
    app.step_fixed(ms(20)).unwrap();
    assert_eq!(pose(&app, actor).translation, Vec3::ZERO);
    assert_eq!(
        app.world()
            .get::<AnimationPlayer>(camera)
            .unwrap()
            .elapsed(),
        ms(20)
    );
    assert_eq!(
        app.world().get::<AnimationPlayer>(other).unwrap().elapsed(),
        ms(10)
    );
    let checkpoint = app.capture_fixed_timeline().unwrap();
    let world = app.world_mut().unwrap();
    world.resource_mut::<TimeScaleBank>().tick(0.065);
    world.entity_mut(camera).insert(Actor);
    app.step_fixed(ms(20)).unwrap();
    assert!((pose(&app, actor).translation.x - 0.2).abs() < 1e-5);
    app.restore_fixed_timeline(&checkpoint).unwrap();
    assert_eq!(
        app.world()
            .resource::<TimeScaleBank>()
            .scale(Actor, Some(actor)),
        0.0
    );
    assert_eq!(
        app.world().get::<nara_animation::TimeScaleChannel>(camera),
        Some(&Camera)
    );
}

#[test]
fn tactical_beat_round_trips_and_dispatches_canonical_markers() {
    let mut app = app();
    app.add_plugins((SpatialPlugin, TimelinePlugin)).unwrap();
    let mut beat = TacticalActionSequence::new(
        TimelineTarget::SelfEntity,
        TimelineTarget::SelfEntity,
        "slash",
        "4c561f2c-c183-4fb3-9bb3-adc00d426e8a".parse().unwrap(),
    );
    beat.cut_in_secs = 0.125;
    beat.windup_secs = 0.25;
    let mut invalid = beat.clone();
    invalid.hit_stop_secs = f32::NAN;
    assert!(invalid.compile().is_err());
    let asset = beat.clone().compile().unwrap();
    let cooked = TimelineAsset::from_cooked(&asset.encode_cooked().unwrap()).unwrap();
    assert_eq!(cooked, asset);
    assert_eq!(cooked.asset_dependencies().len(), 1);
    let world = app.world_mut().unwrap();
    let handle = add_asset(world, cooked).unwrap();
    let attacker = world.spawn(TimelinePlayer::new_fixed(handle, 1)).id();
    let defender = world.spawn_empty().id();
    app.step_fixed(ms(125)).unwrap();
    let world = app.world_mut().unwrap();
    let events = world
        .resource_mut::<Messages<TimelineSignalEvent>>()
        .drain()
        .collect::<Vec<_>>();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].marker.name, TacticalActionSequence::ATTACK);
    assert_eq!(events[0].marker.payload.as_deref(), Some("slash"));
    assert_eq!(
        world
            .resource_mut::<Messages<TimelineCameraCutEvent>>()
            .drain()
            .count(),
        1
    );
    app.step_fixed(ms(250)).unwrap();
    let world = app.world_mut().unwrap();
    let events = world
        .resource_mut::<Messages<TimelineSignalEvent>>()
        .drain()
        .collect::<Vec<_>>();
    assert_eq!(events.len(), 2);
    assert_eq!(events[1].marker.name, "damage");
    let audio = world
        .resource_mut::<Messages<TimelineAudioCueEvent>>()
        .drain()
        .next()
        .unwrap();
    assert_eq!(audio.marker.time_secs, events[0].marker.time_secs);
    assert_eq!(audio.marker.clip, beat.impact_audio);
    let mut bank = TimeScaleBank::default();
    for actor in [attacker, defender] {
        let request = TacticalActionSequence::hit_stop(&events[0], actor).unwrap();
        assert_eq!(request.duration_secs, 0.065);
        assert!(bank.request(request));
        assert_eq!(bank.scale(Actor, Some(actor)), 0.);
    }
    world.insert_resource(bank);
    app.step_fixed(ms(300)).unwrap();
    let cut = app
        .world_mut()
        .unwrap()
        .resource_mut::<Messages<TimelineCameraCutEvent>>()
        .drain()
        .next()
        .unwrap();
    assert_eq!(cut.marker.blend_secs, beat.return_blend_secs);
    assert_eq!(
        cut.marker.time_secs + cut.marker.blend_secs,
        asset.duration()
    );
}

#[test]
fn fixed_digest_ignores_stop_insertion_order_but_preserves_duplicates() {
    use nara_app::{FixedBytes, FixedResourceCheckpoint};
    let mut world = EcsWorld::new();
    let actor = world.spawn_empty().id();
    let a = HitStopRequest {
        entity: Some(actor),
        ..freeze()
    };
    let b = HitStopRequest {
        channel: Custom(77),
        scale: 0.25,
        ..freeze()
    };
    let digest = |requests: &[HitStopRequest]| {
        let mut bank = TimeScaleBank::default();
        for &r in requests {
            assert!(bank.request(r));
        }
        bank.tick(0.01);
        let ordinal = |e| (e == actor).then_some(7);
        let mut bytes = FixedBytes::new(&ordinal);
        bank.encode(&world, &mut bytes);
        bytes.try_finish().unwrap()
    };
    assert_eq!(digest(&[a, a, b]), digest(&[b, a, a]));
    assert_ne!(digest(&[a, b]), digest(&[a, a, b]));
}

#[test]
fn rollback_ignores_despawned_presentation_channels_and_restores_fixed_graph_channel() {
    use nara_animation::SimClock;
    let mut app = app();
    let world = app.world_mut().unwrap();
    let clip = add_asset(world, clip(100, PropertyPlaybackMode::Loop, [], &[])).unwrap();
    let mut player = AnimationPlayer::new(clip);
    player.clock = SimClock::Real;
    let node = once(world, 100, []);
    let graph = graph(world, node, []);
    let mut animation = AnimationGraphPlayer::new(graph);
    animation.clock = SimClock::Virtual;
    let transient = [
        world.spawn(Particles).id(),
        world.spawn((Ui, player)).id(),
        world.spawn((Camera, animation)).id(),
    ];
    let fixed = world
        .spawn((Custom(4), AnimationGraphPlayer::new(graph)))
        .id();
    let checkpoint = app.capture_fixed_timeline().unwrap();
    let world = app.world_mut().unwrap();
    for entity in transient {
        world.despawn(entity);
    }
    world.entity_mut(fixed).insert(Ui);
    app.restore_fixed_timeline(&checkpoint).unwrap();
    assert_eq!(
        app.world().get::<nara_animation::TimeScaleChannel>(fixed),
        Some(&Custom(4))
    );
}

#[test]
fn extreme_channel_scale_holds_cyclic_and_graph_clocks_without_losing_phase() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let node = once(
        world,
        100,
        [translation(None, [(0, Vec3::ZERO), (100, Vec3::X)])],
    );
    let graph = graph(world, node, []);
    let actor = world
        .spawn((Transform::IDENTITY, AnimationGraphPlayer::new(graph)))
        .id();
    let players = [PropertyPlaybackMode::Loop, PropertyPlaybackMode::PingPong].map(|mode| {
        let handle = add_asset(world, clip(100, mode, [], &[])).unwrap();
        world.spawn(AnimationPlayer::new(handle)).id()
    });
    app.step_fixed(ms(15)).unwrap();
    let before = pose(&app, actor);
    let mut bank = TimeScaleBank::default();
    assert!(bank.request(HitStopRequest {
        scale: 1e30,
        ..freeze()
    }));
    app.world_mut().unwrap().insert_resource(bank);
    app.step_fixed(ms(20)).unwrap();
    assert_eq!(pose(&app, actor), before);
    for e in players {
        assert_eq!(
            app.world().get::<AnimationPlayer>(e).unwrap().elapsed(),
            ms(15)
        );
    }
    app.world_mut()
        .unwrap()
        .resource_mut::<TimeScaleBank>()
        .tick(0.1);
    app.step_fixed(ms(10)).unwrap();
    assert!((pose(&app, actor).translation.x - 0.25).abs() < 1e-6);
    for e in players {
        assert_eq!(
            app.world().get::<AnimationPlayer>(e).unwrap().elapsed(),
            ms(25)
        );
    }
}

#[test]
fn signed_zero_has_one_scale_and_one_cooked_hit_stop_payload() {
    let mut bank = TimeScaleBank::default();
    bank.request(HitStopRequest {
        scale: -0.0,
        ..freeze()
    });
    assert_eq!(bank.scale(Actor, None).to_bits(), 0);
    let cooked = |scale| {
        let mut beat = TacticalActionSequence::new(
            TimelineTarget::SelfEntity,
            TimelineTarget::SelfEntity,
            "slash",
            "4c561f2c-c183-4fb3-9bb3-adc00d426e8a".parse().unwrap(),
        );
        beat.hit_stop_scale = scale;
        beat.compile().unwrap().encode_cooked().unwrap()
    };
    assert_eq!(cooked(-0.0), cooked(0.0));
}
