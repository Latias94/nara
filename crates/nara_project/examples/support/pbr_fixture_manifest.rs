use std::{error::Error, fs, path::Path};

pub(super) fn write(project: &Path, features: &[&str]) -> Result<(), Box<dyn Error>> {
    let engine = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .ok_or("expected nara_project inside the Nara repository")?;
    let example = serde_json::to_string(&engine.join("examples/pbr_demo.rs"))?;
    let nara = serde_json::to_string(engine)?;
    fs::write(
        project.join("Cargo.toml"),
        format!(
            r#"
[package]
name = "pbr-demo"
version = "0.1.0"
edition = "2024"
default-run = "pbr-demo"
publish = false

[features]
render-2d = ["nara/render-2d"]
scene-cooked = ["nara/scene-cooked"]
debug-draw = ["nara/debug-draw"]
gpu-timestamps = ["nara/gpu-timestamps"]

[dependencies]
nara = {{ path = {nara}, default-features = false, features = ["render-3d", "desktop-winit"] }}

[[bin]]
name = "pbr-demo"
path = {example}
required-features = {features:?}
"#
        ),
    )?;
    fs::copy(engine.join("Cargo.lock"), project.join("Cargo.lock"))?;
    Ok(())
}
