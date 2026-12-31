use super::*;
#[cfg(feature = "shader-reflect")]
use std::collections::BTreeMap;
use std::{sync::Arc, time::Duration};

use crate::Camera;
use crate::material::{AlphaMode, SamplerDescriptor};
#[cfg(feature = "shader-reflect")]
use crate::material::{
    Material2dDeclaration, Material2dLibrary, MaterialParameters, MaterialTextureDeclaration,
};
use crate::sprite::{Sprite, SpriteMaterial};
use crate::tilemap::{TileAtlasLayout, TileCell, TileCoord, TileIndex, TileSet, Tilemap};
use nara_app::{App, CoreStage, RuntimeCandidateRetirementState, RuntimeInstance};
#[cfg(feature = "shader-reflect")]
use nara_asset::AssetPath;
use nara_asset::{AssetEvents, AssetStates, Assets, Handle};
use nara_core::{Color, Vec2};
use nara_ecs::{Entity, World, schedule::IntoScheduleConfigs};
use nara_render_core::image::{
    ImageAsset, ImageColorSpace, ImageExtent, ImageFormat, ImagePreparePlugin,
    PreparedImageSnapshot, PreparedImages, image_resource_key,
};
use nara_render_core::{
    ExtractedView, ExtractedViews, RenderImage2d, RenderPlugin, RenderTarget, RenderViewId,
    ViewLoadOp, ViewMapping2d, ViewportRect,
};
use nara_render_data::RenderLayers;
use nara_scene::spatial::{ChildOf, GlobalTransform, Transform};

mod gameplay;
#[cfg(feature = "shader-reflect")]
mod material;
mod parallax;
mod text_and_animation;
mod tile_chunks;
mod visibility;

#[cfg(feature = "shader-reflect")]
const PALETTE_WGSL: &str = r#"
fn material_fragment(sampled: vec4<f32>, tint: vec4<f32>, uv: vec2<f32>) -> vec4<f32> {
    let width = i32(textureDimensions(material_texture).x);
    let index = clamp(i32(round(sampled.r * f32(width - 1) + material_parameters.x)), 0, width - 1);
    let palette_color = textureLoad(material_texture, vec2<i32>(index, 0), 0);
    let color = mix(sampled.rgb, palette_color.rgb, clamp(material_parameters.y, 0.0, 1.0));
    return vec4<f32>(color * tint.rgb, sampled.a * palette_color.a * tint.a);
}
"#;

#[cfg(feature = "shader-reflect")]
#[derive(MaterialParameters)]
struct PaletteParameters {
    #[material(id = "palette.offset")]
    x: f32,
    #[material(id = "palette.strength")]
    y: f32,
    #[material(id = "palette.reserved-z")]
    z: f32,
    #[material(id = "palette.reserved-w")]
    w: f32,
}

#[cfg(feature = "shader-reflect")]
fn palette_materials(id: &str, alpha_mode: AlphaMode) -> Material2dLibrary {
    let mut materials = Material2dLibrary::default();
    materials
        .declare(
            Material2dDeclaration::from_parameters::<PaletteParameters>(
                id,
                1,
                alpha_mode,
                vec![MaterialTextureDeclaration::new("palette", "material_texture", 1).unwrap()],
            )
            .unwrap(),
        )
        .unwrap();
    let path = AssetPath::new("palette.wgsl").unwrap();
    let read_shader = |_: &AssetPath| Ok(Arc::<str>::from(PALETTE_WGSL));
    let prepared = materials.prepare_update(id, &[path], read_shader).unwrap();
    materials.publish(&prepared, read_shader).unwrap();
    materials
}

fn test_view() -> ExtractedView {
    ExtractedView {
        view_layers: nara_core::RenderLayerMask::DEFAULT,
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: Entity::PLACEHOLDER,
        target: RenderTarget::PrimaryWindow,
        viewport: ViewportRect::new(0, 0, 200, 100).unwrap(),
        mapping: ViewMapping2d::orthographic(
            nara_core::Mat3::IDENTITY,
            100.0,
            ViewportRect::new(0, 0, 200, 100).unwrap(),
        )
        .unwrap()
        .into(),
        order: 0,
        load: ViewLoadOp::Clear(Color::BLACK),
    }
}

fn instance() -> SpriteInstance {
    SpriteInstance::axis_aligned(Vec2::ZERO, Vec2::splat(0.5), Color::WHITE)
}

fn sprite_app() -> App {
    let mut app = App::new();
    app.add_plugins((
        nara_scene::spatial::SpatialPlugin,
        RenderPlugin::default(),
        crate::FlatViewPlugin,
        ImagePreparePlugin,
        SpriteRenderPlugin,
    ))
    .unwrap();
    app
}

fn start_runtime(app: App) -> RuntimeInstance {
    RuntimeInstance::start(app).unwrap()
}

fn retire_runtime(runtime: RuntimeInstance) {
    let mut retirement = runtime.begin_retirement();
    while retirement.retirement_state() != RuntimeCandidateRetirementState::Retired {
        retirement.drive_retirement();
    }
}

#[test]
fn extraction_clears_stale_sprites_and_uses_explicit_identity_transform() {
    let mut app = sprite_app();
    app.init_resource::<batching::ExtractSpritesWithoutViews>()
        .unwrap();
    app.world_mut()
        .expect("app should allow world mutation")
        .resource_mut::<ExtractedSprites>()
        .push(ExtractedSprite {
            entity: Entity::PLACEHOLDER,
            layers: RenderLayers::DEFAULT,
            unlit: false,
            source_order: 99,
            kind: ExtractedSpriteKind::Sprite,
            material: SpriteMaterial::from_color(Color::WHITE),
            normal_map: None,
            material_extension: None,
            texture_region: TextureUvRect::FULL,
            world_center: Vec2::new(9.0, 9.0),
            world_x_axis: Vec2::X,
            world_y_axis: Vec2::Y,
            color: Color::WHITE,
            layer: 0,
            world_z: 0.0,
            sort_key: 0,
            world_sort_y: 0.0,

            center_from_entity: None,
            parallax_anchor: None,
            sort_y_from_entity: None,
            pickable: false,
            trail: None,
            normal: SpriteInstance::DEFAULT_NORMAL,
            slice_uv: None,
        });
    app.world_mut()
        .expect("app should allow world mutation")
        .spawn((
            Sprite::from_color(Vec2::new(16.0, 8.0), Color::WHITE),
            Transform::default(),
        ));

    let mut runtime = nara_app::RuntimeInstance::start(app).unwrap();
    runtime.drive(Duration::ZERO).unwrap();

    let extracted = runtime.world().resource::<ExtractedSprites>();
    assert_eq!(extracted.len(), 1);
    assert_eq!(extracted.as_slice()[0].world_center, Vec2::ZERO);
    assert_eq!(extracted.as_slice()[0].world_x_axis, Vec2::new(8.0, 0.0));
    assert_eq!(extracted.as_slice()[0].world_y_axis, Vec2::new(0.0, 4.0));
    runtime.finish().unwrap();
}

#[test]
fn missing_global_transform_preserves_the_prior_extraction() {
    for tilemap in [false, true] {
        let mut app = sprite_app();
        app.init_resource::<batching::ExtractSpritesWithoutViews>()
            .unwrap();
        let prior = placeholder_extracted_sprite();
        let world = app.world_mut().unwrap();
        world.resource_mut::<ExtractedSprites>().push(prior.clone());
        let mut entity = if tilemap {
            world.spawn(Tilemap::default())
        } else {
            world.spawn(Sprite::from_color(Vec2::ONE, Color::WHITE))
        };
        entity.remove::<GlobalTransform>();

        let mut runtime = start_runtime(app);
        runtime
            .drive(Duration::ZERO)
            .expect_err("a visible renderable needs a global transform");
        assert_eq!(
            runtime.world().resource::<ExtractedSprites>().as_slice(),
            &[prior]
        );
        retire_runtime(runtime);
    }
}

#[test]
fn queued_image_snapshots_survive_successor_publication_and_cache_removal() {
    use nara_ecs::bevy_ecs::system::RunSystemOnce;

    let handle = nara_asset::allocate_anonymous_handle().unwrap();
    let mut images = Assets::<ImageAsset>::default();
    let mut states = AssetStates::default();
    let mut events = AssetEvents::default();
    let mut world = World::new();
    let mut sprite = placeholder_extracted_sprite();
    sprite.material.texture = Some(nara_asset::TextureRef::handle(handle));
    let mut views = ExtractedViews::default();
    views.push(test_view());
    world.insert_resource(views);
    world.init_resource::<PreparedImages>();
    world.init_resource::<QueuedSpriteItems>();
    world.init_resource::<SpriteBatches>();
    world.init_resource::<SpriteRenderStats>();

    let [old, new] = [vec![255; 16], [0, 255, 0, 255].repeat(4)].map(|pixels| {
        let image = test_image_with_pixels(pixels);
        let version = images
            .commit_loaded(handle, image, &mut states, &mut events)
            .unwrap();
        let snapshot = PreparedImageSnapshot::capture(handle, &images, &states).unwrap();
        assert_eq!(snapshot.identity().asset_version(), version);
        let mut extracted = ExtractedSprites::default();
        Arc::make_mut(&mut extracted.snapshot).pin_image(handle, |_| Some(snapshot.clone()));
        extracted.push(sprite.clone());
        world.insert_resource(extracted);
        world
            .resource_mut::<PreparedImages>()
            .insert(snapshot.clone());
        world
            .run_system_once(crate::sprite_render::queue::queue_sprites)
            .unwrap();
        world
            .run_system_once(crate::sprite_render::queue::sort_and_batch_sprites)
            .unwrap();
        assert_eq!(world.resource::<QueuedSpriteItems>().len(), 1);
        assert_eq!(
            world.resource::<QueuedSpriteItems>().as_slice()[0]
                .image
                .as_ref()
                .and_then(|texture| texture.asset()),
            Some(&snapshot)
        );
        assert_eq!(world.resource::<SpriteRenderStats>().unprepared_textures, 0);
        let batches = world.resource::<SpriteBatches>().clone();
        assert_eq!(batches.len(), 1);
        assert_eq!(
            batches.as_slice()[0]
                .image
                .as_ref()
                .and_then(|texture| texture.asset()),
            Some(&snapshot)
        );
        batches
    });

    world
        .resource_mut::<PreparedImages>()
        .remove(image_resource_key(handle));
    drop(images);
    drop(states);
    world
        .run_system_once(crate::sprite_render::queue::queue_sprites)
        .unwrap();
    world
        .run_system_once(crate::sprite_render::queue::sort_and_batch_sprites)
        .unwrap();
    assert_eq!(world.resource::<QueuedSpriteItems>().len(), 1);
    assert_eq!(*world.resource::<SpriteBatches>(), new);
    assert_eq!(world.resource::<SpriteRenderStats>().unprepared_textures, 0);

    let old = old.as_slice()[0].image.as_ref().unwrap().asset().unwrap();
    let new = new.as_slice()[0].image.as_ref().unwrap().asset().unwrap();
    assert_eq!(old.identity().key(), new.identity().key());
    assert_ne!(
        old.identity().asset_version(),
        new.identity().asset_version()
    );
    assert_ne!(
        old.identity().slot_revision(),
        new.identity().slot_revision()
    );
    assert_eq!(old.resource().pixels(), &[255; 16]);
    assert_eq!(new.resource().pixels(), [0, 255, 0, 255].repeat(4));
}

#[test]
fn foreground_tile_follows_actor_by_layer() {
    let actor = QueuedSpriteItem {
        world_z: 50.0,
        ..queued_item(0)
    };
    let foreground_tile = QueuedSpriteItem {
        kind: SpriteBatchKind::Tilemap,
        layer: 1,
        world_z: -50.0,
        ..queued_item(1)
    };
    let mut items = [foreground_tile.clone(), actor.clone()];

    items.sort_by(compare_queued_sprite_items);

    assert_eq!(
        items.iter().map(|item| item.entity).collect::<Vec<_>>(),
        vec![actor.entity, foreground_tile.entity],
    );
}

#[test]
fn y_sort_is_total_and_stays_within_layer_and_sort_group() {
    let mut items = [
        QueuedSpriteItem {
            world_sort_y: -10.0,
            kind: SpriteBatchKind::Tilemap,
            ..queued_item(0)
        },
        QueuedSpriteItem {
            world_sort_y: 0.0,
            ..queued_item(1)
        },
        QueuedSpriteItem {
            world_sort_y: 10.0,
            ..queued_item(2)
        },
        QueuedSpriteItem {
            world_sort_y: -0.0,
            kind: SpriteBatchKind::Tilemap,
            ..queued_item(3)
        },
        QueuedSpriteItem {
            sort_key: 1,
            world_sort_y: 100.0,
            ..queued_item(4)
        },
        QueuedSpriteItem {
            layer: 1,
            sort_key: -1,
            world_sort_y: 1_000.0,
            ..queued_item(5)
        },
    ];

    items.sort_by(compare_queued_sprite_items);

    assert_eq!(
        items
            .iter()
            .map(|item| item.source_order)
            .collect::<Vec<_>>(),
        vec![2, 1, 3, 0, 4, 5],
    );
    items.reverse();
    items.sort_by(compare_queued_sprite_items);
    assert_eq!(
        items
            .iter()
            .map(|item| item.source_order)
            .collect::<Vec<_>>(),
        vec![2, 1, 3, 0, 4, 5],
    );
}

#[test]
fn sorting_preserves_source_order_for_equal_keys_and_batches_adjacent_items() {
    let mut items = vec![
        QueuedSpriteItem {
            entity: Entity::from_raw_u32(1).unwrap(),
            view_index: 0,
            view_order: 0,
            target: RenderTarget::PrimaryWindow,
            kind: SpriteBatchKind::Sprite,
            unlit: false,
            layer: 0,
            world_z: 0.0,
            sort_key: 0,
            world_sort_y: 0.0,
            material: material_key(),
            source_order: 0,
            instance: instance(),
            image: None,
            normal_map: NormalMapState::Absent,
            material_extension: None,
            tile_chunk: None,
            pickable: false,
        },
        QueuedSpriteItem {
            entity: Entity::from_raw_u32(2).unwrap(),
            view_index: 0,
            view_order: 0,
            target: RenderTarget::PrimaryWindow,
            kind: SpriteBatchKind::Sprite,
            unlit: false,
            layer: 0,
            world_z: 0.0,
            sort_key: 0,
            world_sort_y: 0.0,
            material: material_key(),
            source_order: 1,
            instance: instance(),
            image: None,
            normal_map: NormalMapState::Absent,
            material_extension: None,
            tile_chunk: None,
            pickable: false,
        },
        QueuedSpriteItem {
            entity: Entity::from_raw_u32(3).unwrap(),
            view_index: 0,
            view_order: 0,
            target: RenderTarget::PrimaryWindow,
            kind: SpriteBatchKind::Sprite,
            unlit: false,
            layer: 1,
            world_z: 0.0,
            sort_key: 0,
            world_sort_y: 0.0,
            material: material_key(),
            source_order: 2,
            instance: instance(),
            image: None,
            normal_map: NormalMapState::Absent,
            material_extension: None,
            tile_chunk: None,
            pickable: false,
        },
        QueuedSpriteItem {
            entity: Entity::from_raw_u32(4).unwrap(),
            view_index: 0,
            view_order: 0,
            target: RenderTarget::PrimaryWindow,
            kind: SpriteBatchKind::Sprite,
            unlit: false,
            layer: 1,
            world_z: 0.0,
            sort_key: 1,
            world_sort_y: 0.0,
            material: material_key(),
            source_order: 3,
            instance: instance(),
            image: None,
            normal_map: NormalMapState::Absent,
            material_extension: None,
            tile_chunk: None,
            pickable: false,
        },
    ];

    items.sort_by(compare_queued_sprite_items);
    let batches = build_sprite_batches(&items);

    assert_eq!(
        items
            .iter()
            .take(2)
            .map(|item| item.source_order)
            .collect::<Vec<_>>(),
        vec![0, 1]
    );
    assert_eq!(
        items.iter().map(|item| item.entity).collect::<Vec<_>>(),
        (1..=4)
            .map(|index| Entity::from_raw_u32(index).unwrap())
            .collect::<Vec<_>>()
    );
    assert_eq!(
        items
            .iter()
            .map(|item| (item.layer, item.sort_key))
            .collect::<Vec<_>>(),
        vec![(0, 0), (0, 0), (1, 0), (1, 1)]
    );
    assert_eq!(batches.len(), 3);
    assert_eq!(batches[0].instances.len(), 2);
    assert_eq!(batches[1].instances.len(), 1);
    assert_eq!(batches[2].instances.len(), 1);
}

#[test]
fn transparent_material_changes_preserve_painter_order_and_split_adjacent_batches() {
    let texture_a = prepared_image_snapshot();
    let texture_b = prepared_image_snapshot();
    let mut items = vec![
        QueuedSpriteItem {
            material: material_key(),
            image: Some(PreparedTexture2d::Image(texture_a.clone())),
            ..queued_item(0)
        },
        QueuedSpriteItem {
            material: material_key(),
            image: Some(PreparedTexture2d::Image(texture_b.clone())),
            kind: SpriteBatchKind::Tilemap,
            ..queued_item(1)
        },
        QueuedSpriteItem {
            material: material_key(),
            image: Some(PreparedTexture2d::Image(texture_a.clone())),
            ..queued_item(2)
        },
    ];

    items.sort_by(compare_queued_sprite_items);
    let batches = build_sprite_batches(&items);

    assert_eq!(
        items
            .iter()
            .map(|item| item.source_order)
            .collect::<Vec<_>>(),
        vec![0, 1, 2]
    );
    assert_eq!(
        batches
            .iter()
            .map(|batch| {
                batch
                    .image
                    .as_ref()
                    .map(|texture| texture.asset().unwrap().identity().key())
            })
            .collect::<Vec<_>>(),
        vec![
            Some(texture_a.identity().key()),
            Some(texture_b.identity().key()),
            Some(texture_a.identity().key()),
        ]
    );
    assert!(batches.iter().all(|batch| batch.instances.len() == 1));
}

#[test]
fn adjacent_instance_tints_share_one_batch_and_preserve_colors_and_order() {
    let colors = [
        Color::rgba(1.0, 0.0, 0.0, 0.5),
        Color::rgba(0.0, 0.0, 1.0, 0.5),
    ];
    let mut items = colors
        .into_iter()
        .enumerate()
        .map(|(index, color)| QueuedSpriteItem {
            material: SpriteMaterialKey::from_material(&SpriteMaterial::from_color(color)),
            instance: SpriteInstance::axis_aligned(Vec2::new(index as f32, 0.0), Vec2::ONE, color),
            ..queued_item(index as u32)
        })
        .collect::<Vec<_>>();
    items.sort_by(compare_queued_sprite_items);

    let batches = build_sprite_batches(&items);

    assert_eq!(
        items
            .iter()
            .map(|item| item.source_order)
            .collect::<Vec<_>>(),
        [0, 1]
    );
    assert_eq!(batches.len(), 1);
    assert_eq!(
        batches[0]
            .instances
            .iter()
            .map(|instance| instance.color)
            .collect::<Vec<_>>(),
        colors
    );
    assert_eq!(
        batches[0]
            .instances
            .iter()
            .map(|instance| instance.center.x)
            .collect::<Vec<_>>(),
        [0.0, 1.0]
    );
}

#[test]
fn target_or_domain_kind_changes_split_batches() {
    let mut items = vec![
        QueuedSpriteItem {
            target: RenderTarget::PrimaryWindow,
            kind: SpriteBatchKind::Sprite,
            ..queued_item(0)
        },
        QueuedSpriteItem {
            target: RenderTarget::PrimaryWindow,
            kind: SpriteBatchKind::Tilemap,
            ..queued_item(1)
        },
        QueuedSpriteItem {
            target: RenderTarget::Image(nara_asset::allocate_anonymous_handle().unwrap()),
            kind: SpriteBatchKind::Sprite,
            ..queued_item(2)
        },
    ];

    items.sort_by(compare_queued_sprite_items);
    let batches = build_sprite_batches(&items);

    assert_eq!(batches.len(), 3);
    assert_eq!(batches[0].kind, SpriteBatchKind::Sprite);
    assert_eq!(batches[1].kind, SpriteBatchKind::Tilemap);
    assert!(
        batches
            .iter()
            .any(|batch| batch.kind == SpriteBatchKind::Tilemap)
    );
    assert!(
        batches
            .iter()
            .any(|batch| batch.kind == SpriteBatchKind::Sprite)
    );
    assert!(
        batches
            .iter()
            .any(|batch| matches!(batch.target, RenderTarget::Image(_)))
    );
}

#[test]
fn generated_instances_fit_camera_viewport_aspect_and_position() {
    let view = ExtractedView {
        mapping: ViewMapping2d::orthographic(
            nara_core::Mat3::from_translation(Vec2::new(10.0, 5.0)),
            100.0,
            test_view().viewport,
        )
        .unwrap()
        .into(),
        ..test_view()
    };
    let instance = world_to_clip_instance(
        &view,
        Vec2::new(60.0, 30.0),
        Vec2::new(10.0, 0.0),
        Vec2::new(0.0, 5.0),
        Color::WHITE,
    )
    .unwrap();

    assert!(instance.center.abs_diff_eq(Vec2::new(0.5, 0.5), 0.000_001));
    assert!(
        instance
            .half_size()
            .abs_diff_eq(Vec2::new(0.1, 0.1), 0.000_001)
    );
}

#[test]
fn tilemap_extraction_context_is_scoped_to_each_map_and_frame() {
    let indices = [0, 0, 2, 2, 1, 0, 3, 3, 2, 4, 4, 0];
    let images = [
        nara_asset::allocate_anonymous_handle::<ImageAsset>().unwrap(),
        nara_asset::allocate_anonymous_handle::<ImageAsset>().unwrap(),
    ];
    let handles = [
        nara_asset::allocate_anonymous_handle::<TileSet>().unwrap(),
        nara_asset::allocate_anonymous_handle::<TileSet>().unwrap(),
    ];
    let untextured = nara_asset::allocate_anonymous_handle::<TileSet>().unwrap();
    let layouts = [[(2, 1), (2, 2)], [(1, 4), (1, 1)]];
    let samplers = [
        [
            SamplerDescriptor::LINEAR_CLAMP,
            SamplerDescriptor::NEAREST_CLAMP,
        ],
        [
            SamplerDescriptor::NEAREST_CLAMP,
            SamplerDescriptor::LINEAR_CLAMP,
        ],
    ];
    let tints = [
        Color::rgba(0.5, 0.25, 1.0, 0.5),
        Color::rgba(0.25, 1.0, 0.5, 1.0),
    ];
    let tile_sizes = [
        Vec2::new(3.25, 5.5),
        Vec2::new(6.25, 3.5),
        Vec2::new(4.5, 7.25),
    ];
    let changed_tile_size = Vec2::new(7.5, 2.25);
    let transforms = [
        Transform {
            translation: Vec2::new(10.0, -6.0).extend(0.0),
            rotation: nara_core::Quat::from_rotation_z(0.41),
            scale: Vec2::new(-1.5, 0.75).extend(1.0),
        },
        Transform {
            translation: Vec2::new(-2.0, 3.0).extend(0.0),
            rotation: nara_core::Quat::from_rotation_z(-0.23),
            scale: Vec2::new(0.5, 2.5).extend(1.0),
        },
        Transform::default(),
    ];
    let mut tilesets = Assets::<TileSet>::default();
    for index in 0..2 {
        let (columns, rows) = layouts[0][index];
        tilesets.insert(
            handles[index],
            TileSet::from_image(
                images[index],
                TileAtlasLayout::grid(Vec2::splat(2.0), columns, rows),
            )
            .with_sampler(samplers[0][index])
            .with_tint(tints[index])
            .with_alpha_mode(AlphaMode::Opaque),
        );
    }
    tilesets.insert(untextured, TileSet::new(Vec2::ONE));
    let mut app = sprite_app();
    app.init_resource::<batching::ExtractSpritesWithoutViews>()
        .unwrap();
    let world = app.world_mut().unwrap();
    world.insert_resource(tilesets);
    let entities = std::array::from_fn::<_, 3, _>(|map_index| {
        let mut map = Tilemap::new(tile_sizes[map_index])
            .with_layer(map_index as i32 + 3)
            .with_sort_key(map_index as i32 - 2)
            .with_y_sort_anchor(Vec2::new(1.0, -2.0));
        map.tileset = handles.get(map_index).copied();
        for index in (0..indices.len()).rev() {
            let color = if index % 2 == 0 {
                Color::rgba(0.5, 0.25, 1.0, 0.5)
            } else {
                Color::WHITE
            };
            map.set_cell(
                TileCoord::new(index as i32 - 6, (index % 3) as i32 - 1),
                TileCell::new(TileIndex::new(indices[index])).with_color(color),
            );
        }
        map.clear_dirty_chunks();
        world.spawn((map, transforms[map_index])).id()
    });
    world
        .spawn_empty()
        .add_children(&[entities[1], entities[0], entities[2]]);
    app.add_systems(CoreStage::Update, move |world: &mut World| {
        if world.resource::<nara_app::RealTime>().frame != 2 {
            return;
        }
        {
            let mut tilesets = world.resource_mut::<Assets<TileSet>>();
            for index in 0..2 {
                let (columns, rows) = layouts[1][index];
                let tileset = tilesets.get_mut(handles[index]).unwrap();
                *tileset = tileset
                    .clone()
                    .with_image(
                        images[index],
                        TileAtlasLayout::grid(Vec2::splat(2.0), columns, rows),
                    )
                    .with_sampler(samplers[1][index]);
            }
        }
        world.get_mut::<Tilemap>(entities[0]).unwrap().tile_size = changed_tile_size;
        world.get_mut::<Tilemap>(entities[2]).unwrap().tileset = Some(untextured);
    })
    .unwrap();

    let mut runtime = RuntimeInstance::start(app).unwrap();
    let frames = (0..3)
        .map(|_| {
            runtime.drive(Duration::ZERO).unwrap();
            (
                runtime.world().resource::<ExtractedSprites>().clone(),
                *runtime.world().resource::<SpriteRenderStats>(),
            )
        })
        .collect::<Vec<_>>();
    runtime.finish().unwrap();

    for (frame, (extracted, stats)) in frames.iter().enumerate() {
        let stage = usize::from(frame > 0);
        let mut expected = Vec::new();
        for map_index in [1, 0, 2] {
            let affine =
                crate::projected_affine(&GlobalTransform::from(transforms[map_index])).unwrap();
            let tile_size = if map_index == 0 && stage == 1 {
                changed_tile_size
            } else {
                tile_sizes[map_index]
            };
            let material = if map_index == 2 {
                SpriteMaterial::from_color(Color::WHITE)
            } else {
                SpriteMaterial {
                    texture: Some(nara_asset::TextureRef::handle(images[map_index])),
                    sampler: samplers[stage][map_index],
                    alpha_mode: AlphaMode::Opaque,
                    tint: tints[map_index],
                }
            };
            for (index, tile) in indices.into_iter().enumerate() {
                let texture_region = if map_index == 2 {
                    TextureUvRect::FULL
                } else {
                    let (columns, rows) = layouts[stage][map_index];
                    if tile >= columns * rows {
                        continue;
                    }
                    TextureUvRect::new(
                        Vec2::new(
                            (tile % columns) as f32 / columns as f32,
                            (tile / columns) as f32 / rows as f32,
                        ),
                        Vec2::new(1.0 / columns as f32, 1.0 / rows as f32),
                    )
                };
                let coord = TileCoord::new(index as i32 - 6, (index % 3) as i32 - 1);
                let center = Vec2::new(
                    (coord.x as f32 + 0.5) * tile_size.x,
                    (coord.y as f32 + 0.5) * tile_size.y,
                );
                let color = if index % 2 == 0 {
                    Color::rgba(
                        material.tint.r * 0.5,
                        material.tint.g * 0.25,
                        material.tint.b,
                        material.tint.a * 0.5,
                    )
                } else {
                    material.tint
                };
                expected.push(ExtractedSprite {
                    entity: entities[map_index],
                    layers: RenderLayers::DEFAULT,
                    unlit: false,
                    source_order: expected.len() as u64,
                    kind: ExtractedSpriteKind::TilemapCell {
                        coord,
                        tile: TileIndex::new(tile),
                    },
                    material: material.clone(),
                    normal_map: None,
                    material_extension: None,
                    texture_region,
                    world_center: affine.transform_point2(center),
                    world_x_axis: affine.transform_vector2(Vec2::new(tile_size.x * 0.5, 0.0)),
                    world_y_axis: affine.transform_vector2(Vec2::new(0.0, tile_size.y * 0.5)),
                    color,
                    layer: map_index as i32 + 3,
                    world_z: 0.0,
                    sort_key: map_index as i32 - 2,
                    world_sort_y: affine.transform_point2(center + Vec2::new(1.0, -2.0)).y,

                    center_from_entity: Some(affine.transform_vector2(center)),
                    parallax_anchor: None,
                    sort_y_from_entity: Some((
                        entities[map_index],
                        affine.transform_vector2(center + Vec2::new(1.0, -2.0)).y,
                    )),
                    pickable: false,
                    trail: None,
                    normal: SpriteInstance::DEFAULT_NORMAL,
                    slice_uv: None,
                });
            }
        }
        assert_eq!(extracted.as_slice(), expected);
        assert_eq!(stats.extracted_tile_cells, [27, 26, 26][frame]);
        assert_eq!(stats.invalid_tile_regions, [9, 10, 10][frame]);
        assert_eq!(stats.missing_tilesets, 0);
    }
    assert_eq!(frames[1], frames[2]);
}

fn placeholder_extracted_sprite() -> ExtractedSprite {
    ExtractedSprite {
        entity: Entity::PLACEHOLDER,
        layers: RenderLayers::DEFAULT,
        unlit: false,
        source_order: 99,
        kind: ExtractedSpriteKind::Sprite,
        material: SpriteMaterial::from_color(Color::WHITE),
        normal_map: None,
        material_extension: None,
        texture_region: TextureUvRect::FULL,
        world_center: Vec2::new(9.0, 9.0),
        world_x_axis: Vec2::X,
        world_y_axis: Vec2::Y,
        color: Color::WHITE,
        layer: 0,
        world_z: 0.0,
        sort_key: 0,
        world_sort_y: 0.0,

        center_from_entity: None,
        parallax_anchor: None,
        sort_y_from_entity: None,
        pickable: false,
        trail: None,
        normal: SpriteInstance::DEFAULT_NORMAL,
        slice_uv: None,
    }
}

fn queued_item(entity_index: u32) -> QueuedSpriteItem {
    QueuedSpriteItem {
        entity: Entity::from_raw_u32(entity_index.saturating_add(1)).unwrap(),
        view_index: 0,
        view_order: 0,
        target: RenderTarget::PrimaryWindow,
        kind: SpriteBatchKind::Sprite,
        unlit: false,
        layer: 0,
        world_z: 0.0,
        sort_key: 0,
        world_sort_y: 0.0,
        material: material_key(),
        source_order: entity_index as u64,
        instance: instance(),
        image: None,
        normal_map: NormalMapState::Absent,
        material_extension: None,
        tile_chunk: None,
        pickable: false,
    }
}

fn insert_loaded_image(app: &mut App, handle: Handle<ImageAsset>) {
    let image = test_image();
    let mut images = Assets::<ImageAsset>::default();
    let mut states = AssetStates::default();
    let mut events = AssetEvents::default();
    images
        .commit_loaded(handle, image, &mut states, &mut events)
        .unwrap();
    app.world_mut()
        .expect("app should allow world mutation")
        .insert_resource(images);
    app.world_mut()
        .expect("app should allow world mutation")
        .insert_resource(states);
}

fn test_image() -> ImageAsset {
    test_image_with_pixels(vec![255; 16])
}

fn test_image_with_pixels(pixels: Vec<u8>) -> ImageAsset {
    ImageAsset::new(
        ImageExtent::new(2, 2),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        pixels,
    )
    .unwrap()
}

fn prepared_image_snapshot() -> PreparedImageSnapshot {
    let handle = nara_asset::allocate_anonymous_handle().unwrap();
    let mut images = Assets::<ImageAsset>::default();
    let mut states = AssetStates::default();
    let image = test_image();
    images
        .commit_loaded(handle, image, &mut states, &mut AssetEvents::default())
        .unwrap();
    PreparedImageSnapshot::capture(handle, &images, &states).unwrap()
}

fn material_key() -> SpriteMaterialKey {
    SpriteMaterialKey {
        glyph: None,
        sampler: SamplerDescriptor::default(),
        alpha_mode: AlphaMode::Blend(nara_asset::BlendMode::Straight),
    }
}

#[test]
fn no_view_skips_source_validation_and_clears_stale_extraction() {
    let mut app = sprite_app();
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<ExtractedSprites>()
        .push(placeholder_extracted_sprite());
    world
        .spawn(Sprite::from_color(Vec2::ONE, Color::WHITE))
        .remove::<GlobalTransform>();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(app.world().resource::<ExtractedSprites>().is_empty());
    assert!(app.world().resource::<SpriteBatches>().is_empty());
    assert_eq!(
        *app.world().resource::<SpriteRenderStats>(),
        SpriteRenderStats::default()
    );
}

#[test]
fn distinct_keys_share_one_stream_and_retained_ranges_keep_their_frame() {
    let mut items: Vec<_> = (0..1024)
        .map(|i| QueuedSpriteItem {
            sort_key: i as i32,
            ..queued_item(i)
        })
        .collect();
    let mut batches = build_sprite_batches(&items);
    assert_eq!(batches.len(), items.len());
    let ptr = batches[0].instances.as_ptr();
    for (i, batch) in batches.iter().enumerate() {
        assert_eq!(batch.instances.as_ptr(), ptr.wrapping_add(i));
    }
    queue::fill_batches(&items, &mut batches);
    assert_eq!(batches[0].instances.as_ptr(), ptr);
    let retained = batches[0].clone();
    items[0].instance.center.x += 1.;
    queue::fill_batches(&items, &mut batches);
    assert_ne!(retained.instances[0], batches[0].instances[0]);
}

#[test]
#[ignore = "CPU throughput measurement"]
fn throughput_sprite_batches_10k() {
    let items: Vec<_> = (0..10_000).map(queued_item).collect();
    let mut batches = build_sprite_batches(&items);
    let ptr = batches[0].instances.as_ptr();
    let mut samples = [Duration::ZERO; 101];
    for sample in &mut samples {
        let start = std::time::Instant::now();
        queue::fill_batches(std::hint::black_box(&items), &mut batches);
        *sample = start.elapsed();
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].instances.len(), items.len());
        assert_eq!(batches[0].instances.as_ptr(), ptr);
    }
    samples.sort_unstable();
    eprintln!("10k fill_batches median {:?}", samples[50]);
}

#[test]
fn sprite_batches_shrink_a_spike_then_reuse_the_10k_stream() {
    let mut queued = QueuedSpriteItems::default();
    let mut batches = SpriteBatches::default();
    let mut usage = queue::BatchUsage::default();
    for i in 0..65_536 {
        queued.push(QueuedSpriteItem {
            sort_key: i as i32,
            ..queued_item(i)
        });
    }
    queue::finish_batches(&mut queued, &mut batches, &mut usage);
    assert_eq!(batches.len(), 65_536);
    queued.clear();
    for i in 0..10_000 {
        queued.push(queued_item(i));
    }
    for _ in 0..63 {
        queue::finish_batches(&mut queued, &mut batches, &mut usage);
    }
    assert_eq!(batches.batches[0].instances.data.capacity(), 65536);
    assert!(batches.batches.capacity() >= 65536);
    queue::finish_batches(&mut queued, &mut batches, &mut usage);
    assert_eq!(batches.batches[0].instances.data.capacity(), 16384);
    assert_eq!(batches.batches.capacity(), 16384);
    let ptr = batches.batches[0].instances.as_ptr();
    let queue_ptr = queued.as_slice().as_ptr();
    for _ in 0..65 {
        queue::finish_batches(&mut queued, &mut batches, &mut usage);
        assert_eq!(batches.len(), 1);
        assert_eq!(batches.batches[0].instances.as_ptr(), ptr);
        assert_eq!(queued.as_slice().as_ptr(), queue_ptr);
    }
}
