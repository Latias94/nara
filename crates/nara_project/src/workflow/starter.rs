use std::{
    fs::{self, File},
    io::{self, Write},
    path::{self, Path, PathBuf},
};

use nara_core::{identity::try_uuid_v7, vfs::VfsPath};
use thiserror::Error;

use super::{GAME_BINARY, SCHEMA_BINARY};

pub const DESKTOP_FEATURE: &str = "desktop";

const STARTER_IMAGE: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0b, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xf8, 0x0f, 0x04, 0x00,
    0x09, 0xfb, 0x03, 0xfd, 0xfb, 0x5e, 0x6b, 0x2b, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44,
    0xae, 0x42, 0x60, 0x82,
];

const STARTER_GITIGNORE: &str = "/target/\n/.nara/\n/dist/\n";

const STARTER_GITATTRIBUTES: &str = "\
# Normalize text source, scene, shader, and metadata files to LF across platforms.\n\
*.rs text eol=lf\n\
*.toml text eol=lf\n\
*.ron text eol=lf\n\
*.meta text eol=lf\n\
*.wesl text eol=lf\n\
*.wgsl text eol=lf\n\
*.fret text eol=lf\n\
*.json text eol=lf\n\
*.md text eol=lf\n\
\n\
# Optional Git LFS rules for large binary authoring assets (uncomment after `git lfs install`):\n\
# *.glb filter=lfs diff=lfs merge=lfs -text\n\
# *.vrm filter=lfs diff=lfs merge=lfs -text\n\
# *.png filter=lfs diff=lfs merge=lfs -text\n\
# *.ktx2 filter=lfs diff=lfs merge=lfs -text\n\
# *.opus filter=lfs diff=lfs merge=lfs -text\n\
# *.wav filter=lfs diff=lfs merge=lfs -text\n\
# *.ttf filter=lfs diff=lfs merge=lfs -text\n";

/// The game and authored assets to scaffold.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StarterTemplate {
    #[default]
    TwoD,
    ThreeD,
}

#[derive(Debug, Error)]
pub enum StarterError {
    #[error("invalid starter package name {0:?}")]
    InvalidPackage(String),
    #[error("could not read the local Nara checkout: {0}")]
    CheckoutIo(#[source] io::Error),
    #[error("could not parse the local Nara checkout manifest: {0}")]
    CheckoutManifest(#[from] toml::de::Error),
    #[error("the local checkout manifest must declare the nara package")]
    WrongCheckout,
    #[error("missing string {0} in the Nara checkout manifest")]
    MissingCheckoutField(&'static str),
    #[error("the local Nara dependency path is not valid UTF-8: {}", .0.display())]
    NonUtf8Checkout(PathBuf),
    #[error("could not generate a starter identity: {0}")]
    Identity(#[source] io::Error),
    #[error("could not create the project at {}: {source}", .destination.display())]
    Create {
        destination: PathBuf,
        #[source]
        source: io::Error,
    },
}

/// Creates a code-first 2D project in a new directory using a local Nara checkout.
///
/// See [`create_project_with_template`] for the project creation requirements.
pub fn create_project(
    destination: &Path,
    package: &str,
    nara_checkout: &Path,
) -> Result<(), StarterError> {
    create_project_with_template(destination, package, nara_checkout, StarterTemplate::TwoD)
}

/// Creates a code-first project from the selected starter using a local Nara checkout.
///
/// `package` starts with an ASCII letter and uses ASCII letters, digits, `-`, or `_`.
/// `nara` and the `nara_` prefix are reserved for the engine. `destination` must have an
/// existing parent and must not exist. The generated workspace uses relative dependency paths
/// when the checkout shares a directory ancestor and applies the checkout's Winit patch.
/// This operation writes source files without running Cargo.
pub fn create_project_with_template(
    destination: &Path,
    package: &str,
    nara_checkout: &Path,
    template: StarterTemplate,
) -> Result<(), StarterError> {
    validate_package(package)?;
    let cargo = cargo_manifest(destination, package, nara_checkout, template)?;
    match template {
        StarterTemplate::TwoD => write_2d(destination, package, &cargo),
        StarterTemplate::ThreeD => write_3d(destination, package, &cargo),
    }
}

fn write_2d(destination: &Path, package: &str, cargo: &str) -> Result<(), StarterError> {
    let new_id = || try_uuid_v7().map_err(StarterError::Identity);
    let scene_asset = new_id()?;
    let prefab_asset = new_id()?;
    let image_asset = new_id()?;
    let project_manifest = format!(
        include_str!("template/nara.toml.in"),
        name = toml_string(package),
    );
    let scene = format!(
        include_str!("template/assets/main.scene.ron"),
        document = new_id()?,
        entity = new_id()?,
        camera = new_id()?,
        prefab_asset = prefab_asset,
    );
    let prefab = format!(
        include_str!("template/assets/sprite.prefab.ron"),
        document = new_id()?,
        entity = new_id()?,
        image_asset = image_asset,
    );
    let scene_meta = format!(
        include_str!("template/assets/main.scene.ron.meta"),
        id = scene_asset
    );
    let prefab_meta = format!(
        include_str!("template/assets/sprite.prefab.ron.meta"),
        id = prefab_asset
    );
    let image_meta = format!(
        include_str!("template/assets/white.png.meta"),
        id = image_asset
    );
    let files = [
        ("README.md", include_bytes!("template/README.md").as_slice()),
        ("nara.toml", project_manifest.as_bytes()),
        ("assets/main.scene.ron", scene.as_bytes()),
        ("assets/main.scene.ron.meta", scene_meta.as_bytes()),
        ("assets/sprite.prefab.ron", prefab.as_bytes()),
        ("assets/sprite.prefab.ron.meta", prefab_meta.as_bytes()),
        ("assets/white.png", STARTER_IMAGE),
        ("assets/white.png.meta", image_meta.as_bytes()),
        ("src/lib.rs", include_bytes!("template/src/lib.rs")),
        (
            "src/gameplay.rs",
            include_bytes!("template/src/gameplay.rs"),
        ),
        ("src/main.rs", include_bytes!("template/src/main.rs")),
        (
            "src/editor_play.rs",
            include_bytes!("template/src/editor_play.rs"),
        ),
        (
            "src/bin/nara_schema.rs",
            include_bytes!("template/src/bin/nara_schema.rs"),
        ),
    ];

    write_project(destination, cargo, &files)
}

fn write_3d(destination: &Path, package: &str, cargo: &str) -> Result<(), StarterError> {
    let new_id = || try_uuid_v7().map_err(StarterError::Identity);
    let scene_asset = new_id()?;
    let prefab_asset = new_id()?;
    let beacon_model = new_id()?;
    let floor_model = new_id()?;
    let project_manifest = format!(
        include_str!("template_3d/nara.toml.in"),
        name = toml_string(package),
    );
    let scene = format!(
        include_str!("template_3d/assets/main.scene.ron"),
        document = new_id()?,
        prefab_asset = prefab_asset,
        camera = new_id()?,
        skylight = new_id()?,
        ambient = new_id()?,
        floor = new_id()?,
        beacon = new_id()?,
        floor_model = floor_model,
    );
    let prefab = format!(
        include_str!("template_3d/assets/beacon.prefab.ron"),
        document = new_id()?,
        entity = new_id()?,
        beacon_model = beacon_model,
    );
    let scene_meta = format!(
        include_str!("template_3d/assets/main.scene.ron.meta"),
        id = scene_asset,
    );
    let prefab_meta = format!(
        include_str!("template_3d/assets/beacon.prefab.ron.meta"),
        id = prefab_asset,
    );
    let beacon = starter_model("Beacon", "1.0, 1.8, 0.7", "1.0, 0.28, 0.055, 1.0", 0.32);
    let floor = starter_model("Floor", "6.0, 0.3, 6.0", "0.13, 0.20, 0.27, 1.0", 0.8);
    let beacon_meta = format!(
        include_str!("template_3d/assets/cuboid.gltf.meta"),
        id = beacon_model
    );
    let floor_meta = format!(
        include_str!("template_3d/assets/cuboid.gltf.meta"),
        id = floor_model
    );
    let files = [
        (
            "README.md",
            include_bytes!("template_3d/README.md").as_slice(),
        ),
        ("nara.toml", project_manifest.as_bytes()),
        ("assets/main.scene.ron", scene.as_bytes()),
        ("assets/main.scene.ron.meta", scene_meta.as_bytes()),
        ("assets/beacon.prefab.ron", prefab.as_bytes()),
        ("assets/beacon.prefab.ron.meta", prefab_meta.as_bytes()),
        ("assets/beacon.gltf", beacon.as_bytes()),
        ("assets/beacon.gltf.meta", beacon_meta.as_bytes()),
        ("assets/floor.gltf", floor.as_bytes()),
        ("assets/floor.gltf.meta", floor_meta.as_bytes()),
        ("src/lib.rs", include_bytes!("template_3d/src/lib.rs")),
        (
            "src/gameplay.rs",
            include_bytes!("template_3d/src/gameplay.rs"),
        ),
        (
            "src/bin/nara_schema.rs",
            include_bytes!("template_3d/src/bin/nara_schema.rs"),
        ),
        ("src/main.rs", include_bytes!("template_3d/src/main.rs")),
        (
            "src/editor_play.rs",
            include_bytes!("template_3d/src/editor_play.rs"),
        ),
    ];

    write_project(destination, cargo, &files)
}

fn starter_model(name: &str, scale: &str, color: &str, roughness: f32) -> String {
    format!(
        include_str!("template_3d/assets/cuboid.gltf.in"),
        name = name,
        scale = scale,
        color = color,
        roughness = roughness
    )
}

fn validate_package(name: &str) -> Result<(), StarterError> {
    if name.len() > 64
        || !name.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        || name == "nara"
        || name.starts_with("nara_")
        || VfsPath::new(name).is_err()
    {
        return Err(StarterError::InvalidPackage(name.to_owned()));
    }
    Ok(())
}

fn cargo_manifest(
    destination: &Path,
    package: &str,
    checkout: &Path,
    template: StarterTemplate,
) -> Result<String, StarterError> {
    let checkout = path::absolute(checkout).map_err(StarterError::CheckoutIo)?;
    let manifest =
        fs::read_to_string(checkout.join("Cargo.toml")).map_err(StarterError::CheckoutIo)?;
    let manifest: toml::Value = toml::from_str(&manifest)?;
    let field = |name: &'static str| {
        name.split('.')
            .try_fold(&manifest, |value, segment| value.get(segment))
            .and_then(toml::Value::as_str)
            .ok_or(StarterError::MissingCheckoutField(name))
    };
    if field("package.name")? != "nara" {
        return Err(StarterError::WrongCheckout);
    }

    let winit_path =
        nara_core::vfs::join_native_path(&checkout, field("patch.crates-io.winit.path")?);
    fs::metadata(winit_path.join("Cargo.toml")).map_err(StarterError::CheckoutIo)?;
    let canonical_checkout = nara_core::fs::CanonicalPath::resolve_existing(&checkout)
        .map_err(StarterError::CheckoutIo)?;
    let destination = path::absolute(destination).map_err(|source| StarterError::Create {
        destination: destination.to_owned(),
        source,
    })?;
    let portable_path = |target: &Path| {
        let relative = destination.parent().and_then(|parent| {
            let base = nara_core::fs::CanonicalPath::resolve_existing(parent)
                .ok()?
                .join_portable(destination.file_name()?);
            relative_from(&base, target)
        });
        toml_path(relative.as_deref().unwrap_or(target))
    };
    macro_rules! render {
        ($path:literal) => {
            format!(
                include_str!($path),
                package = toml_string(package),
                edition = toml_string(field("package.edition")?),
                rust_version = toml_string(field("package.rust-version")?),
                game_binary = toml_string(GAME_BINARY),
                schema_binary = toml_string(SCHEMA_BINARY),
                desktop_feature = toml_string(DESKTOP_FEATURE),
                checkout = portable_path(&canonical_checkout)?,
                cook_path = portable_path(&canonical_checkout.join("crates").join("nara_cook"))?,
                winit_path = portable_path(
                    &nara_core::fs::CanonicalPath::resolve_existing(&winit_path)
                        .map_err(StarterError::CheckoutIo)?
                )?,
            )
        };
    }
    Ok(match template {
        StarterTemplate::TwoD => render!("template/Cargo.toml.in"),
        StarterTemplate::ThreeD => render!("template_3d/Cargo.toml.in"),
    })
}

fn relative_from(base: &Path, target: &Path) -> Option<PathBuf> {
    use std::path::Component;

    let shared = base
        .components()
        .zip(target.components())
        .take_while(|(base, target)| base == target)
        .count();
    if !base
        .components()
        .take(shared)
        .any(|component| matches!(component, Component::Normal(_)))
    {
        return None;
    }
    let mut path = PathBuf::new();
    for _ in base.components().skip(shared) {
        path.push("..");
    }
    path.extend(target.components().skip(shared));
    Some(path)
}

fn toml_path(path: &Path) -> Result<String, StarterError> {
    let path = nara_core::vfs::strip_verbatim_prefix(path);
    path.to_str()
        .map(|value| toml_string(&value.replace(std::path::MAIN_SEPARATOR, "/")))
        .ok_or_else(|| StarterError::NonUtf8Checkout(path.to_path_buf()))
}

fn toml_string(value: &str) -> String {
    toml::Value::String(value.to_owned()).to_string()
}

fn write_project(
    destination: &Path,
    cargo: &str,
    files: &[(&str, &[u8])],
) -> Result<(), StarterError> {
    let create_error = |source| StarterError::Create {
        destination: destination.to_path_buf(),
        source,
    };
    fs::create_dir(destination).map_err(create_error)?;
    let mut directories = Vec::new();
    let mut written = Vec::new();
    let result = (|| {
        for directory in ["assets", "src", "src/bin"] {
            let path = nara_core::vfs::join_native_path(destination, directory);
            fs::create_dir(&path)?;
            directories.push(path);
        }
        let common = [
            (".gitignore", STARTER_GITIGNORE.as_bytes()),
            (".gitattributes", STARTER_GITATTRIBUTES.as_bytes()),
            ("Cargo.toml", cargo.as_bytes()),
        ];
        for (name, contents) in files.iter().copied().chain(common) {
            let path = nara_core::vfs::join_native_path(destination, name);
            let mut file = File::create_new(&path)?;
            written.push(path);
            if name.ends_with(".meta") {
                let normalized = normalize_lf_bytes(contents);
                file.write_all(&normalized)?;
            } else {
                file.write_all(contents)?;
            }
        }
        Ok(())
    })();
    if result.is_err() {
        for file in written {
            let _ = fs::remove_file(file);
        }
        for directory in directories.into_iter().rev() {
            let _ = fs::remove_dir(directory);
        }
        let _ = fs::remove_dir(destination);
    }
    result.map_err(create_error)
}

fn normalize_lf_bytes(bytes: &[u8]) -> Vec<u8> {
    let mut normalized = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\r' {
            normalized.push(b'\n');
            if bytes.get(index + 1) == Some(&b'\n') {
                index += 2;
            } else {
                index += 1;
            }
        } else {
            normalized.push(bytes[index]);
            index += 1;
        }
    }
    normalized
}

#[cfg(all(test, windows))]
#[test]
fn starter_toml_paths_omit_verbatim_prefix_and_mixed_slashes() {
    assert_eq!(
        toml_path(Path::new(r"\\?\D:\checkout\crates\nara_cook")).unwrap(),
        r#""D:/checkout/crates/nara_cook""#
    );
    assert_eq!(
        toml_path(Path::new(r"\\?\UNC\server\share\nara")).unwrap(),
        r#""//server/share/nara""#
    );
    assert_eq!(
        toml_path(Path::new(r"..\checkout/crates\nara_cook")).unwrap(),
        r#""../checkout/crates/nara_cook""#
    );
}
