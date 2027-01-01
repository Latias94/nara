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

#[test]
fn replacing_a_pending_directory_invalidates_the_scan() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("assets");
    fs::create_dir(&path).unwrap();
    let source = DirAssetSource::new(root.path()).unwrap();
    let project = SourceDirectory::open_root(source.root()).unwrap();
    let mut pending = project.open_dir("assets").unwrap();
    fs::rename(&path, root.path().join("old")).unwrap();
    fs::create_dir(&path).unwrap();
    fs::write(path.join("foreign.bin"), [1]).unwrap();
    assert!(pending.read_dir().unwrap().is_empty());
    assert!(
        matches!(verify_directory(&source,&project,&AssetSourcePath::new("assets").unwrap(),&pending),Err(AssetScanError::Io{source,..}) if source.kind()==io::ErrorKind::Interrupted)
    );
}

#[cfg(all(windows, feature = "hot-reload", feature = "runtime"))]
#[test]
fn sharing_violation_keeps_the_mounted_catalogue_until_a_complete_rescan() {
    use std::os::windows::fs::OpenOptionsExt;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("assets");
    fs::create_dir(&path).unwrap();
    let id = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
    let meta = AssetMeta::generated(id, "nara.raw").unwrap();
    let sidecar = path.join("a.bin.meta");
    fs::write(&sidecar, meta.as_ron()).unwrap();
    fs::write(path.join("a.bin"), [1]).unwrap();
    let mount = crate::source::ProjectMount::new(
        DirAssetSource::new(root.path()).unwrap(),
        AssetSourcePath::new("assets").unwrap(),
        Default::default(),
        None,
    )
    .unwrap();
    let lock = fs::File::options()
        .read(true)
        .share_mode(0)
        .open(&sidecar)
        .unwrap();
    assert!(matches!(
        mount.read_project_catalogue(None),
        Err(AssetScanError::Io { .. })
    ));
    assert_eq!(
        mount
            .database()
            .record_for_stable_id(id)
            .unwrap()
            .path()
            .as_str(),
        "assets/a.bin"
    );
    drop(lock);
    mount.publish_project_catalogue(mount.read_project_catalogue(None).unwrap().unwrap());
    assert!(mount.database().record_for_stable_id(id).is_some());
    fs::remove_file(sidecar).unwrap();
    fs::remove_file(path.join("a.bin")).unwrap();
    mount.publish_project_catalogue(mount.read_project_catalogue(None).unwrap().unwrap());
    assert!(mount.database().record_for_stable_id(id).is_none());
}

#[test]
fn wide_directory_visits_every_sibling_in_deterministic_order() {
    let tmp = tempfile::tempdir().unwrap();
    let assets = tmp.path().join("assets");
    fs::create_dir(&assets).unwrap();
    for i in (0..1024).rev() {
        let child = assets.join(format!("d{i:04}"));
        fs::create_dir(&child).unwrap();
        fs::write(child.join("x.bin"), []).unwrap();
    }
    let source = DirAssetSource::new(tmp.path()).unwrap();
    let mut root = SourceDirectory::open_root(source.root()).unwrap();
    let (found, _) = inventory(
        &source,
        &mut root,
        &[AssetSourcePath::new("assets").unwrap()],
        &Default::default(),
        Err,
    )
    .unwrap();
    assert_eq!(found.files.len(), 1024);
    for (i, path) in found.files.keys().enumerate() {
        assert_eq!(path.as_str(), format!("assets/d{i:04}/x.bin"));
    }
}

#[cfg(any(unix, windows))]
#[test]
fn ignored_directory_links_are_skipped_even_with_an_unrelated_exception() {
    let project = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let assets = project.path().join("assets");
    fs::create_dir(&assets).unwrap();
    let link = assets.join("ignored");
    #[cfg(unix)]
    std::os::unix::fs::symlink(outside.path(), &link).unwrap();
    #[cfg(windows)]
    if let Err(error) = std::os::windows::fs::symlink_dir(outside.path(), &link) {
        if error.raw_os_error() == Some(1314) {
            return;
        }
        panic!("{error}");
    }
    fs::write(outside.path().join("keep.txt"), b"outside").unwrap();
    fs::write(assets.join("keep.png"), []).unwrap();
    let rules = assets.join(".naraignore");
    fs::write(&rules, "ignored/\n!keep.txt\n").unwrap();
    let roots = [AssetSourcePath::new("assets").unwrap()];
    let scan = || ProjectAssetDatabase::scan(project.path(), &roots, AssetScanMode::Discover);
    let database = scan().unwrap();
    assert!(
        database
            .record_for_path(&AssetSourcePath::new("assets/keep.png").unwrap())
            .is_some()
    );
    assert!(!outside.path().join("keep.txt.meta").exists());
    fs::remove_file(rules).unwrap();
    assert!(matches!(scan(), Err(AssetScanError::InvalidEntry { .. })));
}
