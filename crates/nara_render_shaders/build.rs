use std::{env, error::Error, path::PathBuf};

fn main() -> Result<(), Box<dyn Error>> {
    let shaders =
        PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").ok_or("missing manifest directory")?)
            .join("shaders");
    println!("cargo:shaders_dir={}", shaders.display());
    println!("cargo:rerun-if-changed=build.rs");
    Ok(())
}
