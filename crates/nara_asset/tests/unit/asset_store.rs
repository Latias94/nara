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

fn publication_world() -> World {
    let mut world = World::new();
    world.init_resource::<AssetServer>();
    world.init_resource::<AssetStates>();
    world.init_resource::<AssetEvents>();
    world
}

#[test]
fn resource_loss_during_flush_rejects_the_whole_batch() {
    for missing in 0..3 {
        let mut world = publication_world();
        let first = add_asset(&mut world, 1u8).unwrap();
        let second = add_asset(&mut world, 2u16).unwrap();
        let mut batch = AssetBatch::default();
        batch.stage(first, Some(3));
        batch.stage(second, Some(4));
        let sequence = world.resource::<AssetEvents>().sequence();
        world
            .commands()
            .queue(move |world: &mut World| match missing {
                0 => drop(world.remove_resource::<Assets<u16>>()),
                1 => drop(world.remove_resource::<AssetEvents>()),
                _ => drop(world.remove_resource::<AssetStates>()),
            });
        assert!(matches!(
            batch.commit(&mut world),
            Err(AssetStateError::MissingResource { .. })
        ));
        assert_eq!(world.resource::<Assets<u8>>().get(first), Some(&1));
        if let Some(events) = world.get_resource::<AssetEvents>() {
            assert_eq!(events.sequence(), sequence);
        }
    }
}

#[test]
fn product_batch_requires_the_attached_server_and_its_exact_declaration() {
    let mut world = publication_world();
    let product =
        crate::AssetProductRef::primary("0193a100-1111-7000-8000-000000000001".parse().unwrap());
    let handle = world
        .resource_mut::<AssetServer>()
        .reserve_product::<u8>(product)
        .unwrap();
    publish_asset(&mut world, handle, 7).unwrap();
    let mut batch = AssetBatch::default();
    batch.stage(handle, Some(8));
    world.resource_scope(|world, _: nara_ecs::Mut<AssetServer>| {
        assert!(matches!(
            batch.commit(world),
            Err(AssetStateError::MissingResource { .. })
        ));
    });
    assert_eq!(world.resource::<Assets<u8>>().get(handle), Some(&7));
    let mut batch = AssetBatch::default();
    batch.stage(handle, None);
    world.insert_resource(AssetServer::default());
    assert!(matches!(
        batch.commit(&mut world),
        Err(AssetStateError::UnknownAsset { .. })
    ));
    assert_eq!(world.resource::<Assets<u8>>().get(handle), Some(&7));
}

#[test]
fn diverged_path_declarations_cannot_supersede_another_rust_type() {
    let mut world = publication_world();
    let id = world
        .resource_mut::<AssetServer>()
        .reserve_path_id(crate::AssetSourcePath::new("test.bin").unwrap())
        .unwrap();
    let mut other = world.resource::<AssetServer>().clone();
    let byte = world.resource_mut::<AssetServer>().claim::<u8>(id).unwrap();
    let wide = other.claim::<u16>(id).unwrap();
    world.commands().queue(move |world: &mut World| {
        let original = world.remove_resource::<AssetServer>().unwrap();
        world.insert_resource(other);
        publish_asset(world, wide, 900).unwrap();
        world.insert_resource(original);
    });
    assert_eq!(
        publish_asset(&mut world, byte, 42),
        Err(AssetStateError::StaleCommit { id })
    );
    assert_eq!(world.resource::<Assets<u8>>().get(byte), None);
    assert_eq!(world.resource::<Assets<u16>>().get(wide), Some(&900));
}

#[test]
fn only_the_owner_can_retire_and_direct_writes_cannot_revive_snapshots() {
    use crate::{AssetResolver, AssetSlot, AssetSnapshots};
    let mut world = publication_world();
    let handle = add_asset(&mut world, 7u8).unwrap();
    let slot = AssetSlot::Handle(handle);
    let mut snapshots = AssetSnapshots::default();
    let original = snapshots.resolve(&world, &slot).unwrap();
    let mut snapshot = world.resource::<AssetServer>().clone();
    let mut detached = Assets::default();
    detached.insert(handle, 6);
    let worker = std::thread::spawn(move || {
        let mut states = AssetStates::default();
        let mut events = AssetEvents::default();
        assert_eq!(
            detached
                .retire(handle, &mut snapshot, &mut states, &mut events)
                .unwrap(),
            None
        );
        (snapshot, detached)
    });
    let mut batch = AssetBatch::default();
    batch.stage(handle, Some(8));
    batch.commit(&mut world).unwrap();
    let (snapshot, detached) = worker.join().unwrap();
    assert_eq!(snapshot.get_handle::<u8>(handle.id()), Some(handle));
    let mut system = SystemState::<AssetStore<u8>>::new(&mut world);
    assert_eq!(
        system.get_mut(&mut world).unwrap().retire(handle).unwrap(),
        Some(8)
    );
    assert_eq!(snapshot.get_handle::<u8>(handle.id()), None);
    let mut store = world.resource_mut::<Assets<u8>>();
    store.insert(handle, 9);
    assert!(!store.contains(handle));
    assert!(AssetResolver::resolve(&world, Some(&slot)).value.is_none());
    assert!(
        AssetResolver::resolve_from(Some(&slot), Some(&snapshot), None, Some(&detached))
            .value
            .is_none()
    );
    assert!(snapshots.resolve(&world, &slot).is_none());
    assert_eq!(*original, 7);
}

#[test]
fn new_preview_products_require_a_live_declaration_in_the_same_catalogue() {
    let mut world = publication_world();
    let product =
        crate::AssetProductRef::primary("0193a100-1111-7000-8000-000000000001".parse().unwrap());
    let mut preview = world.resource::<AssetServer>().clone();
    let handle = preview.reserve_product::<u8>(product).unwrap();
    let mut other = AssetServer::default();
    let foreign = other.reserve_product::<u8>(product).unwrap();
    let mut rejected = AssetBatch::default();
    rejected.stage(handle, Some(1));
    rejected.stage(foreign, Some(2));
    assert_eq!(
        rejected.commit(&mut world),
        Err(AssetStateError::UnknownAsset { id: foreign.id() })
    );
    assert!(
        world
            .resource::<AssetServer>()
            .get_product_handle::<u8>(product)
            .is_none()
    );
    assert!(world.resource::<Assets<u8>>().is_empty());
    let mut batch = AssetBatch::default();
    batch.stage(handle, Some(3));
    batch.commit(&mut world).unwrap();
    assert_eq!(
        world
            .resource::<AssetServer>()
            .get_product_handle::<u8>(product),
        Some(handle)
    );
    world.insert_resource(preview);
    assert_eq!(world.resource::<Assets<u8>>().get(handle), Some(&3));
}

#[test]
fn add_and_ensure_asset_product_resolve_with_asset_states() {
    use crate::AssetResolver;
    let mut world = publication_world();
    let first =
        crate::AssetProductRef::primary("0193a100-1111-7000-8000-000000000010".parse().unwrap());
    let second =
        crate::AssetProductRef::primary("0193a100-1111-7000-8000-000000000011".parse().unwrap());
    let third =
        crate::AssetProductRef::primary("0193a100-1111-7000-8000-000000000012".parse().unwrap());

    let handle = add_asset_product(&mut world, first, 11u32).unwrap();
    let slot = crate::AssetSlot::<u32>::Product(first);
    assert_eq!(AssetResolver::resolve(&world, Some(&slot)).value, Some(&11));

    let rev = world.resource::<Assets<u32>>().slot_revision(handle);
    world.clear_trackers();
    let same = publish_product_if_missing(&mut world, first, || 99u32).unwrap();
    assert_eq!(same, handle);
    assert_eq!(world.resource::<Assets<u32>>().slot_revision(handle), rev);
    assert!(!world.is_resource_changed::<AssetServer>());
    assert_eq!(AssetResolver::resolve(&world, Some(&slot)).value, Some(&11));

    // A panic while building the missing value must not leak a product reservation.
    let panicking =
        crate::AssetProductRef::primary("0193a100-1111-7000-8000-000000000013".parse().unwrap());
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = publish_product_if_missing::<u32>(&mut world, panicking, || panic!("boom"));
    }));
    assert!(caught.is_err());
    assert!(
        world
            .resource::<AssetServer>()
            .get_product_handle::<u32>(panicking)
            .is_none()
    );

    // A bare store insert without AssetStates is invisible to AssetResolver until published.
    let bare = world
        .resource_mut::<AssetServer>()
        .reserve_product::<u32>(second)
        .unwrap();
    world.resource_mut::<Assets<u32>>().insert(bare, 22u32);
    let second_slot = crate::AssetSlot::<u32>::Product(second);
    assert_eq!(
        AssetResolver::resolve(&world, Some(&second_slot)).value,
        None
    );
    let published = publish_product_if_missing(&mut world, second, || 22u32).unwrap();
    assert_eq!(published, bare);
    assert_eq!(
        AssetResolver::resolve(&world, Some(&second_slot)).value,
        Some(&22)
    );

    let mut system = SystemState::<AssetStore<u32>>::new(&mut world);
    let stored = system
        .get_mut(&mut world)
        .unwrap()
        .add_product(third, 33u32)
        .unwrap();
    assert_eq!(world.resource::<Assets<u32>>().get(stored), Some(&33));
    let third_slot = crate::AssetSlot::<u32>::Product(third);
    assert_eq!(
        AssetResolver::resolve(&world, Some(&third_slot)).value,
        Some(&33)
    );
}
