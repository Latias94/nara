use std::error::Error;

use nara_shader_build::build::{
    BuiltinShader, MultiRootResolver, dependency_shaders_dir, write_builtins,
};

const SHADERS: &[BuiltinShader] = &[
    BuiltinShader::stock("POST_EFFECTS", "post::effects"),
    BuiltinShader::stock("FUSED_COMPOSITE", "post::fused"),
];

fn main() -> Result<(), Box<dyn Error>> {
    let shaders = dependency_shaders_dir("DEP_NARA_RENDER_SHADERS_SHADERS_DIR")?;
    let resolver = MultiRootResolver::new([shaders]);
    write_builtins(&resolver, SHADERS)?;
    Ok(())
}
