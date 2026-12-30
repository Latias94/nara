use super::*;
use std::fs;

#[test]
fn journal_and_document_lock_ignore_a_non_file_manifest() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("nara.toml"), "").unwrap();
    let assets = root.path().join("assets");
    fs::create_dir_all(assets.join("nara.toml")).unwrap();
    let path = assets.join("test.scene.ron");
    let _journal = Journal::guard_path(&path).unwrap().unwrap();
    let _lock = DocumentLock::lock_exclusive(&path).unwrap();
    assert!(!assets.join(".nara").exists());
    assert!(
        ProjectWorkspaceLayout::new(root.path())
            .locks_dir()
            .exists()
    );
}

#[test]
fn linked_dirty_tab_conflicts_without_blocking_clean_reload() {
    use crate::{EditorCommand, EditorRegistry, EditorSession};
    use nara_scene::authoring::{SceneDocument, SceneEntity};

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let assets = root.join("assets");
    fs::create_dir(&assets).unwrap();
    fs::write(
        root.join("nara.toml"),
        "[project]\nname='Concurrent'\nversion='1.0.0'\n",
    )
    .unwrap();
    let entity = nara_core::EntityUuid::try_random().unwrap();
    let paths = ["dirty.scene.ron", "clean.scene.ron"].map(|name| {
        let mut scene = SceneDocument::new(
            nara_core::EntityUuid::try_random()
                .unwrap()
                .to_string()
                .parse()
                .unwrap(),
        );
        scene.entities.push(SceneEntity::new(entity, "Original"));
        scene.write(assets.join(name)).unwrap();
        VfsPath::new(name).unwrap()
    });
    let first = EditorProject::open(root).unwrap();
    let second = EditorProject::open(root).unwrap();
    let mut a = DocumentWorkspace::new();
    let mut b = DocumentWorkspace::new();
    let rename = |name: &str| EditorCommand::Rename {
        entity,
        name: name.into(),
    };
    let targets = paths.clone().map(|path| {
        let doc = first.open_document(&path).unwrap();
        let target = doc.path().unwrap().to_owned();
        let id = a
            .open_scene(EditorSession::new(doc, EditorRegistry::default()))
            .unwrap();
        b.open_scene(EditorSession::new(
            second.open_document(&path).unwrap(),
            EditorRegistry::default(),
        ))
        .unwrap();
        a.apply(id, rename("A")).unwrap();
        (id, target)
    });
    let dirty = targets[0].0;
    b.apply(dirty, rename("B")).unwrap();
    let mut disks = BTreeMap::new();
    for (path, (id, target)) in paths.iter().zip(&targets) {
        a.session(*id)
            .unwrap()
            .document()
            .scene()
            .write(target)
            .unwrap();
        disks.insert(*id, first.open_document(path).unwrap());
    }
    fs::remove_file(&targets[0].1).unwrap();
    #[cfg(unix)]
    use std::os::unix::fs::symlink as link;
    #[cfg(windows)]
    use std::os::windows::fs::symlink_file as link;
    if let Err(error) = link(&targets[1].1, &targets[0].1) {
        #[cfg(windows)]
        if error.raw_os_error() == Some(1314) {
            return;
        }
        panic!("link failed: {error}");
    }
    b.reload_open_sources(disks, Default::default()).unwrap();
    let local = b.session(dirty).unwrap();
    assert!(local.document().has_disk_conflict());
    assert_eq!(local.document().scene().entities[0].name, "B");
    assert_eq!(
        b.session(targets[1].0).unwrap().document().scene().entities[0].name,
        "A"
    );
}

#[test]
fn foreign_commit_reloads_clean_tabs_and_blocks_dirty_overwrite() {
    use crate::{EditorCommand, EditorRegistry, EditorSession};
    use nara_scene::authoring::{SceneDocument, SceneEntity};

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let assets = root.join("assets");
    fs::create_dir(&assets).unwrap();
    fs::write(
        root.join("nara.toml"),
        "[project]\nname='Concurrent'\nversion='1.0.0'\n",
    )
    .unwrap();
    let entity = nara_core::EntityUuid::try_random().unwrap();
    let paths = ["dirty.scene.ron", "clean.scene.ron"].map(|name| {
        let mut scene = SceneDocument::new(
            nara_core::EntityUuid::try_random()
                .unwrap()
                .to_string()
                .parse()
                .unwrap(),
        );
        scene.entities.push(SceneEntity::new(entity, "Original"));
        scene.write(assets.join(name)).unwrap();
        VfsPath::new(name).unwrap()
    });
    let first = EditorProject::open(root).unwrap();
    let mut second = EditorProject::open(root).unwrap();
    let mut a = DocumentWorkspace::new();
    let mut b = DocumentWorkspace::new();
    let dirty_asset = second.asset_reference(&paths[0]).unwrap().id;
    let rename = |name: &str| EditorCommand::Rename {
        entity,
        name: name.into(),
    };
    let targets = paths.map(|path| {
        let doc = first.open_document(&path).unwrap();
        let target = doc.path().unwrap().to_owned();
        let id = a
            .open_scene(EditorSession::new(doc, EditorRegistry::default()))
            .unwrap();
        b.open_scene(EditorSession::new(
            second.open_document(&path).unwrap(),
            EditorRegistry::default(),
        ))
        .unwrap();
        a.apply(id, rename("A")).unwrap();
        (id, target)
    });
    let dirty = targets[0].0;
    b.apply(dirty, rename("B")).unwrap();
    let mut journal = Journal::for_project(&first).unwrap();
    journal.prepare(&first, &mut a, &targets).unwrap();
    for (id, path) in &targets {
        journal
            .take_staged(*id)
            .unwrap()
            .file
            .persist(path)
            .unwrap();
    }
    drop(journal); // All renames landed, but the manifest survived.
    drop(a);
    let summary = b.save_selected(&mut second, |_| Some(dirty_asset), 0, Some(dirty));
    assert!(summary.saved_documents.is_empty());
    assert!(!summary.failures.is_empty());
    assert!(
        !ProjectWorkspaceLayout::new(root)
            .save_journal_pending()
            .exists()
    );
    let local = b.session(dirty).unwrap();
    assert!(local.is_dirty());
    assert_eq!(local.document().scene().entities[0].name, "B");
    assert_eq!(
        local.external_reload_conflict(),
        Some(targets[0].1.as_path())
    );
    let clean = b.session(targets[1].0).unwrap();
    assert!(!clean.is_dirty());
    assert_eq!(clean.document().scene().entities[0].name, "A");
    clean.document().check_baseline().unwrap();
    assert!(matches!(
        b.save(dirty),
        Err(EditorError::ExternalModification(_))
    ));
    for (_, path) in targets {
        assert_eq!(SceneDocument::read(path).unwrap().entities[0].name, "A");
    }
}

#[test]
fn project_open_recovers_real_staging_and_a_retry_commits_both_documents() {
    use crate::{EditorCommand, EditorRegistry, EditorSession};
    use nara_scene::authoring::{SceneDocument, SceneEntity};
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let assets = root.join("assets");
    fs::create_dir(&assets).unwrap();
    fs::write(
        root.join("nara.toml"),
        "[project]\nname='Recovery'\nversion='1.0.0'\n",
    )
    .unwrap();
    let paths = ["first.scene.ron", "second.scene.ron"];
    let entity = "f2ccaa32-1010-7000-8000-000000000003".parse().unwrap();
    for (index, name) in paths.iter().enumerate() {
        let id = format!("f2ccaa32-1010-7000-8000-{index:012x}")
            .parse()
            .unwrap();
        let mut scene = SceneDocument::new(id);
        scene.entities.push(SceneEntity::new(entity, "Before"));
        scene.write(assets.join(name)).unwrap();
    }
    let project = EditorProject::open(root).unwrap();
    let mut ws = DocumentWorkspace::new();
    let mut ids = BTreeMap::new();
    let targets = paths.map(|name| {
        let relative = VfsPath::new(name).unwrap();
        let doc = project.open_document(&relative).unwrap();
        let path = doc.path().unwrap().to_owned();
        let id = ws
            .open_scene(EditorSession::new(doc, EditorRegistry::default()))
            .unwrap();
        ws.apply(
            id,
            EditorCommand::Rename {
                entity,
                name: "After".into(),
            },
        )
        .unwrap();
        ids.insert(id, project.asset_reference(&relative).unwrap().id);
        (id, path)
    });
    let mut project = project;
    let mut journal = Journal::for_project(&project).unwrap();
    journal.prepare(&project, &mut ws, &targets).unwrap();
    let first = journal.take_staged(targets[0].0).unwrap();
    first.file.persist(&targets[0].1).unwrap();
    drop(journal);
    let before = fs::read(&targets[1].1).unwrap();
    fs::write(&targets[1].1, "external edit").unwrap();
    assert!(matches!(
        ws.save(targets[1].0),
        Err(EditorError::SaveJournal(_))
    ));
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    {
        let mut untitled = EditorSession::new_untitled(
            "f2ccaa32-1010-7000-8000-000000000099".parse().unwrap(),
            EditorRegistry::default(),
        )
        .unwrap();
        let destination = assets.join("new.scene.ron");
        let error = project
            .save_new_scene(&mut untitled, &destination)
            .unwrap_err();
        assert!(error.to_string().contains("Pending save needs recovery"));
        assert!(!destination.exists());
    }
    let blocked = ws.save_selected(
        &mut project,
        |id| ids.get(&id).copied(),
        0,
        Some(targets[0].0),
    );
    assert!(!blocked.failures.is_empty());
    assert!(blocked.saved_documents.is_empty());
    assert!(
        ProjectWorkspaceLayout::new(root)
            .save_journal_pending()
            .exists()
    );
    fs::write(&targets[1].1, before).unwrap();
    let mut project = EditorProject::open(root).unwrap();
    assert!(
        matches!(&project.save_recovery,SaveRecoveryReport::RolledBack(files) if files.len()==2)
    );
    for (_, path) in &targets {
        assert_eq!(
            SceneDocument::read(path).unwrap().entities[0].name,
            "Before"
        );
    }
    // Both renames reached disk but the last directory flush failed. A
    // single-tab retry must settle both baselines before planning new work.
    let mut journal = Journal::for_project(&project).unwrap();
    journal.prepare(&project, &mut ws, &targets).unwrap();
    for (id, path) in &targets {
        journal
            .take_staged(*id)
            .unwrap()
            .file
            .persist(path)
            .unwrap();
    }
    let calls = std::cell::Cell::new(0);
    assert!(
        journal
            .recover_with_sync(
                &assets,
                |_, _| panic!("premature commit"),
                |dir| {
                    calls.set(calls.get() + 1);
                    if calls.get() == 2 {
                        return Err(io::Error::other("directory sync"));
                    }
                    dir.sync_entries()
                }
            )
            .is_err()
    );
    assert!(
        ProjectWorkspaceLayout::new(root)
            .save_journal_pending()
            .exists()
    );
    drop(journal);
    let saved = ws.save_selected(
        &mut project,
        |id| ids.get(&id).copied(),
        0,
        Some(targets[1].0),
    );
    for (id, _) in &targets {
        let session = ws.session(*id).unwrap();
        assert!(!session.is_dirty());
        session.document().check_baseline().unwrap();
        assert_eq!(
            session.document().saved_scene.as_deref(),
            Some(session.document().scene())
        );
    }
    assert!(saved.failures.is_empty(), "{saved:?}");
    assert_eq!(saved.saved_documents.len(), 2);
    for (_, path) in &targets {
        assert_eq!(SceneDocument::read(path).unwrap().entities[0].name, "After");
    }
    assert_eq!(
        EditorProject::open(root).unwrap().save_recovery,
        SaveRecoveryReport::Clean
    );
}

#[test]
fn expired_forward_deadline_does_not_prevent_rollback() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let mut journal = Journal::at_root(root).unwrap();
    let mut entries = Vec::new();
    for i in 0..2 {
        let target = format!("doc{i}.scene.ron");
        fs::write(root.join(&target), b"before").unwrap();
        entries.push(Entry {
            transaction_id: None,
            target,
            staged_backup: format!("backup-{i}.tmp"),
            staging: format!(".tmp{i}"),
            before: document_digest(b"before"),
            after: document_digest(b"after"),
        });
    }
    journal.stage(root, entries).unwrap();
    fs::write(root.join("doc0.scene.ron"), b"after").unwrap();
    journal.deadline = Instant::now();
    assert!(matches!(
        journal.recover(root, |_, _| Ok(())).unwrap().0,
        SaveRecoveryReport::RolledBack(_)
    ));
    assert_eq!(fs::read(root.join("doc0.scene.ron")).unwrap(), b"before");
}

#[test]
fn interrupted_pair_recovers_idempotently_without_clobbering_an_external_edit() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let assets = root.join("assets");
    fs::create_dir(&assets).unwrap();
    let files = ["one.prefab.ron", "two.scene.ron"];
    let dir = SafeDir::open_root(root)
        .unwrap()
        .ensure_nested_dir(ProjectWorkspaceLayout::SAVE_JOURNAL_COMPONENTS)
        .unwrap();
    let journal = Journal::lock(dir).unwrap();
    for name in files {
        fs::write(assets.join(name), "before").unwrap();
    }
    let entries = || {
        files
            .iter()
            .enumerate()
            .map(|(i, name)| Entry {
                transaction_id: None,
                target: name.to_string(),
                before: document_digest(b"before"),
                after: document_digest(b"after"),
                staged_backup: format!("backup-{i}.tmp"),
                staging: format!(".tmp{i}"),
            })
            .collect()
    };
    journal.stage(&assets, entries()).unwrap();
    fs::write(assets.join(".tmp1"), "after").unwrap();
    fs::write(assets.join(files[0]), "after").unwrap();
    drop(journal);
    fs::write(assets.join(files[1]), "external").unwrap();
    assert!(recover_pending_save_journals(root, &assets).is_err());
    assert_eq!(fs::read(assets.join(files[0])).unwrap(), b"after");
    fs::write(assets.join(files[1]), "before").unwrap();
    assert!(
        matches!(recover_pending_save_journals(root,&assets).unwrap(),SaveRecoveryReport::RolledBack(paths) if paths.len()==2)
    );
    assert!(!assets.join(".tmp1").exists());
    for name in files {
        assert_eq!(fs::read(assets.join(name)).unwrap(), b"before");
    }
    assert_eq!(
        recover_pending_save_journals(root, &assets).unwrap(),
        SaveRecoveryReport::Clean
    );

    // Crash after the final publish but before removing the manifest.
    let dir = SafeDir::open_root(&ProjectWorkspaceLayout::new(root).save_journal_dir()).unwrap();
    let journal = Journal::lock(dir).unwrap();
    journal.stage(&assets, entries()).unwrap();
    for name in files {
        fs::write(assets.join(name), "after").unwrap();
    }
    drop(journal);
    assert!(matches!(
        recover_pending_save_journals(root, &assets).unwrap(),
        SaveRecoveryReport::Committed(paths) if paths.len() == 2
    ));
    for name in files {
        assert_eq!(fs::read(assets.join(name)).unwrap(), b"after");
    }
    assert!(
        !ProjectWorkspaceLayout::new(root)
            .save_journal_pending()
            .exists()
    );
}
