use std::fs;

use super::*;
use crate::AssetScanMode;

const COMPANION: &str = "materials/paint.mtl";

fn project() -> (tempfile::TempDir, ImportDependencyIo, DependencyRecorder) {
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
    let mut io = ImportDependencyIo::new(&source, AssetPathScope::under(scope), &entry).unwrap();
    let recorder = DependencyRecorder::default();
    io.record_to(recorder.clone());
    (root, io, recorder)
}

#[test]
fn dependency_path_limit_includes_the_asset_root_prefix() {
    let (_root, io, _) = project();
    let length = MAX_DEPENDENCY_PATH_BYTES - "models/".len();
    let valid = "a".repeat(length);
    assert_eq!(
        io.source.path(&valid).unwrap().as_str().len(),
        MAX_DEPENDENCY_PATH_BYTES
    );
    let beyond = format!("{valid}a");
    assert_eq!(
        io.source.path(&beyond).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
}

#[test]
fn fingerprint_describes_the_returned_snapshot_after_replacement() {
    let (root, io, recorder) = project();
    let bytes = io.read_path(COMPANION, 4).unwrap();

    let path = root.path().join("models").join(COMPANION);
    fs::rename(&path, path.with_file_name("old.mtl")).unwrap();
    fs::write(&path, b"edit").unwrap();
    assert_eq!(bytes, b"used");
    let manifest = recorder.finish().unwrap();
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
    let (_root, io, recorder) = project();
    assert_eq!(
        io.read_path("missing.mtl", 4).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    assert!(recorder.finish().is_none());
}

#[test]
fn an_invalid_sidecar_is_rejected_before_any_payload_is_delivered() {
    let (root, io, recorder) = project();
    fs::write(
        root.path().join("models").join(format!("{COMPANION}.meta")),
        b"bad",
    )
    .unwrap();
    assert!(io.read_path(COMPANION, 4).is_err());
    assert!(recorder.finish().is_none());
}

#[cfg(unix)]
#[test]
fn companion_opens_reject_final_and_intermediate_symlinks() {
    use std::os::unix::fs::symlink;

    let (root, io, _) = project();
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
