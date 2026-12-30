use nara_asset::{
    AssetEvents, AssetProductRef, AssetServer, AssetStates, Assets, Handle, TextureRef,
    allocate_anonymous_handle,
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
};
use nara_ecs::World;

fn pixel() -> ImageAsset {
    ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        vec![1, 2, 3, 255],
    )
    .unwrap()
}

fn product_world() -> (World, AssetProductRef, Handle<ImageAsset>) {
    let product = AssetProductRef::primary("0193a100-1111-7000-8000-000000000001".parse().unwrap());
    let mut server = AssetServer::new();
    let handle = server.reserve_product(product).unwrap();
    let mut assets = Assets::default();
    assets.insert(handle, pixel());
    let mut world = World::new();
    world.insert_resource(server);
    world.insert_resource(assets);
    (world, product, handle)
}

#[test]
fn a_manually_inserted_server_resolves_a_product_with_or_without_states() {
    let (mut world, product, _) = product_world();
    let texture = TextureRef::product(product);
    assert_eq!(texture.resolve(&world).unwrap().pixels(), [1, 2, 3, 255]);
    world.insert_resource(AssetStates::new());
    assert_eq!(texture.resolve(&world).unwrap().pixels(), [1, 2, 3, 255]);
    world.remove_resource::<AssetServer>().unwrap();
    assert!(texture.resolve(&world).is_none());
}

#[test]
fn a_direct_handle_only_needs_the_typed_store() {
    let mut world = World::new();
    let handle = allocate_anonymous_handle().unwrap();
    let mut assets = Assets::default();
    assets.insert(handle, pixel());
    world.insert_resource(assets);
    assert!(TextureRef::handle(handle).resolve(&world).is_some());
}

#[test]
fn a_failed_initial_load_hides_an_unpublished_value() {
    let (mut world, product, handle) = product_world();
    let mut states = AssetStates::new();
    states.set_loading(handle.id(), false);
    states.fail_loading(
        handle.id(),
        "initial load failed".into(),
        &mut AssetEvents::new(),
    );
    world.remove_resource::<AssetServer>().unwrap();
    world.insert_resource(states);
    assert!(TextureRef::handle(handle).resolve(&world).is_none());
    let mut standalone_states = nara_asset_core::AssetStates::new();
    world
        .resource_mut::<Assets<ImageAsset>>()
        .commit_loaded(
            handle,
            pixel(),
            &mut standalone_states,
            &mut AssetEvents::new(),
        )
        .unwrap();
    world.insert_resource(standalone_states);
    assert!(TextureRef::handle(handle).resolve(&world).is_none());
    let mut server = AssetServer::new();
    let product_handle = server.reserve_product::<ImageAsset>(product).unwrap();
    world.insert_resource(server);
    world
        .resource_mut::<Assets<ImageAsset>>()
        .insert(product_handle, pixel());
    let mut states = world.resource_mut::<AssetStates>();
    states.set_loading(product_handle.id(), false);
    states.fail_loading(
        product_handle.id(),
        "product load failed".into(),
        &mut AssetEvents::new(),
    );
    assert!(TextureRef::product(product).resolve(&world).is_none());
}

#[test]
fn a_failed_refresh_keeps_the_last_published_value() {
    let (mut world, product, handle) = product_world();
    let mut states = AssetStates::new();
    let mut events = AssetEvents::new();
    let mut assets = world.resource_mut::<Assets<ImageAsset>>();
    let version = assets
        .commit_loaded(handle, pixel(), &mut states, &mut events)
        .unwrap();
    assets
        .record_reload_failure(handle, &mut states, &mut events, "refresh failed")
        .unwrap();
    world.insert_resource(states);
    assert_eq!(
        world
            .resource::<AssetStates>()
            .state(handle.id())
            .unwrap()
            .usable_version(),
        Some(version)
    );
    assert_eq!(
        TextureRef::product(product)
            .resolve(&world)
            .unwrap()
            .pixels(),
        [1, 2, 3, 255]
    );
    assert_eq!(
        TextureRef::handle(handle).resolve(&world).unwrap().pixels(),
        [1, 2, 3, 255]
    );
}

#[test]
fn direct_store_mutation_invalidates_published_texture_ref_until_republished() {
    let (mut world, product, handle) = product_world();
    let mut states = AssetStates::new();
    let mut events = AssetEvents::new();
    world
        .resource_mut::<Assets<ImageAsset>>()
        .commit_loaded(handle, pixel(), &mut states, &mut events)
        .unwrap();
    world.insert_resource(states);
    assert!(TextureRef::product(product).resolve(&world).is_some());
    assert!(TextureRef::handle(handle).resolve(&world).is_some());

    let mutated = ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        vec![9, 9, 9, 255],
    )
    .unwrap();
    world
        .resource_mut::<Assets<ImageAsset>>()
        .insert(handle, mutated.clone());
    assert!(TextureRef::product(product).resolve(&world).is_none());
    assert!(TextureRef::handle(handle).resolve(&world).is_none());

    world.resource_scope(|world, mut states: nara_ecs::Mut<AssetStates>| {
        world
            .resource_mut::<Assets<ImageAsset>>()
            .commit_loaded(handle, mutated, &mut states, &mut events)
            .unwrap();
    });
    assert_eq!(
        TextureRef::product(product)
            .resolve(&world)
            .unwrap()
            .pixels(),
        [9, 9, 9, 255]
    );
    assert_eq!(
        TextureRef::handle(handle).resolve(&world).unwrap().pixels(),
        [9, 9, 9, 255]
    );

    let _ = world
        .resource_mut::<Assets<ImageAsset>>()
        .get_mut(handle)
        .unwrap();
    assert!(TextureRef::product(product).resolve(&world).is_none());
    assert!(TextureRef::handle(handle).resolve(&world).is_none());
}
