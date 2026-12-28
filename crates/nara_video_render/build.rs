#![forbid(unsafe_code)]
use nara_shader_build::build::{BuiltinShader, MultiRootResolver, write_builtins};
fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=shaders");
    let resolver = MultiRootResolver::new([std::env::current_dir()?.join("shaders")]);
    write_builtins(
        &resolver,
        &[
            BuiltinShader::stock("VIDEO", "video::convert"),
            BuiltinShader::stock("PRESENT", "video::present"),
        ],
    )?;
    Ok(())
}
