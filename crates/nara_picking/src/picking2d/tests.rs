use super::{Pick2dPolicy, Pickable2d, pick_2d_with_policy};
use nara_asset::TextureRef;
use nara_asset::image::{ImageAsset, ImageFormat};
use nara_asset::image::{ImageColorSpace, ImageExtent, f32_to_f16};
use nara_core::Vec2;
use nara_ecs::World;
use nara_render_2d::sprite::Sprite;
use nara_render_data::RenderLayers;
use nara_scene::spatial::GlobalTransform;

#[test]
fn strict_2d_picking_honors_rgba16f_alpha_channel() {
    let mut pixels = Vec::with_capacity(2 * 8);
    for px in [[10.0_f32, 2.0, 1.0, 0.0], [10.0, 2.0, 1.0, 1.0]] {
        for lane in px {
            pixels.extend_from_slice(&f32_to_f16(lane).to_le_bytes());
        }
    }
    let image = ImageAsset::new(
        ImageExtent::new(2, 1),
        ImageFormat::Rgba16Float,
        ImageColorSpace::Linear,
        pixels,
    )
    .unwrap();
    let sprite = Sprite::from_image(TextureRef::inline(image), Vec2::new(20.0, 10.0));
    let mut world = World::new();
    let entity = world
        .spawn((sprite, GlobalTransform::IDENTITY, Pickable2d))
        .id();
    assert_eq!(
        pick_2d_with_policy(
            &world,
            Vec2::new(-5.0, 0.0),
            RenderLayers::DEFAULT,
            Pick2dPolicy::strict()
        ),
        None
    );
    assert_eq!(
        pick_2d_with_policy(
            &world,
            Vec2::new(5.0, 0.0),
            RenderLayers::DEFAULT,
            Pick2dPolicy::strict()
        ),
        Some(entity)
    );
}
