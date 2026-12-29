use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use nara_asset::{
    AssetAppExt, AssetEvents, AssetLoadError, AssetPlugin, NpakEntryKind, RuntimeAssetBackend,
    RuntimeAssetMode, RuntimeAssetSource, load_asset_sync,
    source::{MemoryAssetSource, asset_id_path},
};
use nara_core::{AssetId, Vec4};
use nara_ecs::bevy_ecs::entity_disabling::Disabled;

use super::*;
use nara_render_core::image::{ImageColorSpace, ImageExtent, ImageFormat, ImagePlugin};

struct UnknownImageKind(Arc<AtomicUsize>);

impl RuntimeAssetBackend for UnknownImageKind {
    fn mode(&self) -> RuntimeAssetMode {
        RuntimeAssetMode::Cooked
    }

    fn read_asset(&self, _: AssetId, _: Option<NpakEntryKind>) -> Result<Vec<u8>, AssetLoadError> {
        panic!("a rejected request must not read asset bytes");
    }

    fn validate_kind(&self, id: AssetId, _: NpakEntryKind) -> Result<(), AssetError> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Err(AssetError::UnknownRuntimeKind(id))
    }
}

#[test]
fn sprite_source_applies_visuals_without_clobbering_runtime_overrides() {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, ImagePlugin, SpriteSourceHydrationPlugin))
        .unwrap();
    let source = SpriteSource {
        flip_x: true,
        slice: Some(Vec4::new(1.0, 2.0, -3.0, f32::NAN)),
        additive: true,
        ..SpriteSource::default()
    };
    let world = app.world_mut().unwrap();
    let managed = world.spawn(source.clone()).id();
    let overridden = world.spawn(source).id();
    app.update_with_delta(Duration::ZERO).unwrap();

    let sprite = app.world().get::<Sprite>(managed).unwrap();
    assert!(sprite.flip_x);
    assert!(!sprite.flip_y);
    assert_eq!(
        sprite.material.alpha_mode,
        AlphaMode::Blend(nara_asset::BlendMode::Additive)
    );
    assert_eq!(
        sprite.scale_mode,
        SpriteScaleMode::Sliced(NineSlice::new(1.0, 2.0, 0.0, 0.0))
    );

    let world = app.world_mut().unwrap();
    let override_mode = SpriteScaleMode::Sliced(NineSlice::new(4.0, 3.0, 2.0, 1.0));
    let mut sprite = world.get_mut::<Sprite>(overridden).unwrap();
    sprite.flip_x = false;
    sprite.scale_mode = override_mode;
    sprite.material.alpha_mode = AlphaMode::Opaque;
    world.entity_mut(managed).insert(SpriteSource {
        flip_y: true,
        ..SpriteSource::default()
    });
    world.entity_mut(overridden).insert(SpriteSource {
        flip_x: true,
        flip_y: true,
        ..SpriteSource::default()
    });
    app.update_with_delta(Duration::ZERO).unwrap();

    let sprite = app.world().get::<Sprite>(managed).unwrap();
    assert!(!sprite.flip_x);
    assert!(sprite.flip_y);
    assert_eq!(sprite.scale_mode, SpriteScaleMode::Stretch);
    assert_eq!(
        sprite.material.alpha_mode,
        AlphaMode::Blend(nara_asset::BlendMode::Straight)
    );
    let sprite = app.world().get::<Sprite>(overridden).unwrap();
    assert!(!sprite.flip_x);
    assert!(sprite.flip_y);
    assert_eq!(sprite.scale_mode, override_mode);
    assert_eq!(sprite.material.alpha_mode, AlphaMode::Opaque);

    let world = app.world_mut().unwrap();
    world.entity_mut(managed).remove::<SpriteSource>();
    world.entity_mut(overridden).remove::<SpriteSource>();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(app.world().get::<Sprite>(managed).is_none());
    assert!(app.world().get::<Sprite>(overridden).is_some());
}

#[test]
fn sprite_image_recovers_from_request_and_decode_failures_after_remounts() {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, ImagePlugin, SpriteSourceHydrationPlugin))
        .unwrap();
    let kind_checks = Arc::new(AtomicUsize::new(0));
    app.set_asset_source(RuntimeAssetSource::new(UnknownImageKind(
        kind_checks.clone(),
    )))
    .unwrap();
    let id = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn(SpriteSource {
            image: Some(nara_asset::AssetProductRef::primary(id)),
            ..Default::default()
        })
        .id();
    let unaffected = app.world_mut().unwrap().spawn(SpriteSource::default()).id();

    for _ in 0..3 {
        app.update_with_delta(Duration::ZERO).unwrap();
    }
    assert_eq!(kind_checks.load(Ordering::Relaxed), 1);
    assert!(app.world().get::<Sprite>(unaffected).is_some());
    assert_eq!(
        app.world().get::<Sprite>(entity).unwrap().material.texture,
        None
    );

    let mut files = MemoryAssetSource::new();
    let path = asset_id_path(id);
    files.insert(&path, b"broken image").unwrap();
    app.world_mut().unwrap().entity_mut(entity).insert(Disabled);
    app.set_asset_source(RuntimeAssetSource::from_memory(
        RuntimeAssetMode::Cooked,
        files,
    ))
    .unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    app.world_mut()
        .unwrap()
        .entity_mut(entity)
        .remove::<Disabled>();
    app.update_with_delta(Duration::ZERO).unwrap();
    let reference = AssetProductRef::primary(id);
    let handle = app
        .world()
        .resource::<AssetServer>()
        .get_product_handle::<ImageAsset>(reference)
        .unwrap();
    assert!(load_asset_sync::<ImageAsset>(app.world_mut().unwrap(), id).is_err());

    let image = ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        vec![42, 0, 0, 255],
    )
    .unwrap();
    let mut files = MemoryAssetSource::new();
    files.insert(&path, image.encode_cooked().unwrap()).unwrap();
    app.set_asset_source(RuntimeAssetSource::from_memory(
        RuntimeAssetMode::Cooked,
        files,
    ))
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while app.world().get::<Sprite>(entity).unwrap().material.texture
        != Some(nara_asset::TextureRef::handle(handle))
    {
        assert!(
            Instant::now() < deadline,
            "the remounted image did not hydrate"
        );
        app.update_with_delta(Duration::ZERO).unwrap();
        std::thread::yield_now();
    }
    assert_eq!(
        app.world().resource::<Assets<ImageAsset>>().get(handle),
        Some(&image)
    );

    app.world_mut()
        .unwrap()
        .resource_scope(|world, mut images: Mut<Assets<ImageAsset>>| {
            world.resource_scope(|world, mut states: Mut<AssetStates>| {
                images
                    .remove_with_state(
                        handle,
                        &mut states,
                        &mut world.resource_mut::<AssetEvents>(),
                    )
                    .unwrap();
            });
        });
    let deadline = Instant::now() + Duration::from_secs(5);
    while app
        .world()
        .resource::<Assets<ImageAsset>>()
        .get(handle)
        .is_none()
    {
        assert!(
            Instant::now() < deadline,
            "the retired image did not reload"
        );
        app.update_with_delta(Duration::ZERO).unwrap();
        std::thread::yield_now();
    }
    assert_eq!(
        app.world().get::<Sprite>(entity).unwrap().material.texture,
        Some(nara_asset::TextureRef::handle(handle))
    );
}

#[test]
fn authored_sprite_layout_reloads_without_mirroring_the_foot_line() {
    use nara_core::Vec2;
    let mut app = App::new();
    app.add_plugins((AssetPlugin, ImagePlugin, SpriteSourceHydrationPlugin))
        .unwrap();
    let entity = app.world_mut().unwrap().spawn(SpriteSource::default()).id();
    for (flip, u) in [(false, 0.0), (true, 0.5)] {
        app.world_mut()
            .unwrap()
            .entity_mut(entity)
            .insert(SpriteSource {
                source_rect: Some(Vec4::new(u, 0.25, 0.5, 0.75)),
                anchor: Some(Vec2::new(0.25, -0.5)),
                sort_group: Some(9),
                y_sort_offset: Some(-4.0),
                flip_x: flip,
                flip_y: flip,
                ..Default::default()
            });
        app.update_with_delta(Duration::ZERO).unwrap();
        let sprite = app.world().get::<Sprite>(entity).unwrap();
        assert_eq!(sprite.anchor.normalized, Vec2::new(0.25, -0.5));
        assert_eq!(sprite.y_sort_anchor, Some(Vec2::new(0.0, -4.0)));
        assert_eq!(sprite.sort_key, 9);
        let region = sprite.texture_region.unwrap();
        assert_eq!(region.min, Vec2::new(u, 0.25));
        assert_eq!(region.size, Vec2::new(0.5, 0.75));
    }
}
