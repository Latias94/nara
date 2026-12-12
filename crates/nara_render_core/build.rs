use std::{env, error::Error, path::PathBuf};

use nara_shader_build::build::{
    BuiltinShader, MultiRootResolver, write_builtins, write_public_helpers,
};

#[cfg(feature = "material-3d")]
#[path = "build_shaders/material_3d.rs"]
mod material_3d;

const SHADERS: &[BuiltinShader] = &[
    BuiltinShader::stock("CANVAS", "post::canvas"),
    BuiltinShader::stock("POST_PROCESS", "post::composite"),
    BuiltinShader::stock("POST_EFFECTS", "post::effects"),
    BuiltinShader::stock("DEBUG_LINES", "core::debug_lines"),
    BuiltinShader::stock("MSAA_DEPTH", "core::msaa"),
    BuiltinShader::stock("SCENE_COLOR_MIPS", "post::scene_color_mips"),
];

fn main() -> Result<(), Box<dyn Error>> {
    let shaders =
        PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").ok_or("missing manifest directory")?)
            .join("shaders");
    println!("cargo:shaders_dir={}", shaders.display());
    println!("cargo:rerun-if-changed=build_shaders");
    let resolver = MultiRootResolver::new([shaders.clone()]);
    let stock = SHADERS.iter();
    #[cfg(feature = "material-3d")]
    let stock = stock.chain(material_3d::SHADERS);
    #[cfg(all(feature = "wgpu", feature = "scene-3d"))]
    let camera_post = BuiltinShader::stock("CAMERA_POST", "post::camera_post");
    #[cfg(all(feature = "wgpu", feature = "scene-3d"))]
    let stock = stock.chain([&camera_post]);
    let out = write_builtins(&resolver, stock)?;
    if cfg!(feature = "shader-wesl") {
        write_public_helpers(
            &shaders,
            &out,
            &[
                "core::color",
                "core::math",
                "pbr::brdf",
                "post",
                "post::fullscreen",
            ],
        )?;
    }
    Ok(())
}
