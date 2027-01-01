#![forbid(unsafe_code)]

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

#[cfg(test)]
mod tests {
    // This source-only crate has no compiler dependencies. The consuming renderers
    // lower and validate these modules during their builds.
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
}
