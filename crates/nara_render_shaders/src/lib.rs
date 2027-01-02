#![forbid(unsafe_code)]

//! Shared stock WESL shader sources and public helper catalog for Nara.

/// Public `nara::` helper modules exposed to project WESL shaders.
#[cfg(feature = "shader-wesl")]
pub const PUBLIC_HELPERS: &[(&str, &str)] = &[
    (
        "nara::core::region",
        include_str!("../shaders/core/region.wesl"),
    ),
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

#[cfg(test)]
mod tests {
    // This source-only crate has no compiler dependencies. The consuming renderers
    // lower and validate these modules during their builds.
    #[test]
    fn vignette_rounds_to_the_attachment_before_fade() {
        for source in [
            include_str!("../shaders/post/fused.wesl"),
            include_str!("../shaders/post/composite.wesl"),
        ] {
            let vignette = source
                .lines()
                .find(|line| line.contains("* vignette_multiplier("))
                .unwrap();
            assert!(vignette.contains("raster_precision("));
            let tail = source.split_once(vignette).unwrap().1;
            assert!(tail.contains("fade"));
        }
    }

    #[test]
    fn outline_uses_only_sanitized_mask_channels() {
        let outline = include_str!("../shaders/post/outline.wesl");
        let (_, after) = outline
            .split_once("let safe = sanitize_post_color(texel, 0.0);")
            .unwrap();
        assert!(!after.contains("texel"));
        assert!(after.contains("select(saturate(safe.r), safe.a, colored)"));
        assert!(after.contains("nearest_color = safe;"));
    }

    #[test]
    fn downsampling_normalizes_sanitized_taps_by_their_weights() {
        let mip = include_str!("../shaders/post/scene_color_mips.wesl");
        assert!(mip.contains("sanitize_post_color(textureLoad("));
        assert!(mip.contains("weight_sum += weight;"));
        assert!(mip.contains("sum / max(weight_sum, 1e-6)"));
    }

    #[test]
    fn reverse_z_resolve_visits_the_actual_sample_count() {
        let msaa = include_str!("../shaders/core/msaa.wesl");
        assert!(msaa.contains("sample < textureNumSamples(multisampled_depth)"));
        assert!(msaa.contains("max(closest, textureLoad(multisampled_depth, texel, i32(sample)))"));
    }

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
}
