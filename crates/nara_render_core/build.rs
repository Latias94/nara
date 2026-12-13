use std::{env, error::Error, path::PathBuf};

use nara_shader_build::build::{
    BuiltinShader, MultiRootResolver, write_builtins, write_public_helpers,
};

const SHADERS: &[BuiltinShader] = &[
    BuiltinShader::stock("CANVAS", "post::canvas"),
    BuiltinShader::stock("POST_PROCESS", "post::composite"),
    BuiltinShader::stock("POST_EFFECTS", "post::effects"),
    BuiltinShader::stock("DEBUG_LINES", "core::debug_lines"),
    BuiltinShader::stock("DEPTH_PYRAMID", "core::depth_pyramid"),
    BuiltinShader::stock("MSAA_DEPTH", "core::msaa"),
    BuiltinShader::stock("SCENE_COLOR_MIPS", "post::scene_color_mips"),
];

fn main() -> Result<(), Box<dyn Error>> {
    let shaders =
        PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").ok_or("missing manifest directory")?)
            .join("shaders");
    println!("cargo:shaders_dir={}", shaders.display());
    let resolver = MultiRootResolver::new([shaders.clone()]);
    let out = write_builtins(&resolver, SHADERS)?;
    if cfg!(feature = "shader-wesl") {
        write_public_helpers(
            &shaders,
            &out,
            &[
                "core::color",
                "core::math",
                "core::global_shader_params",
                "post",
                "post::fullscreen",
            ],
        )?;
    }
    Ok(())
}
