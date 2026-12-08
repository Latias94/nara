use std::{env, error::Error, path::PathBuf};

use nara_shader_build::build::{BuiltinShader, MultiRootResolver, write_builtins};

const SHADERS: &[BuiltinShader] = &[
    BuiltinShader::stock("EDITOR_GIZMO", "gizmo::editor_gizmo"),
    BuiltinShader::stock("EDITOR_GIZMO_3D", "gizmo::editor_gizmo_3d"),
];

fn main() -> Result<(), Box<dyn Error>> {
    let shaders =
        PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").ok_or("missing manifest directory")?)
            .join("shaders");
    let resolver = MultiRootResolver::new([shaders]);
    write_builtins(&resolver, SHADERS.iter())?;
    Ok(())
}
