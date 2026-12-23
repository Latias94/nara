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
