use super::{Workspace, copy_relay_project};
use nara_project::workflow::ProjectTrust;
use std::path::Path;

pub(crate) fn copy_vault_project() -> tempfile::TempDir {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../reference-game-3d");
    let project = tempfile::tempdir().unwrap();
    std::fs::copy(root.join("nara.toml"), project.path().join("nara.toml")).unwrap();
    let assets = project.path().join("assets");
    std::fs::create_dir(&assets).unwrap();
    for file in std::fs::read_dir(root.join("assets")).unwrap() {
        let file = file.unwrap();
        if file.file_type().unwrap().is_file() {
            std::fs::copy(file.path(), assets.join(file.file_name())).unwrap();
        }
    }
    project
}

pub(crate) fn fixture() -> (tempfile::TempDir, Workspace) {
    let copy =
        copy_relay_project(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../reference-game"))
            .unwrap();
    let workspace = Workspace::open(copy.path(), ProjectTrust::Untrusted, None).unwrap();
    (copy, workspace)
}
