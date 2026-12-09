use super::*;

#[test]
fn rotated_rounded_mask_keeps_its_pixel_size_when_the_f32_determinant_overflows() {
    let viewport =
        ViewportRect::from_extent(nara_render_core::Extent2d::new(32, 32).unwrap()).unwrap();
    let mut scissor = viewport.into();
    let center = Vec2::splat(16.5);
    let transform = Affine2::from_scale_angle_translation(
        Vec2::new(1e22, -1e21),
        std::f32::consts::FRAC_PI_4,
        center,
    );
    assert!(!transform.matrix2.determinant().is_finite());
    let clip = ClipMask2d {
        size: Vec2::new(16e-22, 16e-21),
        corner_radius: 4e-22,
        inverted: false,
    };
    let mask = Mask::clip(transform, clip, &mut scissor).unwrap();
    assert!(mask.uses_stencil());
    assert!(mask.contains(center));
    assert!(mask.contains(center + Vec2::new(5.0, 0.0)));
    assert!(!mask.contains(center + Vec2::new(12.0, 0.0)));
    let inverted = Mask::clip(
        transform,
        ClipMask2d {
            inverted: true,
            ..clip
        },
        &mut scissor,
    )
    .unwrap();
    assert!(!inverted.contains(center));
    assert!(inverted.contains(center + Vec2::new(12.0, 0.0)));
}
