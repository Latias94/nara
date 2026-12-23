use std::{ffi::OsStr, fs, io, path::Path};

#[test]
fn scene_defines_scene_asset_and_only_reexports_spatial_plugin() -> io::Result<()> {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut directories = vec![source.clone()];
    let mut assets = Vec::new();
    let mut plugins = Vec::new();
    while let Some(directory) = directories.pop() {
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let path = entry.path();
            let kind = entry.file_type()?;
            if kind.is_dir() {
                directories.push(path);
            } else if kind.is_file() && path.extension() == Some(OsStr::new("rs")) {
                for line in fs::read_to_string(&path)?.lines() {
                    let Some(declaration) = line.trim_start().strip_prefix("pub struct ") else {
                        continue;
                    };
                    let name = declaration
                        .split(|c: char| !c.is_alphanumeric() && c != '_')
                        .next();
                    match name {
                        Some("SceneAsset") => assets.push(path.clone()),
                        Some("SpatialPlugin") => plugins.push(path.clone()),
                        _ => {}
                    }
                }
            }
        }
    }
    assert_eq!(assets, [source.join("runtime.rs")]);
    assert!(plugins.is_empty(), "duplicate SpatialPlugin in {plugins:?}");
    Ok(())
}

#[test]
fn spatial_and_identity_reexports_use_the_same_types() {
    let _: nara_scene_data::spatial::SpatialPlugin = nara_scene::spatial::SpatialPlugin;
    let _: nara_scene_data::Name = nara_scene::Name::new("Scene");
    let _: nara_scene_data::SpatialDiscontinuity = nara_scene::SpatialDiscontinuity::default();
}
