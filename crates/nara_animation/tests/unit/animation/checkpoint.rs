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
