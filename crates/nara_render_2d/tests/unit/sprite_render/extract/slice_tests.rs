use super::*;

#[test]
fn nine_slice_uvs_follow_the_extent_of_the_bound_texture() {
    let slice = SliceUv {
        uv: TextureUvRect::FULL.flipped(true, false),
        size: Vec2::splat(64.0),
        borders: NineSlice {
            left: 4.0,
            right: 8.0,
            top: 4.0,
            bottom: 4.0,
        },
        column: 0,
        row: 0,
    };
    let original = slice.region(ImageExtent::new(32, 16));
    let replacement = slice.region(ImageExtent::new(64, 32));
    assert_eq!(
        original,
        TextureUvRect::new(Vec2::new(1.0, 0.0), Vec2::new(-0.25, 0.25))
    );
    assert_eq!(
        replacement,
        TextureUvRect::new(Vec2::new(1.0, 0.0), Vec2::new(-0.125, 0.125))
    );
    let mut instance =
        super::super::SpriteInstance::axis_aligned(Vec2::ZERO, Vec2::ONE, nara_core::Color::WHITE);
    instance.uv = replacement;
    instance.slice_uv = Some(slice);
    instance.retarget_slice_uv(ImageExtent::new(32, 16));
    assert_eq!(instance.uv, original);
}
