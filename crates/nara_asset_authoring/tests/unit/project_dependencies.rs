use std::{fs, io};

use nara_core::vfs::DirAssetSource;

use crate::{
    AssetPathScope, AssetScanMode, AssetSourcePath, ImportDependencyIo, ProjectAssetDatabase,
    importer::{
        ProjectImportSource,
        project_dependencies::{ContentFingerprint, MAX_DEPENDENCY_PATH_BYTES},
    },
    source::ProjectAssetSource,
};

const COMPANION: &str = "materials/paint.mtl";

fn project() -> (tempfile::TempDir, ImportDependencyIo) {
    let root = tempfile::tempdir().unwrap();
    let scope = AssetSourcePath::new("models").unwrap();
    let entry = AssetSourcePath::new("models/shape.obj").unwrap();
    fs::create_dir_all(root.path().join("models/materials")).unwrap();
    fs::write(root.path().join(entry.as_str()), b"entry").unwrap();
    fs::write(root.path().join("models").join(COMPANION), b"used").unwrap();
    let database = ProjectAssetDatabase::scan(
        root.path(),
        std::slice::from_ref(&scope),
        AssetScanMode::Discover,
    )
    .unwrap();
    let directory = DirAssetSource::new(root.path()).unwrap();
    let source = ProjectAssetSource::new(&directory, &database);
    let io = source
        .dependency_io(AssetPathScope::under(scope), &entry)
        .unwrap();
    (root, io)
}

#[test]
fn dependency_path_limit_includes_the_asset_root_prefix() {
    let (_root, io) = project();
    let length = MAX_DEPENDENCY_PATH_BYTES - "models/".len();
    let valid = "a".repeat(length);
    assert_eq!(
        io.read_path(&valid, 4).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    let beyond = format!("{valid}a");
    assert_eq!(
        io.read_path(&beyond, 4).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
}

#[test]
fn fingerprint_describes_the_returned_snapshot_after_replacement() {
    let (root, io) = project();
    let (bytes, manifest) =
        io.observe_dependencies(|source| source.read_path(COMPANION, 4).unwrap());

    let path = root.path().join("models").join(COMPANION);
    fs::rename(&path, path.with_file_name("old.mtl")).unwrap();
    fs::write(&path, b"edit").unwrap();
    assert_eq!(bytes, b"used");
    let manifest = manifest.unwrap();
    assert_eq!(manifest.files().len(), 1);
    assert_eq!(
        manifest.files()["models/materials/paint.mtl"].content,
        Some(ContentFingerprint {
            len: 4,
            hash: blake3::hash(b"used"),
        })
    );
    assert!(!io.matches(&manifest));
    fs::write(path, bytes).unwrap();
    assert!(io.matches(&manifest));
}

#[test]
fn failed_lookups_cannot_publish_a_manifest() {
    let (_root, io) = project();
    let (read, manifest) = io.observe_dependencies(|source| source.read_path("missing.mtl", 4));
    assert_eq!(read.unwrap_err().kind(), io::ErrorKind::NotFound);
    assert!(manifest.is_none());
}

#[test]
fn an_invalid_sidecar_is_rejected_before_any_payload_is_delivered() {
    let (root, io) = project();
    fs::write(
        root.path().join("models").join(format!("{COMPANION}.meta")),
        b"bad",
    )
    .unwrap();
    let (read, manifest) = io.observe_dependencies(|source| source.read_path(COMPANION, 4));
    assert!(read.is_err());
    assert!(manifest.is_none());
}

#[cfg(unix)]
#[test]
fn companion_opens_reject_final_and_intermediate_symlinks() {
    use std::os::unix::fs::symlink;

    let (root, io) = project();
    let models = root.path().join("models");
    let companion = models.join(COMPANION);
    fs::rename(&companion, models.join("real.mtl")).unwrap();
    symlink("../real.mtl", &companion).unwrap();
    assert!(io.read_path(COMPANION, 64).is_err());

    let materials = models.join("materials");
    let moved = root.path().join("moved");
    fs::rename(&materials, &moved).unwrap();
    fs::remove_file(moved.join("paint.mtl")).unwrap();
    fs::write(moved.join("paint.mtl"), b"outside the asset scope").unwrap();
    symlink(&moved, &materials).unwrap();
    assert!(io.read_path(COMPANION, 64).is_err());
    assert!(io.read_path("../moved/paint.mtl", 64).is_err());
}
