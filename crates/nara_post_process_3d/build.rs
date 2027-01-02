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
    let resolver = MultiRootResolver::default()
        .mount_namespaces(shaders, &["post"])
        .mount_namespaces(pbr, &["pbr", "mtoon"])
        .mount_namespaces(core, &["core", "post"]);
    let mut builtins = vec![
        BuiltinShader::stock("RECONSTRUCT", "post::reconstruct"),
        BuiltinShader::stock("CAMERA_POST", "post::camera_post"),
        BuiltinShader::stock("SSR", "post::ssr"),
        BuiltinShader::stock("STYLIZED", "post::stylized"),
        // Water-2A
        BuiltinShader::stock("WATER_LENS", "post::water_lens"),
    ];
    if env::var("CARGO_CFG_TARGET_FAMILY")? != "wasm" {
        builtins.extend([BuiltinShader {
            capabilities: BuiltinCapabilities::RayQuery,
            ..BuiltinShader::stock("SSR_RT", "post::ssr_rt")
        }]);
    }
    write_builtins_dedup(&resolver, &builtins)?;
    Ok(())
}
