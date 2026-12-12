//! Writes the real Baozi import fixtures and a parser-free export target.

use std::{error::Error, fs, path::PathBuf};

#[path = "../tests/fixtures/baozi/mod.rs"]
pub mod fixture;
#[path = "support/pbr_fixture_manifest.rs"]
mod pbr_fixture_manifest;

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args_os().skip(1);
    let project = PathBuf::from(args.next().ok_or("expected a new fixture directory")?);
    if args.next().is_some() {
        return Err("usage: write_baozi_fixture <new directory>".into());
    }
    fs::create_dir(&project)?;
    fixture::write_project(&project)?;
    pbr_fixture_manifest::write(&project, &["scene-cooked"])?;
    for (path, id) in fixture::MODELS {
        println!("{id} {path}");
    }
    Ok(())
}
