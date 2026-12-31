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
fn asset_batch_commits_mixed_store_edits_at_one_boundary() {
    let mut world = World::new();
    world.init_resource::<AssetStates>();
    world.init_resource::<AssetEvents>();
    let first = crate::allocate_anonymous_handle::<u32>().unwrap();
    let last = crate::allocate_anonymous_handle::<u64>().unwrap();
    publish_asset(&mut world, first, 9).unwrap();
    publish_asset(&mut world, last, 42).unwrap();
    let mut batch = AssetBatch::default();
    batch.stage(first, None);
    batch.stage(last, Some(43));
    let events = world.resource::<AssetEvents>().sequence();
    batch.commit(&mut world).unwrap();
    assert_eq!(world.resource::<Assets<u32>>().get(first), None);
    assert_eq!(world.resource::<Assets<u64>>().get(last), Some(&43));
    assert_eq!(world.resource::<AssetEvents>().sequence(), events + 2);
}

#[test]
fn retirement_during_flush_only_invalidates_its_own_tickets() {
    let mut world = World::new();
    world.init_resource::<AssetServer>();
    world.init_resource::<AssetStates>();
    world.init_resource::<AssetEvents>();
    world.init_resource::<Assets<u64>>();
    let retired = world
        .resource_mut::<AssetServer>()
        .reserve_anonymous::<u64>()
        .unwrap();
    let stale = world
        .resource::<AssetStates>()
        .prepare_commit(retired)
        .unwrap();
    world.commands().queue(move |world: &mut World| {
        let mut system = SystemState::<AssetStore<u64>>::new(world);
        system.get_mut(world).unwrap().retire(retired).unwrap();
    });
    let live = add_asset(&mut world, 42u32).unwrap();
    assert_eq!(world.resource::<Assets<u32>>().get(live), Some(&42));
    assert!(
        world
            .resource::<AssetStates>()
            .validate_commit(&stale)
            .is_err()
    );
    let sequence = world.resource::<AssetEvents>().sequence();
    let mut batch = AssetBatch::default();
    batch.stage(live, Some(0));
    batch.stage(retired, Some(5));
    assert!(batch.commit(&mut world).is_err());
    assert!(
        crate::PreparedAsset::from_value(1)
            .publish(&mut world, retired)
            .is_err()
    );
    assert_eq!(world.resource::<AssetEvents>().sequence(), sequence);
    assert_eq!(world.resource::<Assets<u32>>().get(live), Some(&42));
    assert!(!world.resource::<Assets<u64>>().contains(retired));
}
