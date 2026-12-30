use std::{env, error::Error, fs, path::PathBuf};

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo::rerun-if-changed=src/panels.fret");
    let image = nara_ui::compile_fretb(include_str!("src/panels.fret"))?;
    fs::write(
        PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("panels.fretb"),
        image,
    )?;
    Ok(())
}
