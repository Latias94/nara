use super::*;

#[test]
fn sixteen_players_share_one_encoding_with_identical_digest_bytes() {
    use crate::{AnimationPlayer, PropertyPlaybackMode};
    use nara_app::FixedCheckpoint;
    let mut world = World::new();
    let handle = nara_asset::allocate_anonymous_handle().unwrap();
    let clip = PropertyAnimationClip::new(
        std::time::Duration::from_secs(1),
        PropertyPlaybackMode::Once,
        vec![],
        vec![],
    )
    .unwrap();
    let mut assets = Assets::default();
    assets.insert(handle, clip);
    world.insert_resource(assets);
    let entities: Vec<_> = (0..16)
        .map(|_| world.spawn(AnimationPlayer::new(handle)).id())
        .collect();
    let mut cached = FixedBytes::new(&|_| None);
    let mut uncached = Vec::new();
    CLIP_ENCODINGS.set(0);
    for &entity in &entities {
        world
            .get::<AnimationPlayer>(entity)
            .unwrap()
            .encode(&world, entity, &mut cached);
    }
    assert_eq!(CLIP_ENCODINGS.get(), 1);
    for &entity in &entities {
        let mut single = FixedBytes::new(&|_| None);
        world
            .get::<AnimationPlayer>(entity)
            .unwrap()
            .encode(&world, entity, &mut single);
        uncached.extend(single.finish());
    }
    assert_eq!(CLIP_ENCODINGS.get(), 17);
    assert_eq!(cached.finish(), uncached);
}

#[test]
fn rotation_conflicts_use_world_independent_ordinals() {
    let encode = |padding, ordinal| {
        let mut world = World::new();
        for _ in 0..padding {
            world.spawn_empty();
        }
        let entity = world.spawn_empty().id();
        let order = |id| (id == entity).then_some(ordinal);
        let mut bytes = FixedBytes::new(&order);
        encode_property_error(
            &mut bytes,
            &crate::PropertyAnimationError::CompetingRotationTracks { entity },
        );
        (entity, bytes.finish())
    };
    let (a, first) = encode(0, 42);
    let (b, second) = encode(5, 42);
    assert_ne!(a, b);
    assert_eq!(first, second);
    assert_ne!(first, encode(0, 43).1);
}
