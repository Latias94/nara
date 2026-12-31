use nara_asset::{AssetEvents, AssetServer, AssetStates};

use super::*;

#[test]
fn content_hash_changes_when_content_descriptor_changes() {
    let image = ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        vec![0, 0, 255, 255],
    )
    .unwrap();
    let changed = ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        vec![0, 0, 255, 255],
    )
    .unwrap();

    assert_ne!(image_content_hash(&image), image_content_hash(&changed));
}

#[test]
fn code_first_prepared_capture_binds_the_actual_slot_without_a_managed_catalog() {
    let handle = nara_asset::allocate_anonymous_handle::<ImageAsset>().unwrap();
    let mut images = Assets::default();
    let mut states = AssetStates::default();
    let mut events = AssetEvents::default();
    let image = |pixels: Vec<u8>| {
        ImageAsset::new(
            ImageExtent::new(1, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Srgb,
            pixels,
        )
        .unwrap()
    };
    assert!(PreparedImageSnapshot::capture(handle, &images, &states).is_none());
    images
        .commit_loaded(
            handle,
            image(vec![255, 0, 0, 255]),
            &mut states,
            &mut events,
        )
        .unwrap();
    let first = PreparedImageSnapshot::capture(handle, &images, &states).unwrap();
    let same = PreparedImageSnapshot::capture(handle, &images, &states).unwrap();
    assert_eq!(first.identity(), same.identity());
    assert_eq!(
        first.resource().pixels().as_ptr(),
        same.resource().pixels().as_ptr()
    );

    images.insert(handle, image(vec![0, 255, 0, 255]));
    assert!(PreparedImageSnapshot::capture(handle, &images, &states).is_none());
    images
        .commit_loaded(
            handle,
            image(vec![0, 255, 0, 255]),
            &mut states,
            &mut events,
        )
        .unwrap();
    let second = PreparedImageSnapshot::capture(handle, &images, &states).unwrap();
    assert_ne!(
        first.identity().asset_version(),
        second.identity().asset_version()
    );
    assert_ne!(
        first.identity().content_hash(),
        second.identity().content_hash()
    );
    assert_ne!(
        first.identity().slot_revision(),
        second.identity().slot_revision()
    );
    assert_eq!(first.resource().pixels(), &[255, 0, 0, 255]);
    assert_eq!(second.resource().pixels(), &[0, 255, 0, 255]);

    let mut prepared = PreparedImages::default();
    assert!(prepared.insert(first.clone()).is_none());
    let retained = prepared.get(image_resource_key(handle)).unwrap().clone();
    assert_eq!(prepared.insert(second.clone()), Some(first));
    drop(images);
    drop(prepared);
    assert_eq!(retained.resource().pixels(), &[255, 0, 0, 255]);
    assert_eq!(second.resource().pixels(), &[0, 255, 0, 255]);
}

#[test]
fn anonymous_image_added_to_the_store_uses_its_slot_revision() {
    let mut images = Assets::default();
    let states = AssetStates::default();
    let image = |pixels| {
        ImageAsset::new(
            ImageExtent::new(1, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Srgb,
            pixels,
        )
        .unwrap()
    };
    let mut server = AssetServer::default();
    let handle = images
        .add(&mut server, image(vec![255, 0, 0, 255]))
        .unwrap();
    let first = PreparedImageSnapshot::capture(handle, &images, &states).unwrap();
    assert_eq!(first.identity().asset_version(), AssetVersion::ZERO);
    images.insert(handle, image(vec![0, 255, 0, 255]));
    let second = PreparedImageSnapshot::capture(handle, &images, &states).unwrap();
    assert_ne!(
        first.identity().slot_revision(),
        second.identity().slot_revision()
    );
    assert_eq!(second.resource().pixels(), &[0, 255, 0, 255]);
}

#[cfg(all(
    feature = "image-runtime",
    feature = "render-prepare",
    not(target_family = "wasm")
))]
#[test]
fn unpublished_loading_and_failed_images_stay_unprepared() {
    use crate::image::{ImagePlugin, ImagePreparePlugin};
    use nara_app::App;
    use nara_asset::{
        AssetAppExt, AssetPlugin, LoadState, NpakEntryKind, RuntimeAssetMode, RuntimeAssetSource,
        load_asset_sync, source::asset_id_path,
    };
    use nara_core::vfs::MemoryAssetSource;

    let id = "0193a100-1111-7000-8000-000000000063".parse().unwrap();
    let mut source = MemoryAssetSource::new();
    source
        .insert(&asset_id_path(id), b"invalid cooked image")
        .unwrap();
    let mut app = App::new();
    app.add_plugins((AssetPlugin, ImagePlugin, ImagePreparePlugin))
        .unwrap();
    app.set_asset_source(RuntimeAssetSource::from_memory_with_kinds(
        RuntimeAssetMode::Cooked,
        source,
        [(id, NpakEntryKind::Image)],
    ))
    .unwrap();
    let handle = app
        .world_mut()
        .unwrap()
        .resource_mut::<AssetServer>()
        .load_id::<ImageAsset>(id)
        .unwrap();
    let image = ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        vec![255; 4],
    )
    .unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<Assets<ImageAsset>>()
        .insert(handle, image);
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    let assert_unprepared = |world: &nara_ecs::World| {
        let images = world.resource::<Assets<ImageAsset>>();
        let states = world.resource::<AssetStates>();
        assert!(images.get(handle).is_some());
        assert!(PreparedImageSnapshot::capture(handle, images, states).is_none());
        assert!(
            world
                .resource::<PreparedImages>()
                .get(image_resource_key(handle))
                .is_none()
        );
    };
    let world = app.world();
    assert_eq!(
        world
            .resource::<AssetStates>()
            .state(handle.id())
            .unwrap()
            .load_state(),
        &LoadState::Loading
    );
    assert_unprepared(world);
    assert!(load_asset_sync::<ImageAsset>(app.world_mut().unwrap(), id).is_err());
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    let world = app.world();
    assert!(matches!(
        world
            .resource::<AssetStates>()
            .state(handle.id())
            .unwrap()
            .load_state(),
        LoadState::Failed { .. }
    ));
    assert_unprepared(world);
}

#[cfg(all(
    feature = "image-runtime",
    feature = "render-prepare",
    not(target_family = "wasm")
))]
#[test]
fn prepare_images_evicts_published_image_after_direct_mutation() {
    use crate::image::ImagePreparePlugin;
    use nara_app::App;

    let mut app = App::new();
    app.add_plugins(ImagePreparePlugin).unwrap();
    let handle = nara_asset::allocate_anonymous_handle::<ImageAsset>().unwrap();
    let pixel = |rgba: [u8; 4]| {
        ImageAsset::new(
            ImageExtent::new(1, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Srgb,
            rgba.to_vec(),
        )
        .unwrap()
    };
    {
        let world = app.world_mut().unwrap();
        let mut events = AssetEvents::new();
        world.resource_scope(|world, mut states: nara_ecs::Mut<AssetStates>| {
            world
                .resource_mut::<Assets<ImageAsset>>()
                .commit_loaded(handle, pixel([10, 20, 30, 255]), &mut states, &mut events)
                .unwrap();
        });
    }
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    assert_eq!(
        app.world()
            .resource::<PreparedImages>()
            .get(image_resource_key(handle))
            .unwrap()
            .resource()
            .pixels(),
        &[10, 20, 30, 255]
    );

    // Direct slot mutation without republishing invalidates the prepared snapshot.
    app.world_mut()
        .unwrap()
        .resource_mut::<Assets<ImageAsset>>()
        .insert(handle, pixel([90, 80, 70, 255]));
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    assert!(
        app.world()
            .resource::<PreparedImages>()
            .get(image_resource_key(handle))
            .is_none()
    );
    assert_eq!(
        app.world()
            .resource::<crate::image::ImagePrepareStats>()
            .removed,
        1
    );
    assert_eq!(
        app.world()
            .resource::<crate::image::ImagePrepareStats>()
            .skipped_unavailable,
        1
    );
}
