use std::{sync::Barrier, thread};

use super::*;

#[cfg(unix)]
#[test]
fn document_open_options_reject_links_and_open_fifos_without_waiting() {
    use std::{os::unix::fs::symlink, process::Command};

    let directory = tempfile::tempdir().unwrap();
    let fifo = directory.path().join("document.fifo");
    assert!(
        Command::new("mkfifo")
            .args(["-m", "600"])
            .arg(&fifo)
            .status()
            .expect("run POSIX mkfifo")
            .success()
    );
    let (send, receive) = std::sync::mpsc::channel();
    let fifo_path = fifo.clone();
    thread::spawn(move || {
        send.send(open_options().read(true).open(fifo_path)).ok();
    });
    let opened = receive
        .recv_timeout(std::time::Duration::from_secs(2))
        .unwrap()
        .unwrap();
    assert!(check_regular(&fifo, &opened.metadata().unwrap()).is_err());
    assert!(open_regular(&fifo, &fifo).is_err());

    let document = directory.path().join("document.scene.ron");
    fs::write(&document, b"scene").unwrap();
    let alias = directory.path().join("alias.scene.ron");
    symlink(&document, &alias).unwrap();
    assert!(open_options().read(true).open(&alias).is_err());
    assert!(
        open_options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&alias)
            .is_err()
    );
}

fn setup() -> (tempfile::TempDir, PathBuf, SceneDocument, EntityUuid) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.scene.ron");
    let mut scene = SceneDocument::new("ed031eb8-e6c7-431b-bed0-a9837a7566fb".parse().unwrap());
    let entity = "baca879b-4ce2-4dea-85de-cbb7dc8b2e5d".parse().unwrap();
    scene.entities.push(SceneEntity::new(entity, "original"));
    scene.write(&path).unwrap();
    (dir, path, scene, entity)
}

#[test]
fn oversized_ron_is_rejected_before_opening_the_staging_directory() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("missing/large.scene.ron");
    let mut scene = SceneDocument::new("f2ccaa32-1010-7000-8000-000000000003".parse().unwrap());
    let id = "f2ccaa32-1010-7000-8000-000000000004".parse().unwrap();
    scene.entities.push(nara_scene::authoring::SceneEntity::new(
        id,
        "x".repeat(DOCUMENT_BYTE_LIMIT as usize),
    ));
    assert!(
        matches!(stage_document(&scene,&path,&[]),Err(EditorError::Scene(SceneDocumentError::Io{source,..})) if source.kind()==io::ErrorKind::FileTooLarge)
    );
    assert!(!path.parent().unwrap().exists());
}

#[test]
fn competing_saves_of_one_baseline_publish_only_once() {
    let (_dir, path, _, entity) = setup();
    let barrier = Barrier::new(2);
    let save = |name: &str| {
        let mut session = EditorSession::new(
            EditorDocument::open(&path).unwrap(),
            EditorRegistry::default(),
        );
        session
            .apply(EditorCommand::Rename {
                entity,
                name: name.into(),
            })
            .unwrap();
        barrier.wait();
        (name.to_owned(), session.save())
    };
    let results = thread::scope(|scope| {
        let first = scope.spawn(|| save("first"));
        let second = scope.spawn(|| save("second"));
        [first.join().unwrap(), second.join().unwrap()]
    });
    let published = SceneDocument::read(&path).unwrap();
    for (name, result) in results {
        if name == published.entities[0].name {
            result.unwrap();
        } else {
            assert!(
                matches!(result, Err(EditorError::ExternalModification(ref target)) if target == &path)
            );
        }
    }
    assert_ne!(published.entities[0].name, "original");
}

#[test]
fn publication_rechecks_both_target_identity_and_digest_after_staging() {
    for replace_identity in [false, true] {
        let (_dir, path, _, _) = setup();
        let baseline = fs::read(&path).unwrap();
        let digest = document_digest(&baseline);
        let lock = DocumentLock::acquire(&path).unwrap();
        let (original, identity) = verify_version(&path, lock.target(), digest, None).unwrap();
        let staging = stage_new_file(lock.target(), b"editor bytes").unwrap();
        let mut external = baseline;
        thread::scope(|scope| {
            scope
                .spawn(|| {
                    if replace_identity {
                        fs::rename(&path, path.with_extension("old")).unwrap();
                    } else {
                        external.extend_from_slice(b"\n// External edit\n");
                    }
                    fs::write(&path, &external).unwrap();
                })
                .join()
                .unwrap();
        });
        assert!(
            matches!(lock.publish_existing(&path, staging, original, identity, digest),
            Err(EditorError::ExternalModification(ref target)) if target == &path)
        );
        assert_eq!(fs::read(&path).unwrap(), external);
    }
}

#[test]
fn final_symlink_is_rejected_on_save_and_reload_even_when_retargeted_after_staging() {
    #[cfg(unix)]
    use std::os::unix::fs::symlink as link;
    #[cfg(windows)]
    use std::os::windows::fs::symlink_file as link;

    let (dir, path, _, _) = setup();
    let referent = dir.path().join("referent.scene.ron");
    fs::copy(&path, &referent).unwrap();
    let link_path = dir.path().join("link.scene.ron");
    if let Err(error) = link(&referent, &link_path) {
        #[cfg(windows)]
        if error.raw_os_error() == Some(1314) {
            // Windows requires Developer Mode or SeCreateSymbolicLinkPrivilege.
            return;
        }
        panic!("could not create the symlink fixture: {error}");
    }
    let mut session = EditorSession::new(
        EditorDocument::open(&path).unwrap(),
        EditorRegistry::default(),
    );
    assert!(matches!(
        EditorDocument::open_for_reload(link_path.clone(), &[]),
        Err(EditorError::ExternalModification(_))
    ));
    assert!(matches!(
        session.save_as(&link_path),
        Err(EditorError::ExternalModification(_))
    ));
    assert_eq!(fs::read_link(&link_path).unwrap(), referent);

    let digest = document_digest(&fs::read(&path).unwrap());
    let lock = DocumentLock::acquire(&path).unwrap();
    let (original, identity) = verify_version(&path, lock.target(), digest, None).unwrap();
    let staging = stage_new_file(lock.target(), b"editor bytes").unwrap();
    let second_referent = dir.path().join("second.scene.ron");
    fs::copy(&referent, &second_referent).unwrap();
    fs::rename(&path, path.with_extension("old")).unwrap();
    link(&referent, &path).unwrap();
    fs::remove_file(&path).unwrap();
    link(&second_referent, &path).unwrap();
    assert!(matches!(
        lock.publish_existing(&path, staging, original, identity, digest),
        Err(EditorError::ExternalModification(_))
    ));
    assert_eq!(fs::read_link(&path).unwrap(), second_referent);
    assert_eq!(
        fs::read(&referent).unwrap(),
        fs::read(&second_referent).unwrap()
    );
}
