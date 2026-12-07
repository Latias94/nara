use crate::mesh2d::{Mesh2d, Mesh2dAsset, Mesh2dPlugin};
use crate::sprite::Sprite;
use nara_app::RuntimeInstance;
use nara_asset::AssetPlugin;
use nara_render_core::image::ImagePlugin;
use nara_scene::spatial::Transform2d;

use super::*;

#[test]
#[ignore = "requires a native WGPU adapter"]
fn native_mesh_uses_sprite_painter_order_texture_and_revision_cache() {
    let mut harness = NativeSceneTest::new();
    let mut app = visual::sprite_scene(&harness, Color::BLACK);
    app.add_plugins((AssetPlugin, ImagePlugin, Mesh2dPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    let size = Vec2::new(8.0, 4.0);
    let geometry = nara_asset::allocate_anonymous_handle().unwrap();
    let texture = nara_asset::allocate_anonymous_handle().unwrap();
    let red = Color::rgb(1.0, 0.0, 0.0);
    world.spawn((
        Sprite::from_color(size, red),
        Transform2d::IDENTITY.with_z(-1.0),
    ));
    world.spawn((
        Sprite::from_color(size * Vec2::new(0.5, 1.0), red),
        Transform2d::from_xy(2.0, 0.0).with_z(1.0),
    ));
    world.resource_mut::<Assets<Mesh2dAsset>>().insert(
        geometry,
        Mesh2dAsset::quad(size, [0.0, 1.0, 0.0, 0.5]).unwrap(),
    );
    let mut images = Assets::default();
    let mut states = AssetStates::default();
    publish_pixel(
        &mut images,
        &mut states,
        texture,
        ImageColorSpace::Linear,
        [0, 255, 255, 255],
    );
    world.insert_resource(images);
    world.insert_resource(states);
    world.spawn((
        Mesh2d {
            texture: Some(texture),
            tint: Color::rgba(1.0, 0.5, 1.0, 1.0),
            ..Mesh2d::new(geometry)
        },
        Transform2d::IDENTITY,
    ));

    let mut runtime = RuntimeInstance::start(app).unwrap();
    runtime.drive(Duration::ZERO).unwrap();
    let capture = |harness: &mut NativeSceneTest, runtime: &RuntimeInstance| {
        let world = runtime.world();
        harness.capture(world, world.resource::<ExtractedViews>())
    };
    let frame = capture(&mut harness, &runtime);
    assert_eq!(frame.sprite_batches().next().unwrap().instances.len(), 2);
    let (pixels, _) = harness.draw_pixels(&frame);
    if let Some(path) = std::env::var_os("NARA_MESH2D_READBACK") {
        std::fs::write(path, bytemuck::bytes_of(&pixels)).unwrap();
    }
    for row in pixels {
        for [r, g, b, a] in row[..4].iter().copied() {
            assert!(r.abs_diff(128) <= 1 && g.abs_diff(64) <= 1);
            assert_eq!([b, a], [0, 255]);
        }
        assert_eq!(row[4..], [RED; 4]);
    }
    let (_, warm) = harness.draw(&frame);
    assert_no_native_creates(warm);

    runtime
        .apply_command(move |world: &mut World| {
            world.resource_mut::<Assets<Mesh2dAsset>>().insert(
                geometry,
                Mesh2dAsset::quad(size, [0.0, 0.0, 1.0, 1.0]).unwrap(),
            );
        })
        .unwrap();
    runtime.drive(Duration::ZERO).unwrap();
    let frame = capture(&mut harness, &runtime);
    let (pixels, revised) = harness.draw(&frame);
    assert_eq!(pixels, [[BLUE; 4], [RED; 4]]);
    assert_eq!(revised.created_buffer_calls, 2);
    let (_, warm) = harness.draw(&frame);
    assert_no_native_creates(warm);
    runtime.finish().unwrap();
}
