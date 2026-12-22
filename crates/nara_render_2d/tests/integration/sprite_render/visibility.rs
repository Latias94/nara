use super::*;
use nara_core::Mat3;

#[test]
fn each_view_keeps_its_order_while_offscreen_material_diagnostics_run_once() {
    let materials = palette_materials(
        "test.visibility-material",
        AlphaMode::Blend(nara_asset::BlendMode::Straight),
    );
    let missing = nara_asset::allocate_anonymous_handle().unwrap();
    let binding = materials
        .current("test.visibility-material")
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
                nara_asset::TextureRef::handle(missing),
            )]),
        )
        .unwrap();
    let mut app = sprite_app();
    let world = app.world_mut().unwrap();
    let cameras = [(7, Vec2::ZERO), (-2, Vec2::new(10.0, 0.0))].map(|(order, translation)| {
        world
            .spawn((
                Camera {
                    order,
                    target: RenderTarget::Image(RenderImage2d::allocate_handle().unwrap()),
                    viewport: Some(clip_view().viewport),
                    projection: nara_render_data::CameraProjection::Orthographic {
                        height: 2.0,
                        zoom: 1.0,
                        near: 0.1,
                        far: 1000.0,
                    },
                    ..Camera::default()
                },
                Transform::from_translation(translation.extend(0.0)),
            ))
            .id()
    });
    let sprites = [
        (
            Sprite::from_color(Vec2::splat(0.2), Color::WHITE).with_layer(2),
            Vec2::ZERO,
        ),
        (
            Sprite::from_color(Vec2::splat(0.2), Color::WHITE).with_layer(-1),
            Vec2::new(10.0, 0.0),
        ),
        (
            Sprite::from_color(Vec2::new(12.0, 0.2), Color::WHITE).with_layer(1),
            Vec2::new(5.0, 0.0),
        ),
        (
            Sprite::from_color(Vec2::splat(0.2), Color::WHITE)
                .with_layer(1)
                .with_y_sort_anchor(Vec2::new(0.0, 10.0)),
            Vec2::ZERO,
        ),
        (
            Sprite::from_color(Vec2::splat(0.2), Color::WHITE)
                .with_layer(1)
                .with_sort_key(1)
                .with_y_sort_anchor(Vec2::new(0.0, 20.0)),
            Vec2::ZERO,
        ),
        (
            Sprite::from_image(missing, Vec2::splat(2.0)),
            Vec2::splat(100.0),
        ),
        (
            Sprite::from_color(Vec2::splat(2.0), Color::WHITE)
                .with_texture_region(TextureRegion::new(Vec2::ZERO, Vec2::splat(-1.0))),
            Vec2::splat(100.0),
        ),
        (
            Sprite::from_color(Vec2::splat(2.0), Color::WHITE),
            Vec2::splat(100.0),
        ),
    ]
    .map(|(sprite, translation)| {
        world
            .spawn((sprite, Transform::from_translation(translation.extend(0.0))))
            .id()
    });
    world.entity_mut(sprites[7]).insert(binding);
    app.add_systems(CoreStage::Update, move |world: &mut World| {
        if world.resource::<nara_app::RealTime>().frame == 2 {
            for camera in cameras {
                world.entity_mut(camera).remove::<Camera>();
            }
        }
    })
    .unwrap();
    let mut runtime = RuntimeInstance::start(app).unwrap();
    runtime.drive(Duration::ZERO).unwrap();

    let world = runtime.world();
    assert_eq!(
        world
            .resource::<ExtractedSprites>()
            .as_slice()
            .iter()
            .map(|draw| draw.entity)
            .collect::<Vec<_>>(),
        sprites[..7]
    );
    let stats = world.resource::<SpriteRenderStats>();
    assert_eq!(stats.unprepared_textures, 2);
    assert_eq!(stats.invalid_texture_regions, 1);
    assert_eq!(stats.queued_items, 6);
    let queued = world.resource::<QueuedSpriteItems>().as_slice();
    assert_eq!(
        queued
            .iter()
            .map(|item| (item.view_index, item.entity))
            .collect::<Vec<_>>(),
        vec![
            (0, sprites[1]),
            (0, sprites[2]),
            (1, sprites[3]),
            (1, sprites[2]),
            (1, sprites[4]),
            (1, sprites[0]),
        ]
    );
    assert_eq!(
        queued
            .iter()
            .map(|item| item.view_order)
            .collect::<Vec<_>>(),
        vec![-2, -2, 7, 7, 7, 7]
    );
    runtime.drive(Duration::ZERO).unwrap();

    let world = runtime.world();
    assert!(world.resource::<ExtractedViews>().is_empty());
    assert!(world.resource::<QueuedSpriteItems>().is_empty());
    let stats = world.resource::<SpriteRenderStats>();
    assert_eq!(stats.unprepared_textures, 2);
    assert_eq!(stats.invalid_texture_regions, 1);
    runtime.finish().unwrap();
}

fn clip_view() -> ExtractedView {
    let viewport = ViewportRect::new(0, 0, 100, 100).unwrap();
    ExtractedView {
        viewport,
        mapping: ViewMapping2d::orthographic(Mat3::IDENTITY, 2.0, viewport)
            .unwrap()
            .into(),
        ..test_view()
    }
}
