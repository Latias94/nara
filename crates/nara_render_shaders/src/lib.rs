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
