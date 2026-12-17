use std::{env, error::Error, path::PathBuf};

use nara_shader_build::build::{MultiRootResolver, dependency_shaders_dir, write_builtins_dedup};

#[path = "build_shaders/material_3d.rs"]
mod material_3d;

fn main() -> Result<(), Box<dyn Error>> {
    let shaders =
        PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").ok_or("missing manifest directory")?)
            .join("shaders");
    println!("cargo:shaders_dir={}", shaders.display());
    println!("cargo:rerun-if-changed=build_shaders");
    let core = dependency_shaders_dir("DEP_NARA_RENDER_CORE_SHADERS_SHADERS_DIR")?;
    let resolver = MultiRootResolver::new([shaders.clone(), core]);
    write_builtins_dedup(
        &resolver,
        material_3d::SHADERS
            .iter()
            .chain(material_3d::LIT_VIEW_VARIANTS.iter().flatten()),
    )?;
    Ok(())
}
