use std::error::Error;

use nara_shader_build::build::{
    BuiltinShader, MultiRootResolver, dependency_shaders_dir, write_builtins, write_public_helpers,
};

const SHADERS: &[BuiltinShader] = &[
    BuiltinShader::stock("PRESENT_SRGB", "present"),
    BuiltinShader::stock("CANVAS", "post::canvas"),
    BuiltinShader::stock("OVERLAY_COVERAGE", "core::overlay_coverage"),
    BuiltinShader::stock("FUSED_COMPOSITE", "core::fused_composite"),
    BuiltinShader::stock("BLOOM_HISTORY", "core::bloom_history"),
    BuiltinShader::stock("POST_PROCESS", "post::composite"),
    BuiltinShader::stock("DEBUG_LINES", "core::debug_lines"),
    BuiltinShader::stock("DEPTH_PYRAMID", "core::depth_pyramid"),
    BuiltinShader::stock("MSAA_DEPTH", "core::msaa"),
    BuiltinShader::stock("SCENE_COLOR_MIPS", "post::scene_color_mips"),
];

fn main() -> Result<(), Box<dyn Error>> {
    let shaders = dependency_shaders_dir("DEP_NARA_RENDER_SHADERS_SHADERS_DIR")?;
    let resolver = MultiRootResolver::default()
        .mount_namespaces("shaders", &["present"])
        .mount_namespaces(shaders.clone(), &["core", "post"]);
    let out = write_builtins(&resolver, SHADERS)?;
    if cfg!(feature = "shader-wesl") {
        // Keep build-time isolation validation for the helpers embedded by nara_render_shaders.
        write_public_helpers(
            &resolver,
            &shaders,
            &out,
            &[
                "core::color",
                "core::math",
                "core::region",
                "core::global_shader_params",
                "post",
                "post::fullscreen",
            ],
        )?;
    }
    Ok(())
}
