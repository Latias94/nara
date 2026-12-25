#![forbid(unsafe_code)]

use nara_shader_build::build::{BuiltinShader, MultiRootResolver, write_builtins};
use std::error::Error;

fn main() -> Result<(), Box<dyn Error>> {
    let resolver = MultiRootResolver::new([std::path::PathBuf::from("shaders")]);
    let shader = BuiltinShader::stock("ENTITY_ID", "entity_id");
    let mut shaders = vec![shader];
    if cfg!(feature = "shot") {
        shaders.push(BuiltinShader::stock("SHOT_ENTITY_ID", "shot_entity_id"));
        shaders.push(BuiltinShader::stock("SHOT_READBACK", "shot_readback"));
    }
    write_builtins(&resolver, &shaders)?;
    Ok(())
}
