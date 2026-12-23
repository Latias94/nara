use super::*;
use crate::IMAGE_IMPORTER;

#[test]
fn a_discovery_race_adopts_the_winner_and_cleans_up_its_own_temporary_file() {
    let root = tempfile::tempdir().unwrap();
    let path = AssetSourcePath::new("ship.png").unwrap();
    let sidecar = sidecar_path(&path).unwrap();
    fs::write(root.path().join(path.as_str()), []).unwrap();
    let winner = concat!(
        "AssetMeta(id: \"0193a100-1111-7000-8000-000000000001\", ",
        "importer: \"nara.image\", settings: ())\n"
    );
    fs::write(root.path().join(sidecar.as_str()), winner).unwrap();

    let source = DirAssetSource::new(root.path()).unwrap();
    let mut repair_root = SourceDirectory::open_root(source.root()).unwrap();
    let mut database = ProjectAssetDatabase::default();
    discover_sidecar(
        &source,
        &mut repair_root,
        &mut database,
        path.clone(),
        &sidecar,
        IMAGE_IMPORTER,
        &Default::default(),
    )
    .unwrap();
    let record = database.record_for_path(&path).unwrap();
    assert_eq!(record.meta().unwrap().as_ron(), winner);
    assert_eq!(
        fs::read_to_string(root.path().join(sidecar.as_str())).unwrap(),
        winner
    );
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 2);
}

#[test]
fn publication_uses_the_open_directory_after_a_rename() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    let scanned = project.join("assets");
    let moved = root.path().join("original");
    fs::create_dir_all(&scanned).unwrap();
    let parent = SourceDirectory::open_root(&project)
        .unwrap()
        .open_dir("assets")
        .unwrap();
    fs::rename(&scanned, &moved).unwrap();
    fs::create_dir(&scanned).unwrap();

    publish_sidecar(
        &parent,
        "ship.png.meta",
        b"verified directory",
        &Default::default(),
    )
    .unwrap();
    assert_eq!(
        fs::read(moved.join("ship.png.meta")).unwrap(),
        b"verified directory"
    );
    assert_eq!(fs::read_dir(&moved).unwrap().count(), 1);
    assert_eq!(fs::read_dir(&scanned).unwrap().count(), 0);
}
