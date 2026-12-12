use std::{ffi::OsStr, fs, io, path::Path};

#[test]
fn scene_asset_and_spatial_plugin_each_have_one_definition() -> io::Result<()> {
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut directories = vec![workspace.join("crates"), workspace.join("src")];
    let mut assets = Vec::new();
    let mut plugins = Vec::new();
    while let Some(directory) = directories.pop() {
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                if entry.file_name() != "target" {
                    directories.push(path);
                }
            } else if path.extension() == Some(OsStr::new("rs")) {
                for line in fs::read_to_string(&path)?.lines() {
                    let Some(declaration) = line.trim_start().strip_prefix("pub struct ") else {
                        continue;
                    };
                    let name = declaration
                        .split(|c: char| !c.is_alphanumeric() && c != '_')
                        .next();
                    match name {
                        Some("SceneAsset") => assets.push(path.clone()),
                        Some("Spatial3dPlugin") => plugins.push(path.clone()),
                        _ => {}
                    }
                }
            }
        }
    }
    assert_eq!(assets, [workspace.join("crates/nara_scene/src/runtime.rs")]);
    assert_eq!(
        plugins,
        [workspace.join("crates/nara_scene_data/src/spatial/plugin.rs")]
    );
    Ok(())
}

#[test]
fn spatial_and_identity_reexports_use_the_same_types() {
    let _: nara_scene_data::spatial::Spatial3dPlugin = nara_scene::spatial::Spatial3dPlugin;
    let _: nara_scene_data::Name = nara_scene::Name::new("Scene");
    let _: nara_scene_data::SpatialDiscontinuity = nara_scene::SpatialDiscontinuity::default();
}
