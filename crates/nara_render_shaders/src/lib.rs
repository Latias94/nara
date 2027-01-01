//! Shared stock WESL shader sources and public helper catalog for Nara.

/// Public `nara::` helper modules exposed to project WESL shaders.
#[cfg(feature = "shader-wesl")]
pub const PUBLIC_HELPERS: &[(&str, &str)] = &[
    (
        "nara::core::color",
        include_str!("../shaders/core/color.wesl"),
    ),
    (
        "nara::core::math",
        include_str!("../shaders/core/math.wesl"),
    ),
    (
        "nara::core::global_shader_params",
        include_str!("../shaders/core/global_shader_params.wesl"),
    ),
    ("nara::post", include_str!("../shaders/post.wesl")),
    (
        "nara::post::fullscreen",
        include_str!("../shaders/post/fullscreen.wesl"),
    ),
];

#[test]
fn post_view_z_bounds_reverse_z_and_preserves_finite_projections() {
    const BOUND: f32 = 3.402823e38;
    // CPU reference for the projection parameters in post.wesl.
    fn view_z([x, y, z, w]: [f32; 4], depth: f32) -> f32 {
        let denominator = depth * z - x;
        let numerator = y - depth * w;
        if denominator == 0. || !denominator.is_finite() || !numerator.is_finite() {
            return -BOUND;
        }
        if denominator.abs() <= 1. && numerator.abs() >= denominator.abs() * BOUND {
            return if numerator.is_sign_negative() != denominator.is_sign_negative() {
                -BOUND
            } else {
                BOUND
            };
        }
        numerator / denominator
    }
    let reverse = [0., 1., -1., 0.];
    for depth in [0., f32::from_bits(1), f32::NAN, f32::INFINITY] {
        assert_eq!(view_z(reverse, depth), -BOUND);
    }
    assert_eq!(view_z([0., 8., -1., 0.], f32::MIN_POSITIVE), -BOUND);
    assert_eq!(view_z(reverse, -f32::from_bits(1)), BOUND);
    assert_eq!(view_z(reverse, 0.25), -4.);
    assert_eq!(view_z([0.25, 1., -1., 0.], 0.25), -2.);
    assert_eq!(view_z([0.5, 1., 0., 1.], 0.25), -1.5);
    assert_eq!(view_z([f32::INFINITY, 1., 0., 1.], 0.25), -BOUND);
}
