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
    .map(Vec2::from_array)
    .to_vec();
    let narrow = [[4.2, 4.3], [4.3, 4.3], [4.3, 5.7], [4.2, 5.7]]
        .map(Vec2::from_array)
        .to_vec();
    let seeds = rasterize([8, 8], [0.0, 0.0, 1.0, 1.0], &[concave, narrow]);
    assert_eq!(seeds[2 * 8 + 4][3], 1.0);
    assert_eq!(seeds[4 * 8 + 2][3], 1.0);
    assert_eq!(seeds[4 * 8 + 4], [4.3, 4.5, 1.0, 0.0]);
    assert_eq!(seeds[6 * 8 + 6], [0.0; 4]);
}
