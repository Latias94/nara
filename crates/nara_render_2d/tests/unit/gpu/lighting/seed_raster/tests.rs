use super::*;

#[test]
fn scanline_parity_preserves_concave_interiors_and_subpixel_edges() {
    let concave = [
        [1.0, 1.0],
        [6.0, 1.0],
        [6.0, 3.0],
        [3.0, 3.0],
        [3.0, 6.0],
        [1.0, 6.0],
    ]
    .map(Vec2::from_array);
    let narrow = [[4.2, 4.3], [4.3, 4.3], [4.3, 5.7], [4.2, 5.7]].map(Vec2::from_array);
    let contours = ContourArena::from_contours(&[&concave, &narrow]);
    let mut scratch = SeedRasterScratch::default();
    let seeds = scratch.rasterize([8, 8], [0.0, 0.0, 1.0, 1.0], &contours);
    assert_eq!(seeds[2 * 8 + 4][3], 1.0);
    assert_eq!(seeds[4 * 8 + 2][3], 1.0);
    assert_eq!(seeds[4 * 8 + 4], [4.3, 4.5, 1.0, 0.0]);
    assert_eq!(seeds[6 * 8 + 6], [0.0; 4]);
}

#[test]
fn scratch_is_bit_exact_across_clipping_empty_frames_and_stride_changes() {
    let mut scratch = SeedRasterScratch::default();
    let first = [Vec2::splat(-1.0), Vec2::new(32., 1.), Vec2::new(3., 8.)];
    let second = [Vec2::ZERO, Vec2::X, Vec2::Y];
    let contours: [&[Vec2]; 2] = [&first, &second];
    for (extent, n) in [
        ([17, 16], 2),
        ([7, 9], 1),
        ([24, 6], 2),
        ([24, 6], 0),
        ([17, 16], 2),
    ] {
        let arena = ContourArena::from_contours(&contours[..n]);
        let field = [-0.25, 0., 0.5, 1.];
        let mut fresh = SeedRasterScratch::default();
        let expected = fresh.rasterize(extent, field, &arena);
        let actual = scratch.rasterize(extent, field, &arena);
        assert_eq!(
            bytemuck::cast_slice::<_, u8>(actual),
            bytemuck::cast_slice::<_, u8>(expected)
        );
    }
}
