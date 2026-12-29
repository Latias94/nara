use std::{env, error::Error, path::PathBuf};

use nara_shader_build::build::{
    BuiltinCapabilities, BuiltinShader, MultiRootResolver, dependency_shaders_dir,
    write_builtins_dedup,
};

fn main() -> Result<(), Box<dyn Error>> {
    let shaders =
        PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").ok_or("missing manifest directory")?)
            .join("shaders");
    let core = dependency_shaders_dir("DEP_NARA_RENDER_SHADERS_SHADERS_DIR")?;
    let pbr = dependency_shaders_dir("DEP_NARA_PBR_SHADER_SHADERS_SHADERS_DIR")?;
    let resolver = MultiRootResolver::new([shaders, pbr, core]);
    write_builtins_dedup(
        &resolver,
        &[
            BuiltinShader::stock("CAMERA_POST", "post::camera_post"),
            BuiltinShader {
                capabilities: BuiltinCapabilities::RayQuery,
                ..BuiltinShader::stock("SSR_RT", "post::ssr_rt")
            },
            BuiltinShader::stock("SSR", "post::ssr"),
            BuiltinShader::stock("STYLIZED", "post::stylized"),
        ],
    )?;
    Ok(())
}
