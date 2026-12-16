use super::*;
use crate::image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat};
use nara_ecs::bevy_ecs::system::SystemState;

#[test]
fn asset_store_publishes_the_usable_image_before_the_system_returns() {
    let mut world = World::new();
    world.init_resource::<AssetServer>();
    world.init_resource::<Assets<ImageAsset>>();
    world.init_resource::<AssetStates>();
    world.init_resource::<AssetEvents>();
    let mut system = SystemState::<AssetStore<ImageAsset>>::new(&mut world);
    let mut store = system.get_mut(&mut world).unwrap();
    let image = ImageAsset::new(
        ImageExtent {
            width: 1,
            height: 1,
        },
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        vec![1, 2, 3, 255],
    )
    .unwrap();
    let handle = store.add(image).unwrap();
    let version = store
        .states
        .state(handle.id())
        .unwrap()
        .usable_version()
        .unwrap();
    assert_eq!(store.get(handle).unwrap().pixels(), &[1, 2, 3, 255]);
    assert!(store.get_mut(handle).unwrap().is_some());
    assert_ne!(
        store.states.state(handle.id()).unwrap().usable_version(),
        Some(version)
    );
    assert!(store.remove(handle).unwrap().is_some());
    assert!(
        store
            .states
            .state(handle.id())
            .unwrap()
            .usable_version()
            .is_none()
    );
}

#[test]
fn asset_batch_preflights_every_version_before_mutating_any_store() {
    let mut world = World::new();
    world.init_resource::<AssetStates>();
    world.init_resource::<AssetEvents>();
    let first = crate::allocate_anonymous_handle::<u32>().unwrap();
    let last = crate::allocate_anonymous_handle::<u64>().unwrap();
    publish_asset_version(&mut world, first, 9, AssetVersion::from_raw(1));
    publish_asset_version(&mut world, last, 42, AssetVersion::from_raw(u64::MAX));
    let mut batch = AssetBatch::default();
    batch.stage(first, None);
    batch.stage(last, Some(43));
    let events = world.resource::<AssetEvents>().sequence();
    assert!(matches!(
        batch.commit(&mut world),
        Err(AssetStateError::VersionExhausted { .. })
    ));
    assert_eq!(world.resource::<Assets<u32>>().get(first), Some(&9));
    assert_eq!(world.resource::<Assets<u64>>().get(last), Some(&42));
    assert_eq!(world.resource::<AssetEvents>().sequence(), events);
}
