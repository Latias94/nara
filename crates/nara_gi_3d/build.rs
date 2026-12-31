use std::{env, error::Error, path::PathBuf};

use nara_shader_build::build::{
    BuiltinCapabilities, BuiltinShader, MultiRootResolver, write_builtins_dedup,
};

fn main() -> Result<(), Box<dyn Error>> {
    let shaders = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").ok_or("missing manifest dir")?)
        .join("shaders");
    let mut builtins = vec![
        BuiltinShader::stock("SSCS", "gi::sscs"),
        BuiltinShader::stock("DDGI_UPDATE", "gi::ddgi_update"),
        BuiltinShader::stock("DDGI_RESOLVE", "gi::ddgi_resolve"),
    ];
    if env::var("CARGO_CFG_TARGET_FAMILY")? != "wasm" {
        builtins.extend([
            BuiltinShader {
                capabilities: BuiltinCapabilities::RayQuery,
                ..BuiltinShader::stock("SSCS_RT", "gi::sscs_rt")
            },
            BuiltinShader {
                capabilities: BuiltinCapabilities::RayQuery,
                ..BuiltinShader::stock("DDGI_UPDATE_RT", "gi::ddgi_update_rt")
            },
        ]);
    }
    write_builtins_dedup(&MultiRootResolver::new([shaders]), &builtins)?;
    Ok(())
}
