use nara_sprite_anim::*;
use std::{sync::Arc, time::Duration};

fn sample_frame() -> Frame {
    Frame::new(TextureRegion::FULL, Duration::from_millis(10))
        .unwrap()
        .with_layout(FrameLayout {
            source_size: [10, 16],
            sprite_source_offset: [1, 4],
            trimmed_size: [8, 10],
            pivot: Some([5., 13.]),
            sockets: [("hand".into(), [7., 8.])].into(),
        })
        .unwrap()
}

#[test]
fn shared_layout_survives_mutation_and_codecs() {
    let frame = sample_frame();
    let layout = frame.layout().unwrap().clone();
    let edited = frame
        .clone()
        .with_optional_event(Some("hit"))
        .unwrap()
        .with_duration(Duration::from_millis(9))
        .unwrap()
        .with_region(TextureRegion::FULL)
        .unwrap();
    assert!(Arc::ptr_eq(edited.layout().unwrap(), &layout));
    assert_eq!(edited.event(), Some("hit"));
    assert_eq!(
        edited.clone().clear_event(),
        edited.clone().with_optional_event(None).unwrap()
    );
    assert_eq!(
        frame
            .clone()
            .with_shared_layout(None)
            .unwrap()
            .with_shared_layout(Some(layout))
            .unwrap(),
        frame
    );
    let set = SpriteAnimationSet::new([(
        "walk".into(),
        Clip::new(PlaybackMode::Loop, [frame, edited]).unwrap(),
    )])
    .unwrap();
    #[cfg(feature = "authoring")]
    assert_eq!(
        SpriteAnimationSet::from_ron(&set.to_ron().unwrap()).unwrap(),
        set
    );
    assert_eq!(
        SpriteAnimationSet::from_cooked(&set.encode_cooked().unwrap()).unwrap(),
        set
    );
}

#[test]
fn full_directional_set_round_trips_at_both_limits() {
    let clip = Clip::new(PlaybackMode::Loop, vec![sample_frame(); 64]).unwrap();
    let set =
        SpriteAnimationSet::new((0..256).map(|i| (format!("state{i}"), clip.clone()))).unwrap();
    let mut bytes = set.encode_cooked().unwrap();
    assert_eq!(SpriteAnimationSet::from_cooked(&bytes).unwrap(), set);
    bytes[6] = 1;
    assert!(matches!(
        SpriteAnimationSet::from_cooked(&bytes),
        Err(SpriteAnimationAssetError::Clip(ClipError::TooManyClips))
    ));
    #[cfg(feature = "authoring")]
    assert_eq!(
        SpriteAnimationSet::from_ron(&set.to_ron().unwrap()).unwrap(),
        set
    );
}

#[cfg(feature = "runtime")]
#[test]
fn playback_and_mirrored_socket_queries_need_no_renderer() {
    use nara_core::Vec2;
    let mut app = nara_app::App::new();
    app.add_plugins((nara_asset::AssetPlugin, SpriteAnimationPlugin))
        .unwrap();
    let clip = Clip::new(PlaybackMode::Loop, [sample_frame(), sample_frame()]).unwrap();
    let world = app.world_mut().unwrap();
    let set = nara_asset::add_asset(
        world,
        SpriteAnimationSet::new([("walk".into(), clip)]).unwrap(),
    )
    .unwrap();
    let entity = world.spawn(SpriteAnimator::new(set, "walk")).id();
    app.update_with_delta(Duration::from_millis(11)).unwrap();
    let state = app.world().get::<SpriteFrameState>(entity).unwrap();
    assert_eq!(state.frame_index, 1);
    assert_eq!(state.region, Some(TextureRegion::FULL));
    assert_eq!(
        state.socket_local_point("hand", Vec2::new(10., 16.), Vec2::ZERO, true, false),
        Some(Vec2::new(-2., 5.))
    );
}

#[cfg(feature = "runtime")]
#[test]
fn fixed_digest_covers_frame_index_and_canonical_layout() {
    let mut app = nara_app::App::new();
    app.add_plugins((nara_asset::AssetPlugin, SpriteAnimationPlugin))
        .unwrap();
    let clip = Clip::new(PlaybackMode::Loop, [sample_frame()]).unwrap();
    let world = app.world_mut().unwrap();
    let set = nara_asset::add_asset(
        world,
        SpriteAnimationSet::new([("walk".into(), clip)]).unwrap(),
    )
    .unwrap();
    let e = world
        .spawn(SpriteAnimator::new(set, "walk").with_clock(SpriteAnimationClock::Fixed))
        .id();
    let mut digest = |index, x| {
        let mut layout = sample_frame().layout().unwrap().as_ref().clone();
        layout.sockets.insert("hand".into(), [x, 8.]);
        app.world_mut()
            .unwrap()
            .entity_mut(e)
            .insert(SpriteFrameState {
                region: Some(TextureRegion::FULL),
                frame_index: index,
                layout: Some(Arc::new(layout)),
            });
        let mut out = nara_app::FixedBytes::new(&|_| Some(0));
        app.encode_fixed_checkpoints(&[e], &mut out);
        out.finish()
    };
    let original = digest(0, 0.);
    assert_eq!(original, digest(0, -0.));
    assert_ne!(original, digest(1, 0.));
    assert_ne!(original, digest(0, 1.));
}

#[test]
fn every_frame_including_plain_frames_requires_a_layout_flag() {
    let clip = Clip::new(
        PlaybackMode::Once,
        [Frame::new(TextureRegion::FULL, Duration::from_millis(10)).unwrap()],
    )
    .unwrap();
    let set = SpriteAnimationSet::new([("idle".into(), clip)]).unwrap();
    let mut bytes = set.encode_cooked().unwrap();
    assert_eq!(&bytes[4..6], &1u16.to_le_bytes());
    bytes[4] = 2;
    assert!(matches!(
        SpriteAnimationSet::from_cooked(&bytes),
        Err(SpriteAnimationAssetError::UnsupportedVersion(2))
    ));
    bytes[4] = 1;
    assert_eq!(bytes.pop(), Some(0));
    assert!(SpriteAnimationSet::from_cooked(&bytes).is_err());
    bytes.push(2);
    assert!(SpriteAnimationSet::from_cooked(&bytes).is_err());
}

#[cfg(feature = "scene")]
#[test]
fn authored_missing_clip_clears_sample_and_waits() {
    use nara_asset::{AssetProductRef, AssetServer, Assets};
    use nara_scene::components::SpriteAnimatorSource;
    let mut app = nara_app::App::new();
    app.add_plugins((nara_asset::AssetPlugin, SpriteAnimationPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    let id = "41000000-0000-4000-8000-000000000001".parse().unwrap();
    let handle = world
        .resource_mut::<AssetServer>()
        .reserve_product(AssetProductRef::primary(id))
        .unwrap();
    let clip = Clip::new(PlaybackMode::Loop, [sample_frame()]).unwrap();
    world.resource_mut::<Assets<SpriteAnimationSet>>().insert(
        handle,
        SpriteAnimationSet::new([("walk".into(), clip)]).unwrap(),
    );
    let e = world
        .spawn(SpriteAnimatorSource {
            set: id,
            clip: "walk".into(),
        })
        .id();
    app.update_with_delta(Duration::from_millis(1)).unwrap();
    assert!(
        app.world()
            .get::<SpriteFrameState>(e)
            .unwrap()
            .layout
            .is_some()
    );
    app.world_mut()
        .unwrap()
        .get_mut::<SpriteAnimatorSource>(e)
        .unwrap()
        .clip = "missing".into();
    app.update_with_delta(Duration::from_millis(12)).unwrap();
    let a = app.world().get::<SpriteAnimator>(e).unwrap();
    assert_eq!(a.clip(), "missing");
    assert!(!a.is_playing());
    assert_eq!(a.elapsed(), Duration::ZERO);
    assert_eq!(
        app.world().get::<SpriteFrameState>(e).unwrap(),
        &SpriteFrameState::default()
    );
}
#[cfg(feature = "runtime")]
#[test]
fn repeated_markers_are_shared_and_bounded_per_step() {
    let mut app = nara_app::App::new();
    app.add_plugins((nara_asset::AssetPlugin, SpriteAnimationPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    let frame = Frame::new(TextureRegion::FULL, Duration::from_nanos(1))
        .unwrap()
        .with_event("hit")
        .unwrap();
    let clip = Clip::new(PlaybackMode::Loop, [frame]).unwrap();
    let set = nara_asset::add_asset(
        world,
        SpriteAnimationSet::new([("walk".into(), clip)]).unwrap(),
    )
    .unwrap();
    for _ in 0..8 {
        world.spawn(SpriteAnimator::new(set, "walk"));
    }
    app.update_with_delta(Duration::from_millis(10)).unwrap();
    let messages = app
        .world()
        .resource::<nara_ecs::Messages<SpriteAnimationEvent>>();
    let mut cursor = messages.get_cursor();
    let events: Vec<_> = cursor.read(messages).collect();
    assert_eq!(events.len(), MAX_STEP_MARKERS);
    let diagnostics = app
        .world()
        .resource::<nara_ecs::Messages<SpriteMarkerOverflow>>();
    assert_eq!(
        diagnostics
            .get_cursor()
            .read(diagnostics)
            .copied()
            .collect::<Vec<_>>(),
        [SpriteMarkerOverflow {
            truncated_animators: 8
        }]
    );
    let SpriteAnimationEvent::FrameMarker { clip, marker, .. } = events[0] else {
        panic!()
    };
    for e in &events[..MAX_STEP_MARKERS] {
        let SpriteAnimationEvent::FrameMarker {
            clip: c, marker: m, ..
        } = e
        else {
            panic!()
        };
        assert!(Arc::ptr_eq(clip, c) && Arc::ptr_eq(marker, m));
    }
}

#[cfg(feature = "runtime")]
#[test]
fn fixed_marker_budget_is_stable_across_spawn_order_and_checkpoint_replay() {
    use nara_app::{App, FixedEventLog, FixedMessage, FixedTime};
    use nara_scene::EntityIdentity;

    fn step(app: &mut App) -> (Vec<nara_core::EntityUuid>, Vec<SpriteMarkerOverflow>) {
        app.step_fixed(Duration::from_millis(10)).unwrap();
        let world = app.world();
        let tick = world.resource::<FixedTime>().tick();
        let ids = world
            .resource::<FixedEventLog<FixedMessage<SpriteAnimationEvent>>>()
            .at(tick)
            .iter()
            .map(|event| {
                let SpriteAnimationEvent::FrameMarker { entity, .. } = &event.0 else {
                    panic!("unexpected event")
                };
                world.get::<EntityIdentity>(*entity).unwrap().0
            })
            .collect();
        let diagnostics = world
            .resource::<FixedEventLog<FixedMessage<SpriteMarkerOverflow>>>()
            .at(tick)
            .iter()
            .map(|event| event.0)
            .collect();
        (ids, diagnostics)
    }

    fn run(
        order: impl Iterator<Item = u32>,
    ) -> (Vec<nara_core::EntityUuid>, Vec<SpriteMarkerOverflow>) {
        let mut app = App::new();
        app.add_plugins((nara_asset::AssetPlugin, SpriteAnimationPlugin))
            .unwrap();
        let world = app.world_mut().unwrap();
        let frame = Frame::new(TextureRegion::FULL, Duration::from_nanos(1))
            .unwrap()
            .with_event("hit")
            .unwrap();
        let clip = Clip::new(PlaybackMode::Loop, [frame]).unwrap();
        let handle = nara_asset::add_asset(
            world,
            SpriteAnimationSet::new([("walk".into(), clip)]).unwrap(),
        )
        .unwrap();
        for ordinal in order {
            let uuid = format!("41000000-0000-4000-8000-{ordinal:012}")
                .parse()
                .unwrap();
            world.spawn((
                EntityIdentity(uuid),
                SpriteAnimator::new(handle, "walk").with_clock(SpriteAnimationClock::Fixed),
            ));
        }
        let checkpoint = app.capture_fixed_timeline().unwrap();
        let first = step(&mut app);
        assert_eq!(first.0.len(), MAX_STEP_MARKERS);
        assert_eq!(
            first.1,
            [SpriteMarkerOverflow {
                truncated_animators: 6
            }]
        );
        assert!(first.0.windows(2).all(|ids| ids[0] <= ids[1]));
        app.restore_fixed_timeline(&checkpoint).unwrap();
        assert_eq!(step(&mut app), first);
        first
    }

    assert_eq!(run(1..7), run((1..7).rev()));
}

#[cfg(feature = "runtime")]
#[test]
fn fixed_sampling_breaks_equal_identity_ties_in_local_entity_order() {
    use nara_scene::EntityIdentity;
    let mut app = nara_app::App::new();
    app.add_plugins((nara_asset::AssetPlugin, SpriteAnimationPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    let clip = Clip::new(PlaybackMode::Loop, [sample_frame()]).unwrap();
    let handle = nara_asset::add_asset(
        world,
        SpriteAnimationSet::new([("walk".into(), clip)]).unwrap(),
    )
    .unwrap();
    let identity = EntityIdentity("41000000-0000-4000-8000-000000000001".parse().unwrap());
    let animator = || SpriteAnimator::new(handle, "walk").with_clock(SpriteAnimationClock::Fixed);
    let runtime = world.spawn(animator()).id();
    let mut authored = [
        world.spawn((animator(), identity)).id(),
        world.spawn((animator(), identity)).id(),
    ];
    authored.sort_unstable();
    app.step_fixed(Duration::from_millis(10)).unwrap();
    assert_eq!(
        app.world().resource::<SampledSpriteFrames>().entities(),
        &[authored[0], authored[1], runtime]
    );
}

#[cfg(feature = "runtime")]
#[test]
fn steady_idle_animators_skip_resampling_and_resume_immediately_on_mutation() {
    use nara_asset::Assets;
    use nara_core::Vec2;
    use nara_scene::EntityIdentity;

    let mut app = nara_app::App::new();
    app.add_plugins((nara_asset::AssetPlugin, SpriteAnimationPlugin))
        .unwrap();

    let region_a = TextureRegion::new(Vec2::ZERO, Vec2::splat(0.5));
    let region_b = TextureRegion::new(Vec2::splat(0.5), Vec2::splat(0.5));
    let region_c = TextureRegion::new(Vec2::new(0.25, 0.25), Vec2::splat(0.5));
    let frame_a = Frame::new(region_a, Duration::from_millis(10)).unwrap();
    let frame_b = Frame::new(region_b, Duration::from_millis(10)).unwrap();
    let frame_c = Frame::new(region_c, Duration::from_millis(10)).unwrap();
    let once_clip = Clip::new(PlaybackMode::Once, [frame_a.clone(), frame_b]).unwrap();
    let alt_clip = Clip::new(PlaybackMode::Once, [frame_c]).unwrap();
    let loop_clip = Clip::new(PlaybackMode::Loop, [frame_a]).unwrap();

    let world = app.world_mut().unwrap();
    let handle = nara_asset::add_asset(
        world,
        SpriteAnimationSet::new([
            ("once".into(), once_clip),
            ("alt".into(), alt_clip),
            ("loop".into(), loop_clip),
        ])
        .unwrap(),
    )
    .unwrap();

    let mut paused_anim = SpriteAnimator::new(handle, "once");
    paused_anim.pause();
    let paused = world.spawn(paused_anim).id();
    let completed = world.spawn(SpriteAnimator::new(handle, "once")).id();

    // Tick 1: paused gets initial projection (frame 0) and once completes to frame 1.
    app.update_with_delta(Duration::from_millis(25)).unwrap();
    assert!(
        app.world()
            .get::<SpriteAnimator>(completed)
            .unwrap()
            .is_completed()
    );
    assert_eq!(
        app.world().get::<SpriteFrameState>(paused).unwrap().region,
        Some(region_a)
    );
    assert_eq!(
        app.world()
            .get::<SpriteFrameState>(completed)
            .unwrap()
            .region,
        Some(region_b)
    );

    // Tick 2+: both animators are steady Paused / Completed -> SampledSpriteFrames stays empty!
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    assert!(
        app.world()
            .resource::<SampledSpriteFrames>()
            .entities()
            .is_empty(),
        "steady paused/completed animators should not populate SampledSpriteFrames"
    );
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    assert!(
        app.world()
            .resource::<SampledSpriteFrames>()
            .entities()
            .is_empty()
    );

    // Calling .play("alt") on paused immediately resamples in TaskUpdate and advances in Update.
    app.world_mut()
        .unwrap()
        .get_mut::<SpriteAnimator>(paused)
        .unwrap()
        .play("alt");
    app.update_with_delta(Duration::from_millis(1)).unwrap();
    assert_eq!(
        app.world().get::<SpriteFrameState>(paused).unwrap().region,
        Some(region_c)
    );
    assert_eq!(
        app.world().resource::<SampledSpriteFrames>().entities(),
        &[paused]
    );

    // Calling .restart() on completed immediately resamples back to frame 0 (region_a).
    app.world_mut()
        .unwrap()
        .get_mut::<SpriteAnimator>(completed)
        .unwrap()
        .restart();
    app.update_with_delta(Duration::from_millis(1)).unwrap();
    assert_eq!(
        app.world()
            .get::<SpriteFrameState>(completed)
            .unwrap()
            .region,
        Some(region_a)
    );
    assert!(
        app.world()
            .resource::<SampledSpriteFrames>()
            .entities()
            .contains(&completed)
    );

    // Let both complete and reach steady state again.
    app.update_with_delta(Duration::from_millis(25)).unwrap();
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    assert!(
        app.world()
            .get::<SpriteAnimator>(paused)
            .unwrap()
            .is_completed()
    );
    assert!(
        app.world()
            .get::<SpriteAnimator>(completed)
            .unwrap()
            .is_completed()
    );
    assert!(
        app.world()
            .resource::<SampledSpriteFrames>()
            .entities()
            .is_empty()
    );

    // Mutating Assets<SpriteAnimationSet> forces a full resample even for idle animators.
    let updated_region = TextureRegion::new(Vec2::new(0.1, 0.2), Vec2::new(0.3, 0.4));
    let updated_frame = Frame::new(updated_region, Duration::from_millis(10)).unwrap();
    let updated_set = SpriteAnimationSet::new([
        (
            "once".into(),
            Clip::new(PlaybackMode::Once, [updated_frame.clone()]).unwrap(),
        ),
        (
            "alt".into(),
            Clip::new(PlaybackMode::Once, [updated_frame.clone()]).unwrap(),
        ),
        (
            "loop".into(),
            Clip::new(PlaybackMode::Loop, [updated_frame]).unwrap(),
        ),
    ])
    .unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<Assets<SpriteAnimationSet>>()
        .insert(handle, updated_set);
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    assert_eq!(
        app.world().get::<SpriteFrameState>(paused).unwrap().region,
        Some(updated_region)
    );
    assert_eq!(
        app.world()
            .get::<SpriteFrameState>(completed)
            .unwrap()
            .region,
        Some(updated_region)
    );

    // Next untouched tick returns to empty SampledSpriteFrames.
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    assert!(
        app.world()
            .resource::<SampledSpriteFrames>()
            .entities()
            .is_empty()
    );

    // Tie-breaking preservation on Fixed clock with mixed idle + active animators.
    let world = app.world_mut().unwrap();
    let identity = EntityIdentity("41000000-0000-4000-8000-000000000002".parse().unwrap());
    let mut fixed_idle =
        SpriteAnimator::new(handle, "loop").with_clock(SpriteAnimationClock::Fixed);
    fixed_idle.pause();
    let idle_e = world.spawn((fixed_idle, identity)).id();
    let active_runtime = world
        .spawn(SpriteAnimator::new(handle, "loop").with_clock(SpriteAnimationClock::Fixed))
        .id();
    let mut active_authored = [
        world
            .spawn((
                SpriteAnimator::new(handle, "loop").with_clock(SpriteAnimationClock::Fixed),
                identity,
            ))
            .id(),
        world
            .spawn((
                SpriteAnimator::new(handle, "loop").with_clock(SpriteAnimationClock::Fixed),
                identity,
            ))
            .id(),
    ];
    active_authored.sort_unstable();
    // Tick 1 projects idle_e too; Tick 2 skips idle_e and preserves exact tie-breaking for active.
    app.step_fixed(Duration::from_millis(10)).unwrap();
    assert!(
        app.world()
            .resource::<SampledSpriteFrames>()
            .entities()
            .contains(&idle_e)
    );
    app.step_fixed(Duration::from_millis(10)).unwrap();
    assert_eq!(
        app.world().resource::<SampledSpriteFrames>().entities(),
        &[active_authored[0], active_authored[1], active_runtime]
    );
}

#[cfg(feature = "runtime")]
#[test]
fn o20_9fix_idle_animators_reconcile_after_disabled_hot_reload_rollback_and_frame_overwrite() {
    use nara_asset::Assets;
    use nara_core::Vec2;
    use nara_ecs::Disabled;

    let mut app = nara_app::App::new();
    app.add_plugins((nara_asset::AssetPlugin, SpriteAnimationPlugin))
        .unwrap();

    let region_v1_a = TextureRegion::new(Vec2::ZERO, Vec2::splat(0.25));
    let region_v1_b = TextureRegion::new(Vec2::splat(0.25), Vec2::splat(0.25));
    let region_v2_a = TextureRegion::new(Vec2::splat(0.5), Vec2::splat(0.25));
    let region_v2_b = TextureRegion::new(Vec2::splat(0.75), Vec2::splat(0.25));

    let make_set = |ra: TextureRegion, rb: TextureRegion| {
        let fa = Frame::new(ra, Duration::from_millis(10)).unwrap();
        let fb = Frame::new(rb, Duration::from_millis(10)).unwrap();
        SpriteAnimationSet::new([(
            "once".into(),
            Clip::new(PlaybackMode::Once, [fa, fb]).unwrap(),
        )])
        .unwrap()
    };

    let world = app.world_mut().unwrap();
    let handle = nara_asset::add_asset(world, make_set(region_v1_a, region_v1_b)).unwrap();

    let mut paused_virt = SpriteAnimator::new(handle, "once");
    paused_virt.pause();
    let paused_virt_e = world.spawn(paused_virt).id();
    let completed_virt_e = world.spawn(SpriteAnimator::new(handle, "once")).id();

    let mut paused_fixed =
        SpriteAnimator::new(handle, "once").with_clock(SpriteAnimationClock::Fixed);
    paused_fixed.pause();
    let paused_fixed_e = world.spawn(paused_fixed).id();
    let completed_fixed_e = world
        .spawn(SpriteAnimator::new(handle, "once").with_clock(SpriteAnimationClock::Fixed))
        .id();

    // Tick 1: project paused animators to v1 frame 0 and complete Once animators to v1 frame 1.
    app.step_fixed(Duration::from_millis(25)).unwrap();
    app.update_with_delta(Duration::from_millis(25)).unwrap();
    assert_eq!(
        app.world()
            .get::<SpriteFrameState>(paused_virt_e)
            .unwrap()
            .region,
        Some(region_v1_a)
    );
    assert_eq!(
        app.world()
            .get::<SpriteFrameState>(completed_virt_e)
            .unwrap()
            .region,
        Some(region_v1_b)
    );
    assert_eq!(
        app.world()
            .get::<SpriteFrameState>(paused_fixed_e)
            .unwrap()
            .region,
        Some(region_v1_a)
    );
    assert_eq!(
        app.world()
            .get::<SpriteFrameState>(completed_fixed_e)
            .unwrap()
            .region,
        Some(region_v1_b)
    );
    assert!(
        app.world()
            .get::<SpriteAnimator>(completed_virt_e)
            .unwrap()
            .is_completed()
    );
    assert!(
        app.world()
            .get::<SpriteAnimator>(completed_fixed_e)
            .unwrap()
            .is_completed()
    );

    // Capture FixedCheckpoint while fixed animators hold v1 frames.
    let checkpoint = app.capture_fixed_timeline().unwrap();

    // (a) Disable virtual paused + completed animators across hot-reload, let assets.is_changed()
    // clear over two updates, then re-enable: both must reconcile to v2!
    {
        let world = app.world_mut().unwrap();
        world.entity_mut(paused_virt_e).insert(Disabled);
        world.entity_mut(completed_virt_e).insert(Disabled);
        world
            .resource_mut::<Assets<SpriteAnimationSet>>()
            .insert(handle, make_set(region_v2_a, region_v2_b));
    }
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    // Active fixed animators already updated to v2; disabled virtual animators still hold v1.
    assert_eq!(
        app.world()
            .get::<SpriteFrameState>(paused_fixed_e)
            .unwrap()
            .region,
        Some(region_v2_a)
    );
    assert_eq!(
        app.world()
            .get::<SpriteFrameState>(completed_fixed_e)
            .unwrap()
            .region,
        Some(region_v2_b)
    );
    assert_eq!(
        app.world()
            .get::<SpriteFrameState>(paused_virt_e)
            .unwrap()
            .region,
        Some(region_v1_a)
    );

    // Re-enable virtual animators after assets.is_changed() is already false.
    {
        let world = app.world_mut().unwrap();
        world.entity_mut(paused_virt_e).remove::<Disabled>();
        world.entity_mut(completed_virt_e).remove::<Disabled>();
    }
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    assert_eq!(
        app.world()
            .get::<SpriteFrameState>(paused_virt_e)
            .unwrap()
            .region,
        Some(region_v2_a),
        "re-enabled paused animator must reconcile to hot-reloaded v2 asset"
    );
    assert_eq!(
        app.world()
            .get::<SpriteFrameState>(completed_virt_e)
            .unwrap()
            .region,
        Some(region_v2_b),
        "re-enabled completed animator must reconcile to hot-reloaded v2 asset"
    );
    // Steady state immediately returns to zero churn.
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    assert!(
        app.world()
            .resource::<SampledSpriteFrames>()
            .entities()
            .is_empty()
    );

    // (b) Restore FixedCheckpoint captured on v1 while live asset is v2 (and assets.is_changed()
    // is false): restored fixed animators must reconcile to v2 on both TaskUpdate and step_fixed!
    app.restore_fixed_timeline(&checkpoint).unwrap();
    assert_eq!(
        app.world()
            .get::<SpriteFrameState>(paused_fixed_e)
            .unwrap()
            .region,
        Some(region_v1_a)
    );
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    assert_eq!(
        app.world()
            .get::<SpriteFrameState>(paused_fixed_e)
            .unwrap()
            .region,
        Some(region_v2_a),
        "paused fixed animator must reconcile to v2 after checkpoint restore"
    );
    assert_eq!(
        app.world()
            .get::<SpriteFrameState>(completed_fixed_e)
            .unwrap()
            .region,
        Some(region_v2_b),
        "completed fixed animator must reconcile to v2 after checkpoint restore"
    );

    // Also verify direct `step_fixed` reconciliation right after checkpoint restore (without TaskUpdate).
    app.restore_fixed_timeline(&checkpoint).unwrap();
    assert_eq!(
        app.world()
            .get::<SpriteFrameState>(paused_fixed_e)
            .unwrap()
            .region,
        Some(region_v1_a)
    );
    app.step_fixed(Duration::from_millis(16)).unwrap();
    assert_eq!(
        app.world()
            .get::<SpriteFrameState>(paused_fixed_e)
            .unwrap()
            .region,
        Some(region_v2_a),
        "step_fixed must reconcile paused fixed animator to v2 after checkpoint restore"
    );
    assert_eq!(
        app.world()
            .get::<SpriteFrameState>(completed_fixed_e)
            .unwrap()
            .region,
        Some(region_v2_b),
        "step_fixed must reconcile completed fixed animator to v2 after checkpoint restore"
    );

    // (c) External `entity.insert(SpriteFrameState::default())` overwrite while paused must
    // self-heal cleanly without breaking steady-state zero-churn.
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    assert!(
        app.world()
            .resource::<SampledSpriteFrames>()
            .entities()
            .is_empty()
    );
    app.world_mut()
        .unwrap()
        .entity_mut(paused_virt_e)
        .insert(SpriteFrameState::default());
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    assert_eq!(
        app.world()
            .get::<SpriteFrameState>(paused_virt_e)
            .unwrap()
            .region,
        Some(region_v2_a),
        "external SpriteFrameState overwrite while paused must self-heal"
    );
    // Next untouched tick returns to zero churn!
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    assert!(
        app.world()
            .resource::<SampledSpriteFrames>()
            .entities()
            .is_empty(),
        "steady state after self-heal must stay zero-churn"
    );
}
