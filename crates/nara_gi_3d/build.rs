use std::{env, error::Error, path::PathBuf};

use nara_shader_build::build::{BuiltinShader, MultiRootResolver, write_builtins};

fn main() -> Result<(), Box<dyn Error>> {
    let shaders = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").ok_or("missing manifest dir")?)
        .join("shaders");
    write_builtins(
        &MultiRootResolver::new([shaders]),
        &[
            BuiltinShader::stock("SSCS", "gi::sscs"),
            BuiltinShader::stock("DDGI_UPDATE", "gi::ddgi_update"),
            BuiltinShader::stock("DDGI_RESOLVE", "gi::ddgi_resolve"),
        ],
    )?;
    Ok(())
}
