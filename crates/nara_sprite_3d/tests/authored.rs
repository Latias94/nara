#![cfg(feature = "runtime")]
use nara_app::App;
use nara_asset::{
    AssetAppExt, AssetPlugin, AssetProductRef, NpakEntryKind, RuntimeAssetSource,
    cooked::{NpakArchive, NpakCompression, NpakInput, encode_npak},
};
use nara_core::{AssetId, EntityUuid, Vec2};
use nara_ecs::Entity;
use nara_reflect::{ComponentRegistryPlugin, ComponentSchemaCatalog};
use nara_scene::{
    SceneError, SceneManager, ScenePlugin,
    authoring::{SceneDocument, SceneEntity},
    components::SpriteAnimatorSource,
    cook::cook_flattened_scene,
    spatial::SpatialPlugin,
    switch_scene_sync,
};
use nara_sprite_3d::prelude::*;
use nara_sprite_anim::{
    Clip, Frame, PlaybackMode, SpriteAnimationPlugin, SpriteAnimationSet, SpriteAnimator,
    SpriteFrameState, TextureRegion,
};
use std::{sync::Arc, time::Duration};

fn region(index: usize) -> TextureRegion {
    TextureRegion::new(Vec2::new(index as f32 * 0.5, 0.), Vec2::new(0.5, 1.))
}

fn activate(clip: &str, sibling: bool) -> Result<(App, Entity), SceneError> {
    let scene_id: AssetId = "0193a100-1111-7000-8000-000000000002".parse().unwrap();
    let actor_id: EntityUuid = "0193a100-1111-7000-8000-000000000003".parse().unwrap();
    let set: AssetId = "0193a100-1111-7000-8000-000000000004".parse().unwrap();
    let mut document = SceneDocument::new(scene_id.to_string().parse().unwrap());
    let mut row = SceneEntity::new(actor_id, "Actor");
    row.set(&Sprite3dSource {
        flipbook: Some(set),
        flipbook_clip: Some(clip.into()),
        ..Default::default()
    })
    .unwrap();
    if sibling {
        row.set(&SpriteAnimatorSource {
            set,
            clip: "back".into(),
        })
        .unwrap();
    }
    document.entities.push(row);
    let ron = document.to_ron().unwrap();
    let parsed = SceneDocument::parse(&ron).unwrap();
    let scene = cook_flattened_scene(&parsed, &ComponentSchemaCatalog::default())
        .unwrap()
        .bytes;
    let make = |order: [usize; 2]| {
        Clip::new(
            PlaybackMode::Loop,
            order.map(|i| Frame::new(region(i), Duration::from_millis(50)).unwrap()),
        )
        .unwrap()
    };
    let bytes =
        SpriteAnimationSet::new([("walk".into(), make([0, 1])), ("back".into(), make([1, 0]))])
            .unwrap()
            .encode_cooked()
            .unwrap();
    let archive = NpakArchive::from_bytes(
        encode_npak(&[
            NpakInput::new(
                scene_id,
                NpakEntryKind::Scene,
                &scene,
                NpakCompression::None,
            ),
            NpakInput::new(
                set,
                NpakEntryKind::SpriteAnimation,
                &bytes,
                NpakCompression::None,
            ),
        ])
        .unwrap(),
    )
    .unwrap();
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        SpatialPlugin,
        ComponentRegistryPlugin,
        ScenePlugin,
        Sprite3dSimulationPlugin,
        SpriteAnimationPlugin,
    ))
    .unwrap();
    app.set_asset_source(RuntimeAssetSource::from_npak_archive(Arc::new(archive)))
        .unwrap();
    let instance = switch_scene_sync(app.world_mut().unwrap(), scene_id)?;
    let entity = app
        .world()
        .resource::<SceneManager>()
        .entities(instance)
        .unwrap()[&actor_id];
    app.update_with_delta(Duration::ZERO).unwrap();
    Ok((app, entity))
}

#[test]
fn cooked_scene_samples_first_tick_updates_without_restarting_and_releases_owned_components() {
    let (mut app, entity) = activate("walk", false).unwrap();
    assert_eq!(
        app.world().get::<SpriteFrameState>(entity).unwrap().region,
        Some(region(0))
    );
    let pixel = app
        .world()
        .get::<Sprite3d>(entity)
        .unwrap()
        .image
        .inline_asset()
        .unwrap();
    assert_eq!(pixel.pixels(), &[255; 4]);
    app.update_with_delta(Duration::from_millis(60)).unwrap();
    let image = AssetProductRef::primary("0193a100-1111-7000-8000-000000000005".parse().unwrap());
    {
        let mut source = app
            .world_mut()
            .unwrap()
            .get_mut::<Sprite3dSource>(entity)
            .unwrap();
        source.size = Vec2::new(2., 3.);
        source.flip_x = true;
        source.image = Some(image);
        source.normal_map = Some(image);
        source.facing_mode = Sprite3dFacingModeSource::Spherical;
    }
    app.update_with_delta(Duration::ZERO).unwrap();
    let sprite = app.world().get::<Sprite3d>(entity).unwrap();
    assert_eq!(sprite.size, Vec2::new(2., 3.));
    assert_eq!(sprite.facing_mode, Sprite3dFacingMode::Spherical);
    assert!(sprite.flip_x);
    assert_eq!(sprite.image.product_ref(), Some(image));
    assert_eq!(
        sprite.normal_map.as_ref().unwrap().product_ref(),
        Some(image)
    );
    assert_eq!(
        app.world().get::<SpriteFrameState>(entity).unwrap().region,
        Some(region(1))
    );
    app.world_mut()
        .unwrap()
        .entity_mut(entity)
        .remove::<Sprite3dSource>();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(app.world().get::<Sprite3d>(entity).is_none());
    assert!(app.world().get::<SpriteAnimator>(entity).is_none());
    assert!(app.world().get::<SpriteFrameState>(entity).is_none());
}

#[test]
fn sibling_wins_and_can_hand_playback_back_to_the_sprite() {
    let (mut app, entity) = activate("walk", true).unwrap();
    let check = |app: &App, name: &str, index| {
        assert_eq!(
            app.world().get::<SpriteAnimator>(entity).unwrap().clip(),
            name
        );
        assert_eq!(
            app.world().get::<SpriteFrameState>(entity).unwrap().region,
            Some(region(index))
        );
    };
    check(&app, "back", 1);
    let sibling = app
        .world_mut()
        .unwrap()
        .entity_mut(entity)
        .take::<SpriteAnimatorSource>()
        .unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    check(&app, "walk", 0);
    app.world_mut().unwrap().entity_mut(entity).insert(sibling);
    app.update_with_delta(Duration::ZERO).unwrap();
    check(&app, "back", 1);
    app.world_mut()
        .unwrap()
        .entity_mut(entity)
        .remove::<Sprite3dSource>();
    app.update_with_delta(Duration::ZERO).unwrap();
    check(&app, "back", 1);
}

#[test]
fn detaching_authored_data_preserves_procedural_components() {
    let (mut app, actor) = activate("walk", false).unwrap();
    let source = app.world().get::<Sprite3dSource>(actor).unwrap().clone();
    let handle = app.world().get::<SpriteAnimator>(actor).unwrap().set();
    let mut sprite = Sprite3d::from(&source);
    sprite.size = Vec2::splat(9.);
    let world = app.world_mut().unwrap();
    let procedural = world
        .spawn((source.clone(), sprite, SpriteAnimator::new(handle, "back")))
        .id();
    let existing_frame = world.spawn((source, SpriteFrameState::default())).id();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(app.world().get::<SpriteAnimator>(existing_frame).is_some());
    for id in [procedural, existing_frame] {
        app.world_mut()
            .unwrap()
            .entity_mut(id)
            .remove::<Sprite3dSource>();
    }
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        app.world().get::<Sprite3d>(procedural).unwrap().size,
        Vec2::splat(9.)
    );
    assert_eq!(
        app.world()
            .get::<SpriteAnimator>(procedural)
            .unwrap()
            .clip(),
        "back"
    );
    assert!(app.world().get::<SpriteAnimator>(existing_frame).is_none());
    assert!(
        app.world()
            .get::<SpriteFrameState>(existing_frame)
            .is_some()
    );
}

#[test]
fn missing_resident_clip_rejects_scene_activation() {
    assert!(matches!(
        activate("absent", false),
        Err(SceneError::DependencyValidationFailed { .. })
    ));
}
