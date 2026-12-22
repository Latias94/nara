use std::time::Duration;
#[cfg(feature = "shader-reflect")]
use std::{collections::BTreeMap, sync::Arc};

use nara_app::{App, CoreStage, RuntimeInstance};
#[cfg(feature = "shader-reflect")]
use nara_asset::AssetPath;
use nara_asset::{AssetEvents, AssetStates, Assets, Handle};
use nara_core::{Color, Vec2};
use nara_ecs::{Entity, World, schedule::IntoScheduleConfigs};
use nara_render_2d::{
    Camera, FlatViewPlugin,
    material::{AlphaMode, SamplerDescriptor},
    sprite::{Sprite, TextureRegion},
    sprite_render::{
        SpriteRenderPlugin, SpriteRenderStats,
        batching::{
            ExtractedSpriteKind, ExtractedSprites, QueuedSpriteItems, SpriteBatchKind,
            SpriteBatches, TextureUvRect,
        },
    },
    tilemap::{TileAtlasLayout, TileCell, TileCoord, TileIndex, TileSet, Tilemap},
};
#[cfg(feature = "shader-reflect")]
use nara_render_2d::{
    material::{
        Material2dDeclaration, Material2dLibrary, MaterialParameters, MaterialTextureDeclaration,
    },
    sprite_render::batching::PreparedTexture2d,
};
#[cfg(feature = "shader-reflect")]
use nara_render_core::image::PreparedImageSnapshot;
use nara_render_core::image::{
    ImageAsset, ImageColorSpace, ImageExtent, ImageFormat, ImagePreparePlugin, PreparedImages,
    image_resource_key,
};
use nara_render_core::{
    ExtractedView, ExtractedViews, RenderImage2d, RenderPlugin, RenderTarget, RenderViewId,
    ViewLoadOp, ViewMapping2d, ViewportRect, runtime_integration::RenderExtractSet,
};
use nara_render_data::RenderLayers;
use nara_scene::spatial::{ChildOf, GlobalTransform, Transform, Visibility};

mod gameplay;
#[cfg(feature = "shader-reflect")]
mod material;
#[cfg(feature = "shader-reflect")]
mod visibility;
mod visual;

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

fn place_parented(world: &mut World, child: Entity, parent: Entity) {
    world.entity_mut(child).insert(ChildOf(parent));
}

fn sprite_app() -> App {
    let mut app = App::new();
    app.add_plugins((
        nara_scene::spatial::SpatialPlugin,
        RenderPlugin::default(),
        FlatViewPlugin,
        ImagePreparePlugin,
        SpriteRenderPlugin,
    ))
    .unwrap();
    // This suite inspects extraction and material diagnostics even after the last camera retires.
    app.init_resource::<nara_render_2d::sprite_render::batching::ExtractSpritesWithoutViews>()
        .unwrap();
    app
}

fn start_runtime(app: App) -> RuntimeInstance {
    RuntimeInstance::start(app).unwrap()
}

#[test]
fn sprite_extraction_preserves_rotation_axes() {
    let mut app = sprite_app();
    app.world_mut().unwrap().spawn((
        Sprite::from_color(Vec2::new(4.0, 2.0), Color::WHITE),
        Transform {
            rotation: nara_core::Quat::from_rotation_z(std::f32::consts::FRAC_PI_2),
            ..Transform::default()
        },
    ));

    let mut runtime = nara_app::RuntimeInstance::start(app).unwrap();
    runtime.drive(Duration::ZERO).unwrap();
    let extracted = &runtime.world().resource::<ExtractedSprites>().as_slice()[0];

    assert!(
        extracted
            .world_x_axis
            .abs_diff_eq(Vec2::new(0.0, 2.0), 0.000_001)
    );
    assert!(
        extracted
            .world_y_axis
            .abs_diff_eq(Vec2::new(-1.0, 0.0), 0.000_001)
    );
    runtime.finish().unwrap();
}

#[test]
fn extraction_uses_sibling_order_when_entity_allocation_is_reversed() {
    fn extracted_colors(reverse_allocation: bool) -> Vec<Color> {
        let mut app = sprite_app();
        let red_color = Color::rgb(1.0, 0.0, 0.0);
        let blue_color = Color::rgb(0.0, 0.0, 1.0);
        let (red, blue) = if reverse_allocation {
            let blue = app
                .world_mut()
                .unwrap()
                .spawn((
                    Sprite::from_color(Vec2::ONE, blue_color),
                    Transform::default(),
                ))
                .id();
            let red = app
                .world_mut()
                .unwrap()
                .spawn((
                    Sprite::from_color(Vec2::ONE, red_color),
                    Transform::default(),
                ))
                .id();
            (red, blue)
        } else {
            let red = app
                .world_mut()
                .unwrap()
                .spawn((
                    Sprite::from_color(Vec2::ONE, red_color),
                    Transform::default(),
                ))
                .id();
            let blue = app
                .world_mut()
                .unwrap()
                .spawn((
                    Sprite::from_color(Vec2::ONE, blue_color),
                    Transform::default(),
                ))
                .id();
            (red, blue)
        };
        app.world_mut()
            .unwrap()
            .spawn_empty()
            .add_children(&[red, blue]);

        let mut runtime = RuntimeInstance::start(app).unwrap();
        runtime.drive(Duration::ZERO).unwrap();

        let extracted = runtime.world().resource::<ExtractedSprites>();
        assert_eq!(
            extracted
                .as_slice()
                .iter()
                .map(|sprite| sprite.source_order)
                .collect::<Vec<_>>(),
            vec![0, 1]
        );
        let colors = extracted
            .as_slice()
            .iter()
            .map(|sprite| sprite.color)
            .collect();
        runtime.finish().unwrap();
        colors
    }

    let expected = vec![Color::rgb(1.0, 0.0, 0.0), Color::rgb(0.0, 0.0, 1.0)];
    assert_eq!(extracted_colors(false), expected);
    assert_eq!(
        extracted_colors(true),
        vec![Color::rgb(1.0, 0.0, 0.0), Color::rgb(0.0, 0.0, 1.0),]
    );
}

#[test]
fn world_depth_and_authored_layers_sort_together_before_sibling_order() {
    let mut app = sprite_app();
    let world = app.world_mut().unwrap();
    world.spawn((
        Camera {
            viewport: Some(ViewportRect::new(0, 0, 100, 100).unwrap()),
            ..Camera::default()
        },
        Transform::IDENTITY,
    ));
    let actor = world
        .spawn((
            Sprite::from_color(Vec2::ONE, Color::WHITE).with_layer(2),
            (
                Transform::IDENTITY,
                nara_scene::spatial::RenderOrder2d {
                    sub_order: -0.25,
                    ..Default::default()
                },
            ),
        ))
        .id();
    let mut tilemap = Tilemap::new(Vec2::ONE).with_layer(1);
    tilemap.set_cell(TileCoord::new(0, 0), TileCell::new(TileIndex::new(0)));
    let foreground = world
        .spawn((
            tilemap,
            (
                Transform::IDENTITY,
                nara_scene::spatial::RenderOrder2d {
                    sub_order: 0.75,
                    ..Default::default()
                },
            ),
        ))
        .id();
    world
        .spawn(nara_scene::spatial::RenderOrder2d {
            sub_order: 4.0,
            ..Default::default()
        })
        .add_children(&[foreground, actor]);
    let background = world
        .spawn((
            Sprite::from_color(Vec2::ONE, Color::BLACK).with_layer(6),
            (
                Transform::IDENTITY,
                nara_scene::spatial::RenderOrder2d {
                    sub_order: -0.5,
                    ..Default::default()
                },
            ),
        ))
        .id();
    let mut runtime = RuntimeInstance::start(app).unwrap();

    runtime.drive(Duration::ZERO).unwrap();

    let order = runtime
        .world()
        .resource::<QueuedSpriteItems>()
        .as_slice()
        .iter()
        .map(|item| (item.entity, item.layer, item.world_z))
        .collect::<Vec<_>>();
    runtime.finish().unwrap();
    assert_eq!(
        order,
        [
            (foreground, 1, 4.75),
            (actor, 2, 3.75),
            (background, 6, -0.5),
        ]
    );
}

#[test]
fn same_layer_sprites_sort_by_painter_depth_then_sibling_order() {
    let mut app = sprite_app();
    let world = app.world_mut().unwrap();
    world.spawn((
        Camera {
            viewport: Some(ViewportRect::new(0, 0, 100, 100).unwrap()),
            ..Camera::default()
        },
        Transform::IDENTITY,
    ));
    let mut spawn = |z| {
        world
            .spawn((
                Sprite::from_color(Vec2::ONE, Color::WHITE).with_layer(2),
                (
                    Transform::IDENTITY,
                    nara_scene::spatial::RenderOrder2d {
                        sub_order: z,
                        ..Default::default()
                    },
                ),
            ))
            .id()
    };
    let later_sibling = spawn(1.0);
    let earlier_sibling = spawn(1.0);
    let near = spawn(2.0);
    world
        .spawn(nara_scene::spatial::RenderOrder2d {
            sub_order: 4.0,
            ..Default::default()
        })
        .add_children(&[near, earlier_sibling, later_sibling]);
    let mut runtime = RuntimeInstance::start(app).unwrap();
    runtime.drive(Duration::ZERO).unwrap();
    let order: Vec<_> = runtime
        .world()
        .resource::<QueuedSpriteItems>()
        .as_slice()
        .iter()
        .map(|item| (item.entity, item.world_z))
        .collect();
    runtime.finish().unwrap();
    assert_eq!(
        order,
        [(earlier_sibling, 5.0), (later_sibling, 5.0), (near, 6.0)]
    );
}

#[test]
fn y_sort_anchors_use_world_affines_for_sprites_and_tile_cells() {
    let mut app = sprite_app();
    app.world_mut().unwrap().spawn((
        Sprite::from_color(Vec2::ONE, Color::WHITE).with_y_sort_anchor(Vec2::new(2.0, 0.0)),
        Transform {
            translation: Vec2::new(0.0, 10.0).extend(0.0),
            rotation: nara_core::Quat::from_rotation_z(std::f32::consts::FRAC_PI_2),
            ..Transform::default()
        },
    ));
    let mut tilemap = Tilemap::new(Vec2::new(4.0, 4.0)).with_y_sort_anchor(Vec2::new(0.0, -2.0));
    tilemap.set_cell(TileCoord::new(0, 1), TileCell::new(TileIndex::new(0)));
    app.world_mut()
        .unwrap()
        .spawn((tilemap, Transform::from_xy(0.0, 3.0)));
    let mut runtime = RuntimeInstance::start(app).unwrap();

    runtime.drive(Duration::ZERO).unwrap();

    let anchors = runtime
        .world()
        .resource::<ExtractedSprites>()
        .as_slice()
        .iter()
        .map(|sprite| sprite.world_sort_y)
        .collect::<Vec<_>>();
    runtime.finish().unwrap();
    assert!((anchors[0] - 12.0).abs() < 0.000_001);
    assert!((anchors[1] - 7.0).abs() < 0.000_001);
}

#[test]
fn tilemap_cells_lower_to_world_positions() {
    let mut app = sprite_app();
    let mut tilemap = Tilemap::new(Vec2::new(10.0, 20.0)).with_layer(2);
    tilemap.set_cell(
        TileCoord::new(1, -1),
        TileCell::new(TileIndex::new(3)).with_color(Color::rgb(0.5, 0.25, 1.0)),
    );
    app.world_mut()
        .expect("app should allow world mutation")
        .spawn((
            tilemap,
            Transform {
                translation: Vec2::new(5.0, 5.0).extend(0.0),
                ..Transform::default()
            },
        ));

    let mut runtime = nara_app::RuntimeInstance::start(app).unwrap();
    runtime.drive(Duration::ZERO).unwrap();

    let extracted = runtime.world().resource::<ExtractedSprites>();
    assert_eq!(extracted.len(), 1);
    assert_eq!(
        extracted.as_slice()[0].kind,
        ExtractedSpriteKind::TilemapCell {
            coord: TileCoord::new(1, -1),
            tile: TileIndex::new(3),
        }
    );
    assert_eq!(extracted.as_slice()[0].world_center, Vec2::new(20.0, -5.0));
    assert_eq!(extracted.as_slice()[0].world_x_axis, Vec2::new(5.0, 0.0));
    assert_eq!(extracted.as_slice()[0].world_y_axis, Vec2::new(0.0, 10.0));
    assert_eq!(extracted.as_slice()[0].layer, 2);
    runtime.finish().unwrap();
}

#[test]
fn parented_sprite_uses_the_completed_global_affine() {
    let mut app = sprite_app();
    let parent_transform = Transform {
        translation: Vec2::new(20.0, 30.0).extend(0.0),
        rotation: nara_core::Quat::from_rotation_z(std::f32::consts::FRAC_PI_2),
        scale: Vec2::new(2.0, 3.0).extend(1.0),
    };
    let child_transform = Transform::from_translation(Vec2::new(4.0, -2.0).extend(0.0));
    let (parent, child) = {
        let world = app.world_mut().unwrap();
        let parent = world.spawn(parent_transform).id();
        let child = world
            .spawn((
                Sprite::from_color(Vec2::new(4.0, 2.0), Color::WHITE),
                child_transform,
            ))
            .id();
        place_parented(world, child, parent);
        (parent, child)
    };

    let mut runtime = nara_app::RuntimeInstance::start(app).unwrap();
    runtime.drive(Duration::ZERO).unwrap();

    let expected = projected(GlobalTransform::from_affine(
        parent_transform.affine() * child_transform.affine(),
    ));
    let extracted = &runtime.world().resource::<ExtractedSprites>().as_slice()[0];
    assert_eq!(extracted.entity, child);
    assert!(
        extracted
            .world_center
            .abs_diff_eq(expected.transform_point2(Vec2::ZERO), 0.000_001)
    );
    assert!(
        extracted
            .world_x_axis
            .abs_diff_eq(expected.transform_vector2(Vec2::new(2.0, 0.0)), 0.000_001)
    );
    assert!(
        extracted
            .world_y_axis
            .abs_diff_eq(expected.transform_vector2(Vec2::new(0.0, 1.0)), 0.000_001)
    );
    assert_eq!(
        runtime
            .world()
            .get::<GlobalTransform>(parent)
            .unwrap()
            .affine(),
        parent_transform.affine()
    );
    runtime.finish().unwrap();
}

#[test]
fn moving_a_sprite_parent_updates_extraction_without_mutating_child_local_state() {
    let mut app = sprite_app();
    let child_local = Transform::from_translation(Vec2::new(4.0, -2.0).extend(0.0));
    let (parent, child) = {
        let world = app.world_mut().unwrap();
        let parent = world.spawn(Transform::default()).id();
        let child = world
            .spawn((
                Sprite::from_color(Vec2::new(4.0, 2.0), Color::WHITE),
                child_local,
            ))
            .id();
        place_parented(world, child, parent);
        (parent, child)
    };

    app.add_systems(
        CoreStage::Update,
        move |time: nara_ecs::Res<nara_app::RealTime>,
              mut transforms: nara_ecs::Query<&mut Transform>| {
            if time.frame == 2 {
                transforms
                    .get_mut(parent)
                    .unwrap()
                    .set_xy(Vec2::new(20.0, 30.0));
            }
        },
    )
    .unwrap();
    let mut runtime = RuntimeInstance::start(app).unwrap();
    runtime.drive(Duration::ZERO).unwrap();
    let first_center = runtime.world().resource::<ExtractedSprites>().as_slice()[0].world_center;
    runtime.drive(Duration::ZERO).unwrap();

    let world = runtime.world();
    assert_eq!(*world.get::<Transform>(child).unwrap(), child_local);
    assert_eq!(first_center, Vec2::new(4.0, -2.0));
    assert_eq!(
        world.resource::<ExtractedSprites>().as_slice()[0].world_center,
        Vec2::new(24.0, 28.0)
    );
    runtime.finish().unwrap();
}

#[test]
fn parented_tilemap_uses_the_completed_global_affine() {
    let mut app = sprite_app();
    let parent_transform = Transform {
        translation: Vec2::new(-10.0, 15.0).extend(0.0),
        rotation: nara_core::Quat::from_rotation_z(std::f32::consts::FRAC_PI_2),
        scale: Vec2::new(2.0, 2.0).extend(1.0),
    };
    let child_transform = Transform::from_translation(Vec2::new(3.0, 4.0).extend(0.0));
    let child = {
        let world = app.world_mut().unwrap();
        let parent = world.spawn(parent_transform).id();
        let mut tilemap = Tilemap::new(Vec2::new(10.0, 20.0));
        tilemap.set_cell(TileCoord::new(1, 0), TileCell::new(TileIndex::new(2)));
        let child = world.spawn((tilemap, child_transform)).id();
        place_parented(world, child, parent);
        child
    };

    let mut runtime = nara_app::RuntimeInstance::start(app).unwrap();
    runtime.drive(Duration::ZERO).unwrap();

    let expected = projected(GlobalTransform::from_affine(
        parent_transform.affine() * child_transform.affine(),
    ));
    let extracted = &runtime.world().resource::<ExtractedSprites>().as_slice()[0];
    assert_eq!(extracted.entity, child);
    assert!(
        extracted
            .world_center
            .abs_diff_eq(expected.transform_point2(Vec2::new(15.0, 10.0)), 0.000_001)
    );
    assert!(
        extracted
            .world_x_axis
            .abs_diff_eq(expected.transform_vector2(Vec2::new(5.0, 0.0)), 0.000_001)
    );
    assert!(
        extracted
            .world_y_axis
            .abs_diff_eq(expected.transform_vector2(Vec2::new(0.0, 10.0)), 0.000_001)
    );
    runtime.finish().unwrap();
}

#[test]
fn hidden_hierarchy_leaves_only_explicitly_visible_world_renderables() {
    let mut app = sprite_app();
    let world = app.world_mut().unwrap();
    world.spawn((
        Camera {
            viewport: Some(ViewportRect::new(0, 0, 100, 100).unwrap()),
            ..Camera::default()
        },
        Transform::IDENTITY,
    ));
    let parent = world.spawn(Visibility::Inherited).id();
    let sprite = world
        .spawn((
            Sprite::from_color(Vec2::ONE, Color::WHITE),
            Transform::IDENTITY,
            ChildOf(parent),
        ))
        .id();
    let mut tilemap = Tilemap::new(Vec2::ONE);
    tilemap.set_cell(TileCoord::new(0, 0), TileCell::new(TileIndex::new(0)));
    world.spawn((tilemap, Transform::IDENTITY, ChildOf(parent)));
    app.add_systems(
        CoreStage::Update,
        move |time: nara_ecs::Res<nara_app::RealTime>, mut commands: nara_ecs::Commands| match time
            .frame
        {
            2 => {
                commands.entity(parent).insert(Visibility::Hidden);
            }
            3 => {
                commands.entity(sprite).insert(Visibility::Visible);
            }
            _ => {}
        },
    )
    .unwrap();

    let mut runtime = RuntimeInstance::start(app).unwrap();
    runtime.drive(Duration::ZERO).unwrap();
    let first = runtime.world().resource::<ExtractedSprites>().clone();
    assert_eq!(first.len(), 2);
    assert_eq!(
        runtime
            .world()
            .resource::<SpriteBatches>()
            .total_instances(),
        2
    );
    runtime.drive(Duration::ZERO).unwrap();
    assert!(runtime.world().resource::<ExtractedSprites>().is_empty());
    assert_eq!(
        runtime
            .world()
            .resource::<SpriteBatches>()
            .total_instances(),
        0
    );
    runtime.drive(Duration::ZERO).unwrap();
    let restored = runtime.world().resource::<ExtractedSprites>();
    assert_eq!(restored.as_slice(), &first.as_slice()[..1]);
    assert_eq!(restored.as_slice()[0].entity, sprite);
    assert_eq!(
        runtime
            .world()
            .resource::<SpriteBatches>()
            .total_instances(),
        1
    );
    runtime.finish().unwrap();
}

#[test]
fn deferred_tilemap_spawn_extracts_its_world_geometry_in_the_same_frame() {
    let mut app = sprite_app();
    app.add_systems(CoreStage::PostUpdate, |mut commands: nara_ecs::Commands| {
        let mut tilemap = Tilemap::new(Vec2::splat(4.0));
        tilemap.set_cell(TileCoord::new(0, 0), TileCell::new(TileIndex::new(0)));
        let parent = commands.spawn(Transform::from_xy(5.0, 10.0)).id();
        commands.spawn((tilemap, Transform::from_xy(7.0, 9.0), ChildOf(parent)));
    })
    .unwrap();

    let mut runtime = RuntimeInstance::start(app).unwrap();
    runtime.drive(Duration::ZERO).unwrap();
    let extracted = runtime.world().resource::<ExtractedSprites>();
    assert_eq!(extracted.len(), 1);
    assert_eq!(extracted.as_slice()[0].world_center, Vec2::new(14.0, 21.0));
    runtime.finish().unwrap();
}

#[test]
fn queueing_records_missing_prepared_texture_snapshot() {
    let mut app = sprite_app();
    app.world_mut()
        .expect("app should allow world mutation")
        .spawn((
            Camera {
                viewport: Some(ViewportRect::new(0, 0, 100, 100).unwrap()),
                ..Camera::default()
            },
            Transform::default(),
        ));
    app.world_mut()
        .expect("app should allow world mutation")
        .spawn((
            Sprite::from_image(
                nara_asset::allocate_anonymous_handle::<ImageAsset>().unwrap(),
                Vec2::new(10.0, 10.0),
            ),
            Transform::default(),
        ));

    let mut runtime = nara_app::RuntimeInstance::start(app).unwrap();
    runtime.drive(Duration::ZERO).unwrap();

    let queued = runtime.world().resource::<QueuedSpriteItems>();
    let stats = runtime.world().resource::<SpriteRenderStats>();
    assert!(queued.is_empty());
    assert_eq!(stats.unprepared_textures, 1);
    runtime.finish().unwrap();
}

#[test]
fn queueing_uses_prepared_image_resource_keys_and_uvs() {
    let image = nara_asset::allocate_anonymous_handle::<ImageAsset>().unwrap();
    let mut app = sprite_app();
    insert_loaded_image(&mut app, image);
    app.world_mut()
        .expect("app should allow world mutation")
        .spawn((
            Camera {
                viewport: Some(ViewportRect::new(0, 0, 100, 100).unwrap()),
                ..Camera::default()
            },
            Transform::default(),
        ));
    app.world_mut()
        .expect("app should allow world mutation")
        .spawn((
            Sprite::from_image(image, Vec2::new(10.0, 10.0))
                .with_texture_region(TextureRegion::new(Vec2::new(0.25, 0.0), Vec2::splat(0.5))),
            Transform::default(),
        ));

    let mut runtime = nara_app::RuntimeInstance::start(app).unwrap();
    runtime.drive(Duration::ZERO).unwrap();

    let queued = runtime.world().resource::<QueuedSpriteItems>();
    let batches = runtime.world().resource::<SpriteBatches>();
    let stats = runtime.world().resource::<SpriteRenderStats>();
    assert_eq!(queued.len(), 1);
    assert_eq!(
        queued.as_slice()[0].image.as_ref().map(|texture| texture
            .asset()
            .unwrap()
            .identity()
            .key()),
        Some(image_resource_key(image))
    );
    assert_eq!(
        queued.as_slice()[0].instance.uv,
        TextureUvRect::new(Vec2::new(0.25, 0.0), Vec2::splat(0.5))
    );
    assert_eq!(batches.len(), 1);
    assert_eq!(
        batches.as_slice()[0].image.as_ref().map(|texture| texture
            .asset()
            .unwrap()
            .identity()
            .key()),
        Some(image_resource_key(image))
    );
    assert_eq!(stats.unprepared_textures, 0);
    let prepared = runtime
        .world()
        .resource::<PreparedImages>()
        .get(image_resource_key(image))
        .unwrap();
    assert_eq!(
        queued.as_slice()[0]
            .image
            .as_ref()
            .and_then(|texture| texture.asset()),
        Some(prepared)
    );
    assert_eq!(
        batches.as_slice()[0]
            .image
            .as_ref()
            .and_then(|texture| texture.asset()),
        Some(prepared)
    );
    runtime.finish().unwrap();
}

#[cfg(feature = "shader-reflect")]
#[test]
fn custom_material_captures_second_texture_and_preserves_stock_order() {
    let texture = nara_asset::allocate_anonymous_handle().unwrap();
    let materials = palette_materials("test.palette", AlphaMode::Opaque);
    let material = materials
        .current("test.palette")
        .unwrap()
        .bind(
            &PaletteParameters {
                x: 1.0,
                y: 0.5,
                z: 0.0,
                w: 0.0,
            },
            BTreeMap::from([(
                "palette".to_owned(),
                nara_asset::TextureRef::handle(texture),
            )]),
        )
        .unwrap();
    let mut app = sprite_app();
    insert_loaded_image(&mut app, texture);
    let world = app.world_mut().unwrap();
    world.spawn((
        Camera {
            target: RenderTarget::Image(RenderImage2d::allocate_handle().unwrap()),
            viewport: Some(ViewportRect::new(0, 0, 100, 100).unwrap()),
            projection: nara_render_data::CameraProjection::Orthographic {
                height: 100.0,
                zoom: 1.0,
                near: 0.1,
                far: 1000.0,
            },
            ..Default::default()
        },
        Transform::default(),
    ));
    let stock = world
        .spawn((
            Sprite::from_color(Vec2::ONE, Color::WHITE),
            Transform::default(),
        ))
        .id();
    let custom = world
        .spawn((
            Sprite::from_color(Vec2::ONE, Color::WHITE),
            material.clone(),
            Transform::default(),
        ))
        .id();
    let mut tilemap = Tilemap::new(Vec2::ONE);
    tilemap.set_cell(TileCoord::new(0, 0), TileCell::new(TileIndex::new(0)));
    let tile = world
        .spawn((tilemap, material.clone(), Transform::default()))
        .id();
    let mut runtime = RuntimeInstance::start(app).unwrap();

    runtime.drive(Duration::ZERO).unwrap();

    let queued = runtime
        .world()
        .resource::<QueuedSpriteItems>()
        .as_slice()
        .to_vec();
    let extracted = runtime.world().resource::<ExtractedSprites>().clone();
    let batches = runtime.world().resource::<SpriteBatches>().clone();
    runtime.finish().unwrap();
    assert_eq!(
        queued.iter().map(|item| item.entity).collect::<Vec<_>>(),
        vec![stock, custom, tile]
    );
    assert!(queued[0].material_extension.is_none());
    for item in &queued[1..] {
        let extension = item.material_extension.as_ref().unwrap();
        let original = extracted
            .as_slice()
            .iter()
            .find(|draw| draw.entity == item.entity)
            .unwrap()
            .material_extension
            .as_ref()
            .unwrap();
        assert!(Arc::ptr_eq(extension, original));
        assert_eq!(extension.binding, material);
        assert_eq!(extension.textures.len(), 1);
        assert_eq!(extension.textures[0].0, 1);
        assert_eq!(
            extension.textures[0].1.asset().unwrap().identity().key(),
            image_resource_key(texture)
        );
        assert_eq!(
            extension.textures[0].1.asset().unwrap().resource().pixels(),
            &[255; 16]
        );
        assert_eq!(item.material.alpha_mode, AlphaMode::Opaque);
    }
    assert_eq!(batches.total_instances(), 3);
}

#[cfg(feature = "shader-reflect")]
#[test]
fn missing_custom_material_texture_skips_only_that_item() {
    let materials = palette_materials(
        "test.palette",
        AlphaMode::Blend(nara_asset::BlendMode::Straight),
    );
    let material = materials
        .current("test.palette")
        .unwrap()
        .bind(
            &PaletteParameters {
                x: 0.0,
                y: 0.0,
                z: 0.0,
                w: 0.0,
            },
            BTreeMap::from([(
                "palette".to_owned(),
                nara_asset::TextureRef::handle(nara_asset::allocate_anonymous_handle().unwrap()),
            )]),
        )
        .unwrap();
    let mut app = sprite_app();
    let world = app.world_mut().unwrap();
    world.spawn((
        Camera {
            target: RenderTarget::Image(RenderImage2d::allocate_handle().unwrap()),
            viewport: Some(ViewportRect::new(0, 0, 100, 100).unwrap()),
            projection: nara_render_data::CameraProjection::Orthographic {
                height: 100.0,
                zoom: 1.0,
                near: 0.1,
                far: 1000.0,
            },
            ..Default::default()
        },
        Transform::default(),
    ));
    let stock = world
        .spawn((
            Sprite::from_color(Vec2::ONE, Color::WHITE),
            Transform::default(),
        ))
        .id();
    world.spawn((
        Sprite::from_color(Vec2::ONE, Color::WHITE),
        material,
        Transform::default(),
    ));
    let mut runtime = RuntimeInstance::start(app).unwrap();

    runtime.drive(Duration::ZERO).unwrap();

    let queued = runtime
        .world()
        .resource::<QueuedSpriteItems>()
        .as_slice()
        .to_vec();
    let unprepared = runtime
        .world()
        .resource::<SpriteRenderStats>()
        .unprepared_textures;
    let extracted = runtime.world().resource::<ExtractedSprites>().as_slice();
    assert_eq!(extracted.len(), 1);
    assert_eq!(extracted[0].entity, stock);
    assert_eq!(extracted[0].source_order, 0);
    assert!(extracted[0].material_extension.is_none());
    runtime.finish().unwrap();
    assert_eq!(
        queued.iter().map(|item| item.entity).collect::<Vec<_>>(),
        vec![stock]
    );
    assert_eq!(unprepared, 1);
}

#[test]
fn same_image_with_different_samplers_splits_batches() {
    let image = nara_asset::allocate_anonymous_handle::<ImageAsset>().unwrap();
    let mut app = sprite_app();
    insert_loaded_image(&mut app, image);
    app.world_mut()
        .expect("app should allow world mutation")
        .spawn((
            Camera {
                viewport: Some(ViewportRect::new(0, 0, 100, 100).unwrap()),
                ..Camera::default()
            },
            Transform::default(),
        ));
    app.world_mut()
        .expect("app should allow world mutation")
        .spawn((
            Sprite::from_image(image, Vec2::new(10.0, 10.0)),
            Transform::default(),
        ));
    app.world_mut()
        .expect("app should allow world mutation")
        .spawn((
            Sprite::from_image(image, Vec2::new(10.0, 10.0))
                .with_sampler(SamplerDescriptor::NEAREST_CLAMP),
            Transform::default(),
        ));

    let mut runtime = nara_app::RuntimeInstance::start(app).unwrap();
    runtime.drive(Duration::ZERO).unwrap();

    let batches = runtime.world().resource::<SpriteBatches>();
    assert_eq!(batches.len(), 2);
    assert_eq!(
        batches.as_slice()[0].image.as_ref().map(|texture| texture
            .asset()
            .unwrap()
            .identity()
            .key()),
        Some(image_resource_key(image))
    );
    assert_eq!(
        batches.as_slice()[1].image.as_ref().map(|texture| texture
            .asset()
            .unwrap()
            .identity()
            .key()),
        Some(image_resource_key(image))
    );
    assert_ne!(
        batches.as_slice()[0].material.sampler,
        batches.as_slice()[1].material.sampler
    );
    runtime.finish().unwrap();
}

#[test]
fn app_pipeline_extracts_tilemaps_into_batches() {
    let target = RenderTarget::Image(RenderImage2d::allocate_handle().unwrap());
    let mut app = sprite_app();
    app.world_mut()
        .expect("app should allow world mutation")
        .spawn((
            Camera {
                target,
                viewport: Some(ViewportRect::new(0, 0, 100, 100).unwrap()),
                projection: nara_render_data::CameraProjection::Orthographic {
                    height: 100.0,
                    zoom: 1.0,
                    near: 0.1,
                    far: 1000.0,
                },
                ..Camera::default()
            },
            Transform::default(),
        ));
    let mut tilemap = Tilemap::new(Vec2::new(10.0, 10.0));
    tilemap.set_cell(
        TileCoord::new(0, 0),
        TileCell::new(TileIndex::new(1)).with_color(Color::rgb(1.0, 0.0, 0.0)),
    );
    app.world_mut()
        .expect("app should allow world mutation")
        .spawn((tilemap, Transform::default()));

    let mut runtime = nara_app::RuntimeInstance::start(app).unwrap();
    runtime.drive(Duration::ZERO).unwrap();

    let batches = runtime.world().resource::<SpriteBatches>();
    assert_eq!(batches.total_instances(), 1);
    assert_eq!(batches.as_slice()[0].kind, SpriteBatchKind::Tilemap);
    assert_eq!(batches.as_slice()[0].target, target);
    assert!(
        batches.as_slice()[0].instances[0]
            .center
            .abs_diff_eq(Vec2::new(0.1, 0.1), 0.000_001)
    );
    runtime.finish().unwrap();
}

#[test]
fn tilemap_extraction_applies_tileset_image_and_atlas_uvs() {
    let tileset = nara_asset::allocate_anonymous_handle().unwrap();
    let image = nara_asset::allocate_anonymous_handle::<ImageAsset>().unwrap();
    let mut tilesets = Assets::<TileSet>::default();
    tilesets.insert(
        tileset,
        TileSet::from_image(image, TileAtlasLayout::grid(Vec2::new(16.0, 16.0), 4, 2)),
    );

    let mut app = sprite_app();
    app.world_mut()
        .expect("app should allow world mutation")
        .insert_resource(tilesets);
    let mut tilemap = Tilemap::new(Vec2::new(16.0, 16.0)).with_tileset(tileset);
    tilemap.set_cell(TileCoord::new(0, 0), TileCell::new(TileIndex::new(5)));
    app.world_mut()
        .expect("app should allow world mutation")
        .spawn((tilemap, Transform::default()));

    let mut runtime = nara_app::RuntimeInstance::start(app).unwrap();
    runtime.drive(Duration::ZERO).unwrap();

    let extracted = runtime.world().resource::<ExtractedSprites>();
    assert_eq!(extracted.len(), 1);
    assert_eq!(
        extracted.as_slice()[0].material.texture,
        Some(nara_asset::TextureRef::handle(image))
    );
    assert_eq!(
        extracted.as_slice()[0].texture_region,
        TextureUvRect::new(Vec2::new(0.25, 0.5), Vec2::new(0.25, 0.5))
    );
    assert_eq!(
        runtime
            .world()
            .resource::<SpriteRenderStats>()
            .invalid_tile_regions,
        0
    );
    runtime.finish().unwrap();
}

#[test]
fn a_missing_tileset_handle_does_not_render_its_cells_as_white_quads() {
    let mut app = sprite_app();
    app.world_mut().unwrap().spawn((
        Camera {
            target: RenderTarget::Image(RenderImage2d::allocate_handle().unwrap()),
            viewport: Some(ViewportRect::new(0, 0, 100, 100).unwrap()),
            projection: nara_render_data::CameraProjection::Orthographic {
                height: 100.0,
                zoom: 1.0,
                near: 0.1,
                far: 1000.0,
            },
            ..Camera::default()
        },
        Transform::default(),
    ));
    let missing = nara_asset::allocate_anonymous_handle::<TileSet>().unwrap();
    let mut tilemap = Tilemap::new(Vec2::new(16.0, 16.0)).with_tileset(missing);
    tilemap.set_cell(TileCoord::new(0, 0), TileCell::new(TileIndex::new(0)));
    app.world_mut()
        .unwrap()
        .spawn((tilemap, Transform::default()));

    let mut runtime = nara_app::RuntimeInstance::start(app).unwrap();
    runtime.drive(Duration::ZERO).unwrap();
    let extracted = runtime.world().resource::<ExtractedSprites>().len();
    let queued = runtime.world().resource::<QueuedSpriteItems>().len();
    let instances = runtime
        .world()
        .resource::<SpriteBatches>()
        .total_instances();
    let missing_tilesets = runtime
        .world()
        .resource::<SpriteRenderStats>()
        .missing_tilesets;
    runtime.finish().unwrap();

    assert_eq!(extracted, 0);
    assert_eq!(queued, 0);
    assert_eq!(instances, 0);
    assert_eq!(missing_tilesets, 1);
}

#[test]
fn tilemap_extraction_skips_out_of_range_atlas_tiles() {
    let tileset = nara_asset::allocate_anonymous_handle().unwrap();
    let image = nara_asset::allocate_anonymous_handle::<ImageAsset>().unwrap();
    let mut tilesets = Assets::<TileSet>::default();
    tilesets.insert(
        tileset,
        TileSet::from_image(image, TileAtlasLayout::grid(Vec2::new(16.0, 16.0), 4, 2)),
    );

    let mut app = sprite_app();
    app.world_mut()
        .expect("app should allow world mutation")
        .insert_resource(tilesets);
    let mut tilemap = Tilemap::new(Vec2::new(16.0, 16.0)).with_tileset(tileset);
    tilemap.set_cell(TileCoord::new(0, 0), TileCell::new(TileIndex::new(8)));
    app.world_mut()
        .expect("app should allow world mutation")
        .spawn((tilemap, Transform::default()));

    let mut runtime = nara_app::RuntimeInstance::start(app).unwrap();
    runtime.drive(Duration::ZERO).unwrap();

    assert_eq!(runtime.world().resource::<ExtractedSprites>().len(), 0);
    let stats = runtime.world().resource::<SpriteRenderStats>();
    assert_eq!(stats.invalid_tile_regions, 1);
    assert_eq!(stats.extracted_tile_cells, 0);
    runtime.finish().unwrap();
}

#[test]
fn dirty_tile_chunks_can_clear_without_losing_authored_cells() {
    let mut tilemap = Tilemap::default();
    let coord = TileCoord::new(-1, 2);
    let cell = TileCell::new(TileIndex::new(5));

    tilemap.set_cell(coord, cell);
    tilemap.clear_dirty_chunks();

    assert_eq!(tilemap.get_cell(coord), Some(&cell));
    assert_eq!(tilemap.dirty_chunks().count(), 0);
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

fn projected(global: GlobalTransform) -> nara_core::Affine2 {
    let (origin, x_axis, y_axis, _) = global.affine_2d_axes();
    nara_core::Affine2::from_cols(x_axis, y_axis, origin)
}
