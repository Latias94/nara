#![forbid(unsafe_code)]

use nara_shader_build::build::{BuiltinShader, MultiRootResolver, write_builtins};
use std::error::Error;

fn main() -> Result<(), Box<dyn Error>> {
    let resolver = MultiRootResolver::new([std::path::PathBuf::from("shaders")]);
    let shader = BuiltinShader::stock("ENTITY_ID", "entity_id");
    write_builtins(&resolver, [&shader])?;
    Ok(())
}
