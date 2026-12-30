use super::*;
use nara_animation::{
    AnimationPlayer, Easing, PropertyAnimationEvent, Tween2d, TweenPlugin,
    graph::{
        AnimNotifyStateEvent, AnimNotifyStatePhase, AnimNotifyStateWindow, AnimationUpdateCadence,
        SyncGroupRole,
    },
    timeline::*,
};
use nara_app::{FixedBytes, FixedCheckpoint, FixedEventLog, FixedMessage};
use nara_ecs::Disabled;
use nara_scene::spatial::ChildOf;
use nara_scene_data::EntityIdentity;

fn uuid(n: u64) -> EntityUuid {
    EntityUuid::try_from_uuid(uuid::Uuid::from_u128(n.into())).unwrap()
}

#[test]
fn reversed_spawn_preserves_logical_ids_messages_claims_and_checkpoint() {
    let run = |order: [u64; 2]| {
        let mut app = app();
        app.add_plugins((TweenPlugin, TimelinePlugin)).unwrap();
        let world = app.world_mut().unwrap();
        let actor = world.spawn(EntityIdentity(uuid(5))).id();
        let h = add_asset(world, clip(100, Loop, [], &[(1, "hit")])).unwrap();
        let g = graph(world, ClipNode::new(h).into(), []);
        let mut rows = vec![];
        for n in order {
            let asset = TimelineAsset::new(
                1.0,
                vec![TimelineTrack::Activation {
                    target: TimelineTarget::Named("actor".into()),
                    intervals: vec![ActivationInterval {
                        start_secs: if n == 1 { 0.0 } else { 0.5 },
                        end_secs: 1.0,
                    }],
                    restore_on_stop: false,
                }],
            )
            .unwrap();
            let mut timeline = TimelinePlayer::new(add_asset(world, asset).unwrap());
            timeline.clock = SimClock::Fixed;
            let e = world
                .spawn((
                    EntityIdentity(uuid(n)),
                    AnimationGraphPlayer::new(g),
                    Tween2d::new(ms(100), Easing::Linear),
                    timeline,
                    TimelineBindings {
                        named: [("actor".into(), actor)].into(),
                        ..Default::default()
                    },
                ))
                .id();
            world.spawn((EntityIdentity(uuid(n + 2)), AnimationPlayer::new(h)));
            rows.push((n, e));
        }
        app.step_fixed_simulation(ms(10)).unwrap();
        let w = app.world();
        assert!(w.get::<Disabled>(actor).is_some());
        rows.sort_unstable();
        let ids = rows
            .iter()
            .copied()
            .map(|(_, e)| {
                (
                    player(&app, e).clip_play_ids(h).next().unwrap(),
                    w.get::<Tween2d>(e).unwrap().id().unwrap(),
                )
            })
            .collect::<Vec<_>>();
        let key = |e| {
            w.get::<EntityIdentity>(e)
                .map(|id| id.0.as_uuid().as_u128() as u64)
        };
        let events = w
            .resource::<FixedEventLog<FixedMessage<AnimationEvent>>>()
            .at(1)
            .iter()
            .map(|v| key(v.0.entity).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(events, [1, 2]);
        let property = w
            .resource::<FixedEventLog<FixedMessage<PropertyAnimationEvent>>>()
            .at(1)
            .iter()
            .filter_map(|v| match v.0 {
                PropertyAnimationEvent::Marker { entity, .. } => key(entity),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(property, [3, 4]);
        let mut scope = vec![];
        app.fixed_checkpoint_entities(&mut scope);
        scope.sort_unstable_by_key(|&e| key(e));
        scope.dedup();
        let mut bytes = FixedBytes::new(&key);
        app.encode_fixed_checkpoints(&scope, &mut bytes);
        let digest = bytes.finish();
        for &(_, owner) in &rows {
            let world = app.world_mut().unwrap();
            world.get_mut::<TimelinePlayer>(owner).unwrap().stop();
        }
        app.step_fixed_simulation(ms(10)).unwrap();
        assert!(app.world().get::<Disabled>(actor).is_some());
        (ids, digest)
    };
    assert_eq!(run([1, 2]), run([2, 1]));
}

#[test]
fn t09_animated_parent_root_motion_and_fixed_digest_ignore_visibility() {
    let run = |cadence: AnimationUpdateCadence| {
        let mut app = app();
        let w = app.world_mut().unwrap();
        let owner = w.spawn(Transform::IDENTITY).id();
        let parent = w.spawn((Transform::IDENTITY, ChildOf(owner))).id();
        let root = w.spawn((Transform::IDENTITY, ChildOf(parent))).id();
        let h = add_asset(
            w,
            clip(
                1000,
                Loop,
                [
                    rotation(
                        Some(uuid(1)),
                        [(0, Quat::IDENTITY), (1000, Quat::from_rotation_y(1.0))],
                    ),
                    translation(Some(uuid(2)), [(0, Vec3::ZERO), (1000, Vec3::X)]),
                ],
                &[(150, "step")],
            ),
        )
        .unwrap();
        let g = graph(w, ClipNode::new(h).into(), []);
        let mut p = AnimationGraphPlayer::new(g);
        p.set_update_cadence(cadence);
        p.set_notify_windows(
            h,
            vec![AnimNotifyStateWindow::new("step", ms(110), ms(280))],
        )
        .unwrap();
        w.entity_mut(owner).insert((
            p,
            RootMotion3d::new(Some(uuid(2))),
            AnimationTargetEntities::new([(uuid(1), parent), (uuid(2), root)].into()),
        ));
        let step = |app: &mut App| {
            app.step_fixed_simulation(ms(100)).unwrap();
            let w = app.world();
            let p = player(app, owner);
            assert!(p.error().is_none());
            let mut other = p.clone();
            other.set_update_cadence(AnimationUpdateCadence::every(7));
            other.set_hot_reload_blend_duration(ms(777));
            assert!(p.same_fixed_state(&other));
            let mut bytes = FixedBytes::new(&|e| Some(e.to_bits()));
            app.encode_fixed_checkpoints(&[owner, parent, root], &mut bytes);
            (
                *w.get::<Transform>(parent).unwrap(),
                w.get::<RootMotion3d>(owner).unwrap().delta(),
                bytes.finish(),
            )
        };
        let first = step(&mut app);
        let saved = app.capture_fixed_timeline().unwrap();
        let second = step(&mut app);
        let third = step(&mut app);
        assert_ne!(first.0, second.0);
        assert_ne!(first.1, second.1);
        app.restore_fixed_timeline(&saved).unwrap();
        *app.world_mut()
            .unwrap()
            .get_mut::<Transform>(parent)
            .unwrap() = first.0;
        assert_eq!(player(&app, owner).update_cadence(), cadence);
        assert_eq!(step(&mut app), second);
        assert_eq!(step(&mut app), third);
        [first, second, third]
    };
    let full = run(AnimationUpdateCadence::EVERY_TICK);
    assert_eq!(full, run(AnimationUpdateCadence::offscreen()));
    assert_eq!(full, run(AnimationUpdateCadence::every(4)));
}

#[test]
fn notify_long_traversals_and_transactional_overflow() {
    for (micros, count) in [
        (127500, 255),
        (128500, 257),
        (129500, 259),
        (1023500, 2047),
        (1024000, 2048),
        (1024500, 2049),
    ] {
        let mut app = app();
        let w = app.world_mut().unwrap();
        let h = add_asset(w, clip(1, Loop, [], &[])).unwrap();
        let g = graph(w, ClipNode::new(h).into(), []);
        let mut p = AnimationGraphPlayer::new(g);
        let win = AnimNotifyStateWindow::new(
            "win",
            Duration::from_micros(200),
            Duration::from_micros(800),
        );
        assert!(p.set_notify_windows(h, vec![win.clone(); 4097]).is_err());
        p.set_notify_windows(h, vec![win]).unwrap();
        let e = w.spawn(p).id();
        app.step_fixed_simulation(Duration::from_micros(micros))
            .unwrap();
        let events = app
            .world()
            .resource::<FixedEventLog<FixedMessage<AnimNotifyStateEvent>>>()
            .at(1);
        if count > 2048 {
            assert!(events.is_empty());
            assert!(matches!(
                player(&app, e).error(),
                Some(AnimationGraphError::NotifyBudgetExceeded)
            ));
            assert_eq!(player(&app, e).clip_play_ids(h).count(), 0);
        } else {
            assert_eq!(events.len(), count);
        }
        app.step_fixed_simulation(Duration::from_micros(300))
            .unwrap();
        let events = app
            .world()
            .resource::<FixedEventLog<FixedMessage<AnimNotifyStateEvent>>>()
            .at(2);
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].0.phase,
            if count >= 2048 {
                AnimNotifyStatePhase::Begin
            } else {
                AnimNotifyStatePhase::End
            }
        );
    }
}

#[test]
fn once_markers_and_notifies_use_the_same_unclamped_fade_time() {
    let mut app = app();
    let w = app.world_mut().unwrap();
    let outgoing = once(w, 3000, []);
    let h = add_asset(w, clip(1000, Once, [], &[(500, "half")])).unwrap();
    let g = graph(
        w,
        machine(
            [("a", outgoing), ("b", ClipNode::new(h).into())],
            vec![StateTransition {
                crossfade: ms(2000),
                ..transition(0, 1)
            }],
        ),
        [],
    );
    let mut p = AnimationGraphPlayer::new(g);
    p.set_marker_threshold(0.4).unwrap();
    p.set_notify_windows(
        h,
        vec![AnimNotifyStateWindow::new("half", ms(500), ms(600))],
    )
    .unwrap();
    let entity = w.spawn(p).id();
    app.step_fixed_simulation(ms(2000)).unwrap();
    assert!(player(&app, entity).error().is_none());
    assert!(
        app.world()
            .resource::<FixedEventLog<FixedMessage<AnimationEvent>>>()
            .at(1)
            .is_empty()
    );
    assert!(
        app.world()
            .resource::<FixedEventLog<FixedMessage<AnimNotifyStateEvent>>>()
            .at(1)
            .is_empty()
    );
}

#[test]
fn immediate_trigger_elects_destination_and_ping_pong_ties_keep_name_order() {
    let mut app = app();
    let w = app.world_mut().unwrap();
    let old = once(w, 4000, []);
    let h = add_asset(
        w,
        clip(
            1000,
            nara_animation::PropertyPlaybackMode::PingPong,
            [],
            &[(500, "b"), (500, "a")],
        ),
    )
    .unwrap();
    let root = machine(
        [("a", old), ("b", ClipNode::new(h).into())],
        vec![StateTransition {
            conditions: vec![AnimCondition::Trigger {
                parameter: "go".into(),
            }],
            ..transition(0, 1)
        }],
    );
    let graph = AnimationGraph::new(root, [AnimParameter::new("go", AnimParam::Trigger)])
        .unwrap()
        .with_state_sync_group(&[], "a", "g", SyncGroupRole::Leader)
        .unwrap()
        .with_state_sync_group(&[], "b", "g", SyncGroupRole::Auto)
        .unwrap();
    let mut p = AnimationGraphPlayer::new(add_asset(w, graph).unwrap());
    p.trigger_param("go").unwrap();
    let e = w.spawn(p).id();
    app.step_fixed_simulation(ms(1600)).unwrap();
    assert_eq!(player(&app, e).sync_group_cycles("g"), Some(0.8));
    assert_eq!(
        app.world()
            .resource::<FixedEventLog<FixedMessage<AnimationEvent>>>()
            .at(1)
            .iter()
            .map(|v| v.0.marker_name.as_str())
            .collect::<Vec<_>>(),
        ["a", "b", "a", "b"]
    );
}

#[test]
fn zero_weight_player_markers_do_not_spend_emissions() {
    let mut app = app();
    let w = app.world_mut().unwrap();
    let first = add_asset(w, clip(1000, Loop, [], &[])).unwrap();
    let names: Vec<_> = (0..1024).map(|i| format!("muted-{i}")).collect();
    let mut markers: Vec<_> = names.iter().map(|s| (0, s.as_str())).collect();
    markers.push((5, "visible"));
    let next = add_asset(w, clip(1000, Once, [], &markers)).unwrap();
    let mut player = AnimationPlayer::new(first);
    player.cross_fade_to(next, ms(100));
    w.spawn(player);
    app.step_fixed_simulation(ms(10)).unwrap();
    let events = app
        .world()
        .resource::<FixedEventLog<FixedMessage<PropertyAnimationEvent>>>()
        .at(1);
    assert_eq!(events.len(), 1);
    assert!(matches!(&events[0].0,PropertyAnimationEvent::Marker{name,..} if name=="visible"));
}

#[test]
fn fixed_cuts_ignore_local_spring_settings_and_one_shot_hints() {
    use nara_animation::graph::TransitionBlendMode;
    let mut app = app();
    let w = app.world_mut().unwrap();
    let a = once(w, 1000, []);
    let b = once(w, 1000, []);
    let g = graph(w, machine([("a", a), ("b", b)], vec![]), []);
    let mut left = AnimationGraphPlayer::new(g);
    let mut right = left.clone();
    left.inertialize_state("root", "b", 0.1).unwrap();
    right.travel_state("root", "b").unwrap();
    assert!(left.same_fixed_state(&right));
    left.set_transition_blend_mode(TransitionBlendMode::Inertialize {
        halflife_secs: 0.12,
    })
    .unwrap();
    assert!(!left.same_fixed_state(&right));
    let local = TransitionBlendMode::Inertialize {
        halflife_secs: 0.27,
    };
    right.set_transition_blend_mode(local).unwrap();
    assert!(left.same_fixed_state(&right));
    let owner = w.spawn(Transform::IDENTITY).id();
    let encode = |p: &AnimationGraphPlayer| {
        let mut out = FixedBytes::new(&|e| Some(e.to_bits()));
        p.encode(w, owner, &mut out);
        out.finish()
    };
    assert_eq!(encode(&left), encode(&right));
    right.restore(&left);
    assert_eq!(right.transition_blend_mode(), local);
}

#[test]
fn named_sync_rejects_nested_blends_for_authored_and_runtime_bindings() {
    let mut app = app();
    let w = app.world_mut().unwrap();
    let blend = |a, b| {
        AnimationNode::Blend1D(Blend1DNode {
            parameter: "mix".into(),
            time_sync: BlendTimeSync::Independent,
            samples: vec![(0., a), (1., b)],
        })
    };
    let inner = blend(once(w, 2000, []), once(w, 2000, []));
    let root = blend(inner, once(w, 1000, []));
    let asset =
        AnimationGraph::new(root, [AnimParameter::new("mix", AnimParam::Float(0.5))]).unwrap();
    assert!(matches!(
        asset.clone().with_root_sync_group("g", SyncGroupRole::Auto),
        Err(AnimationGraphError::InvalidSyncGroup(_))
    ));
    let mut p = AnimationGraphPlayer::new(add_asset(w, asset).unwrap());
    p.bind_root_sync_group("g", SyncGroupRole::Leader).unwrap();
    let e = w.spawn(p).id();
    app.step_fixed_simulation(ms(150)).unwrap();
    assert!(matches!(
        player(&app, e).error(),
        Some(AnimationGraphError::InvalidSyncGroup(_))
    ));
    assert_eq!(player(&app, e).sync_group_cycles("g"), None);
}

#[test]
fn identical_reinsertion_changes_only_cache_validity_before_the_next_tick() {
    let run = |extra_writes| {
        let mut app = app();
        let w = app.world_mut().unwrap();
        let clip = clip(1000, Loop, [], &[]);
        let h = add_asset(w, clip.clone()).unwrap();
        let graph = AnimationGraph::new(ClipNode::new(h).into(), []).unwrap();
        let g = add_asset(w, graph.clone()).unwrap();
        for _ in 0..extra_writes {
            w.resource_mut::<Assets<PropertyAnimationClip>>()
                .insert(h, clip.clone());
            w.resource_mut::<Assets<AnimationGraph>>()
                .insert(g, graph.clone());
        }
        let e = w.spawn(AnimationGraphPlayer::new(g)).id();
        let encode = |app: &App| {
            let mut out = FixedBytes::new(&|e| Some(e.to_bits()));
            player(app, e).encode(app.world(), e, &mut out);
            out.finish()
        };
        app.step_fixed_simulation(ms(500)).unwrap();
        let current = encode(&app);
        app.world_mut()
            .unwrap()
            .resource_mut::<Assets<PropertyAnimationClip>>()
            .insert(h, clip);
        let stale_clip = encode(&app);
        assert_ne!(current, stale_clip);
        app.world_mut()
            .unwrap()
            .resource_mut::<Assets<AnimationGraph>>()
            .insert(g, graph);
        let stale_both = encode(&app);
        assert_ne!(stale_clip, stale_both);
        (current, stale_clip, stale_both)
    };
    assert_eq!(run(0), run(3));
}

#[test]
fn property_spring_clears_when_the_new_pose_has_no_transform_channels() {
    let mut app = app();
    let w = app.world_mut().unwrap();
    let a = once(w, 1000, [translation(None, [(0, Vec3::ZERO)])]);
    let b = once(w, 1000, [translation(None, [(0, 8.0 * Vec3::X)])]);
    let empty = once(w, 1000, []);
    let g = graph(
        w,
        machine([("a", a), ("b", b), ("empty", empty)], vec![]),
        [],
    );
    let e = w
        .spawn((Transform::IDENTITY, AnimationGraphPlayer::new(g)))
        .id();
    app.step_fixed_simulation(ms(25)).unwrap();
    app.world_mut()
        .unwrap()
        .get_mut::<AnimationGraphPlayer>(e)
        .unwrap()
        .inertialize_state("root", "b", 0.12)
        .unwrap();
    app.step_fixed_simulation(ms(25)).unwrap();
    assert!(player(&app, e).is_inertializing());
    let mut p = app
        .world_mut()
        .unwrap()
        .get_mut::<AnimationGraphPlayer>(e)
        .unwrap();
    p.set_update_cadence(AnimationUpdateCadence::offscreen());
    p.travel_state("root", "empty").unwrap();
    app.step_fixed_simulation(ms(25)).unwrap();
    assert_eq!(player(&app, e).current_state(), Some("empty"));
    assert!(player(&app, e).is_inertializing());
    app.world_mut()
        .unwrap()
        .get_mut::<AnimationGraphPlayer>(e)
        .unwrap()
        .set_update_cadence(AnimationUpdateCadence::EVERY_TICK);
    app.step_fixed_simulation(ms(25)).unwrap();
    assert!(!player(&app, e).is_inertializing());
}

#[test]
fn extreme_speed_and_elapsed_overflow_leave_playback_resumable() {
    for mode in [Loop, nara_animation::PropertyPlaybackMode::PingPong] {
        let mut app = app();
        let w = app.world_mut().unwrap();
        let h = add_asset(
            w,
            clip(
                100,
                mode,
                [translation(None, [(0, Vec3::ZERO), (100, Vec3::X)])],
                &[],
            ),
        )
        .unwrap();
        let mut p = AnimationPlayer::new(h);
        p.set_speed(f32::MAX).unwrap();
        let e = w.spawn((Transform::IDENTITY, p)).id();
        let g = graph(w, ClipNode::new(h).with_speed(f32::MAX).into(), []);
        let ge = w
            .spawn((Transform::IDENTITY, AnimationGraphPlayer::new(g)))
            .id();
        app.step_fixed_simulation(ms(10)).unwrap();
        assert!(player(&app, ge).error().is_none());
        assert_eq!(pose(&app, ge).translation, Vec3::ZERO);
        let w = app.world_mut().unwrap();
        let mut p = w.get_mut::<AnimationPlayer>(e).unwrap();
        assert_eq!(p.elapsed(), Duration::ZERO);
        p.set_speed(1.).unwrap();
        app.step_fixed_simulation(ms(10)).unwrap();
        assert_eq!(
            app.world().get::<AnimationPlayer>(e).unwrap().elapsed(),
            ms(10)
        );
        let start = Duration::MAX - ms(1);
        app.world_mut()
            .unwrap()
            .get_mut::<AnimationPlayer>(e)
            .unwrap()
            .seek(start);
        app.step_fixed_simulation(ms(10)).unwrap();
        let period = if mode == Loop { ms(100) } else { ms(200) };
        let expected = Duration::from_nanos_u128(start.as_nanos() % period.as_nanos()) + ms(10);
        assert_eq!(
            app.world().get::<AnimationPlayer>(e).unwrap().elapsed(),
            expected
        );
    }
}
