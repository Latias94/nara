use std::{fs, sync::Arc};

use nara_asset::image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat};
use nara_core::ProjectWorkspaceLayout;

use super::*;

fn project() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir_all(root.path().join("assets/sprites")).unwrap();
    fs::write(root.path().join("assets/sprites/a.png"), [21]).unwrap();
    root
}

#[test]
fn import_preserves_id_and_rejects_external_edits_and_creation_races() {
    let temp = project();
    let root = temp.path();
    let path = "sprites/a.png";
    let sidecar = root.join("assets/sprites/a.png.meta");
    let mut draft = AssetImportDraft::load(root, path).unwrap();
    let mut other = AssetImportDraft::load(root, path).unwrap();
    assert!(!sidecar.exists());
    draft.apply().unwrap();
    assert!(!draft.is_dirty());
    assert!(matches!(other.apply(), Err(AssetFileError::Conflict(_))));
    other.revert().unwrap();
    let image = other.image_mut().unwrap();
    image.filter = ImageFilter::Linear;
    image.normal_map = true;
    assert!(matches!(other.apply(), Err(AssetFileError::Settings(_))));
    other.image_mut().unwrap().srgb = false;
    other.image_mut().unwrap().premultiplied_alpha = true;
    assert!(matches!(other.apply(), Err(AssetFileError::Settings(_))));
    other
        .image_mut()
        .unwrap()
        .set_usage(ImageColorUsage::NormalMap);
    assert_eq!(
        other.image().unwrap().usage(),
        Ok(ImageColorUsage::NormalMap)
    );
    other.image_mut().unwrap().container_compression = ContainerCompression::Zstd;
    other.apply().unwrap();
    let loaded = AssetImportDraft::load(root, path).unwrap();
    assert_eq!(loaded.meta().id(), draft.meta().id());
    assert_eq!(loaded.image(), other.image());
    other.image_mut().unwrap().mipmaps = true;
    let external = format!("{} // external", loaded.meta().as_ron());
    fs::write(&sidecar, &external).unwrap();
    assert!(matches!(other.apply(), Err(AssetFileError::Conflict(_))));
    assert!(other.is_dirty());
    assert_eq!(fs::read_to_string(&sidecar).unwrap(), external);
    assert!(
        fs::read_dir(sidecar.parent().unwrap())
            .unwrap()
            .all(|entry| {
                !entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".stage-")
            })
    );
}

#[test]
fn delete_reports_sorted_path_and_uuid_hits_and_skips_own_meta() {
    let temp = project();
    let root = temp.path();
    let path = "sprites/a.png";
    let mut draft = AssetImportDraft::load(root, path).unwrap();
    draft.apply().unwrap();
    let scene = root.join("assets/main.scene.ron");
    let other = root.join("assets/b.mat2d.ron");
    fs::write(&scene, draft.meta().id().to_string()).unwrap();
    fs::write(&other, "assets/sprites/a.png").unwrap();
    let hits = scan_asset_references(root, path).unwrap();
    assert_eq!(reference_names(&hits), "b.mat2d.ron, main.scene.ron");
    assert!(matches!(
        delete_project_asset(root, path, false),
        Err(AssetFileError::Referenced(files)) if files == hits
    ));
    fs::remove_file(scene).unwrap();
    fs::remove_file(other).unwrap();
    delete_project_asset(root, path, false).unwrap();
    assert!(!root.join("assets/sprites/a.png").exists());
    assert!(!root.join("assets/sprites/a.png.meta").exists());
}

#[test]
fn rename_moves_the_pair_and_never_overwrites_a_destination() {
    let temp = project();
    let root = temp.path();
    let old = "sprites/a.png";
    let new = "sprites/b.png";
    let mut draft = AssetImportDraft::load(root, old).unwrap();
    draft.apply().unwrap();
    for path in ["../a.png", "/a.png", "sprites/.a.png", "sprites/a.ktx2", ""] {
        assert!(rename_project_asset(root, old, path).is_err());
        assert!(delete_project_asset(root, path, true).is_err());
    }
    for path in ["assets/sprites/b.png", "assets/sprites/b.png.meta"] {
        let collision = root.join(path);
        fs::write(&collision, "keep").unwrap();
        assert!(matches!(
            rename_project_asset(root, old, new),
            Err(AssetFileError::Exists(_))
        ));
        assert_eq!(fs::read_to_string(&collision).unwrap(), "keep");
        fs::remove_file(collision).unwrap();
    }
    rename_project_asset(root, old, new).unwrap();
    assert!(!root.join("assets/sprites/a.png").exists());
    assert!(!root.join("assets/sprites/a.png.meta").exists());
    let moved = AssetImportDraft::load(root, new).unwrap();
    assert_eq!(moved.meta(), draft.meta());
    rename_project_asset(root, new, "c.png").unwrap();
    assert_eq!(fs::read(root.join("assets/c.png")).unwrap(), [21]);
    let moved = AssetImportDraft::load(root, "c.png").unwrap();
    assert_eq!(moved.meta(), draft.meta());
    assert!(!root.join("assets/sprites/b.png.meta").exists());
}

#[cfg(unix)]
#[test]
fn force_does_not_follow_links() {
    let temp = project();
    let root = temp.path();
    let assets = root.join("assets");
    std::os::unix::fs::symlink(assets.join("sprites"), assets.join("link")).unwrap();
    assert!(delete_project_asset(root, "link/a.png", true).is_err());
    std::os::unix::fs::symlink(assets.join("sprites/a.png"), assets.join("alias.png")).unwrap();
    assert!(delete_project_asset(root, "alias.png", true).is_err());
    assert!(assets.join("sprites/a.png").exists());
}

#[test]
fn thumbnail_cache_reuses_pixels_and_evicts_the_least_recently_used() {
    let temp = project();
    let root = temp.path();
    for name in ["b.png", "c.png"] {
        fs::write(root.join("assets").join(name), [17]).unwrap();
    }
    let mut cache = AssetThumbnailCache::new(2, 64);
    let mut get = |path: &str| {
        cache
            .get_or_decode(root, path, |bytes| {
                ImageAsset::new(
                    ImageExtent::new(128, 64),
                    ImageFormat::Rgba8,
                    ImageColorSpace::Srgb,
                    vec![bytes[0]; 128 * 64 * 4],
                )
                .map_err(io::Error::other)
            })
            .unwrap()
    };
    let a = get("sprites/a.png");
    let b = get("b.png");
    assert_eq!(a.extent, ImageExtent::new(64, 32));
    assert_eq!(a.rgba.len(), 64 * 32 * 4);
    assert!(Arc::ptr_eq(&a, &get("sprites/a.png")));
    get("c.png");
    assert!(!Arc::ptr_eq(&b, &get("b.png")));
    fs::write(root.join("assets/b.png"), [99]).unwrap();
    assert_eq!(get("b.png").rgba[0], 99);
}

#[test]
fn oversized_thumbnails_never_reach_the_decoder() {
    let temp = project();
    let root = temp.path();
    fs::File::create(root.join("assets/large.png"))
        .unwrap()
        .set_len(16 * 1024 * 1024 + 1)
        .unwrap();
    let mut cache = AssetThumbnailCache::default();
    assert!(matches!(
        cache.get_or_decode(root, "large.png", |_| panic!("unexpected decode")),
        Err(AssetFileError::Io(error)) if error.kind() == io::ErrorKind::FileTooLarge
    ));
}

#[test]
fn recycle_bin_preserves_bytes_identity_and_refuses_overwrites() {
    let temp = project();
    let root = temp.path();
    let path = "sprites/a.png";
    let mut draft = AssetImportDraft::load(root, path).unwrap();
    draft.apply().unwrap();
    let meta = fs::read(root.join("assets/sprites/a.png.meta")).unwrap();
    let entry = delete_project_asset(root, path, false).unwrap();
    assert_eq!(trashed_assets(root).unwrap(), std::slice::from_ref(&entry));
    let file = root.join("assets/sprites/a.png");
    fs::write(&file, [42]).unwrap();
    assert!(matches!(
        restore_trashed_asset(root, &entry.key),
        Err(AssetFileError::Exists(_))
    ));
    fs::remove_file(&file).unwrap();
    let nested = root.join("assets/sprites");
    fs::rename(&nested, root.join("assets/old-sprites")).unwrap();
    assert_eq!(
        restore_trashed_asset(root, &entry.key).unwrap().as_str(),
        path
    );
    assert_eq!(fs::read(file).unwrap(), [21]);
    assert_eq!(
        fs::read(root.join("assets/sprites/a.png.meta")).unwrap(),
        meta
    );
    assert!(trashed_assets(root).unwrap().is_empty());
}

#[test]
fn interrupted_move_rolls_back_and_project_open_recovers_the_same_snapshot() {
    let temp = project();
    let root = temp.path();
    write_manifest(root, "assets");
    let mut draft = AssetImportDraft::load(root, "sprites/a.png").unwrap();
    draft.apply().unwrap();
    let interrupted = tempfile::tempdir().unwrap();
    let snapshot = interrupted.path();
    write_manifest(snapshot, "assets");
    let request = AssetMvRequest {
        src: "assets/sprites/a.png".into(),
        dst: "assets/b.png".into(),
        overwrite: false,
        dry_run: false,
    };
    let result = asset_ops::asset_mv_with_hooks(root, &request, &mut |_| Ok(()), &mut || {
        if !root.join(&request.dst).exists() {
            return Ok(());
        }
        // Capture a real Committing journal after the destination appears, before retiring the source.
        for folder in ["assets", "assets/sprites", ProjectWorkspaceLayout::TX_REL] {
            let dst = snapshot.join(folder);
            fs::create_dir_all(&dst)?;
            for entry in fs::read_dir(root.join(folder))? {
                let entry = entry?;
                let target = dst.join(entry.file_name());
                if entry.file_type()?.is_file() {
                    fs::copy(entry.path(), target)?;
                } else if folder == ProjectWorkspaceLayout::TX_REL {
                    fs::create_dir(&target)?;
                    for backup in fs::read_dir(entry.path())? {
                        let backup = backup?;
                        fs::copy(backup.path(), target.join(backup.file_name()))?;
                    }
                }
            }
        }
        Err(TxError::Hook("interrupted".into()))
    });
    assert!(matches!(
        result,
        Err(asset_ops::AssetOpError::Transaction(TxError::Hook(_)))
    ));
    assert!(snapshot.join(&request.dst).exists());
    let recovered = crate::EditorProject::open(snapshot).unwrap();
    assert_eq!(recovered.tx_recovery.recovered, 1);
    assert_eq!(recovered.tx_recovery.rolled_back, 1);
    assert_eq!(
        crate::EditorProject::open(snapshot).unwrap().tx_recovery,
        Default::default()
    );
    for project in [root, snapshot] {
        for suffix in ["", ".meta"] {
            assert!(!project.join(format!("{}{suffix}", request.dst)).exists());
            assert!(project.join(format!("{}{suffix}", request.src)).exists());
        }
        assert_eq!(
            AssetImportDraft::load(project, "sprites/a.png")
                .unwrap()
                .meta(),
            draft.meta()
        );
    }
}

fn write_manifest(root: &Path, prefix: &str) {
    fs::write(
        root.join("nara.toml"),
        format!(
            "[project]
name = 'Fixture'
version = '1.0.0'
[paths]
assets = '{prefix}'
"
        ),
    )
    .unwrap();
}

#[test]
fn custom_root_supports_binary_duplicate_rename_import_and_trash_without_editor_lock() {
    let temp = project();
    let root = temp.path();
    let assets = root.join("Content");
    fs::rename(root.join("assets"), &assets).unwrap();
    write_manifest(root, "Content");
    let original = "sprites/a.png";
    let copy = "sprites/b.png";
    let id = duplicate_project_asset(root, original, copy).unwrap();
    assert_eq!(id.as_uuid().get_version_num(), 7);
    assert_eq!(fs::read(assets.join(copy)).unwrap(), [21]);
    assert_eq!(AssetImportDraft::load(root, copy).unwrap().meta().id(), id);
    assert!(!assets.join("sprites/a.png.meta").exists());
    fs::write(assets.join("other.png.meta"), "occupied").unwrap();
    assert!(rename_project_asset(root, original, "other.png").is_err());
    assert!(duplicate_project_asset(root, original, "other.png").is_err());
    fs::remove_file(assets.join("other.png.meta")).unwrap();
    rename_project_asset(root, original, "other.png").unwrap();
    assert!(!assets.join("other.png.meta").exists());
    let mut draft = AssetImportDraft::load(root, "other.png").unwrap();
    fs::write(assets.join("other.png"), [42]).unwrap();
    assert!(matches!(draft.apply(), Err(AssetFileError::Conflict(_))));
    draft.revert().unwrap();
    draft.image_mut().unwrap().mipmaps = true;
    draft.apply().unwrap();
    let next = duplicate_project_asset(root, "other.png", "fresh.png").unwrap();
    assert_ne!(next, draft.meta().id());
    assert_eq!(
        AssetImportDraft::load(root, "fresh.png").unwrap().image(),
        draft.image()
    );
    rename_project_asset(root, "fresh.png", "nested/new.png").unwrap();
    let item = delete_project_asset(root, "nested/new.png", false).unwrap();
    restore_trashed_asset(root, &item.key).unwrap();
    assert_eq!(
        AssetImportDraft::load(root, "nested/new.png")
            .unwrap()
            .meta()
            .id(),
        next
    );
    assert!(!assets.join(".nara-asset-edit.lock").exists());
    assert!(ProjectWorkspaceLayout::new(root).tx_lock().exists());
    assert!(!root.join("assets").exists());
}

#[test]
fn duplicated_documents_open_together_with_and_without_an_original_sidecar() {
    use crate::{DocumentWorkspace, EditorProject, EditorRegistry, EditorSession};
    use nara_scene::authoring::SceneDocument;
    let temp = project();
    let root = temp.path();
    write_manifest(root, "assets");
    let source = "level.scene.ron";
    let doc = SceneDocument::new("0193f100-2222-7000-8000-000000000001".parse().unwrap());
    doc.write(root.join("assets").join(source)).unwrap();
    let a = duplicate_project_asset(root, source, "first.scene.ron").unwrap();
    let mut draft = AssetImportDraft::load(root, source).unwrap();
    draft.apply().unwrap();
    let b = duplicate_project_asset(root, source, "second.scene.ron").unwrap();
    assert_ne!(a, b);
    let mut workspace = DocumentWorkspace::new();
    let project = EditorProject::open(root).unwrap();
    for (name, id) in [
        (source, draft.meta().id()),
        ("first.scene.ron", a),
        ("second.scene.ron", b),
    ] {
        let path = VfsPath::new(name).unwrap();
        assert_eq!(project.asset_reference(&path).unwrap().id, id);
        let document = project.open_document(&path).unwrap();
        let opened = workspace
            .open_scene(EditorSession::new(document, EditorRegistry::default()))
            .unwrap();
        if name != source {
            assert_ne!(id, draft.meta().id());
            assert_ne!(opened, doc.id);
            assert_eq!(opened.as_uuid().get_version_num(), 7);
        }
    }
    assert!(workspace.session(doc.id).is_ok());
}

#[test]
fn busy_wal_preserves_originals_or_the_complete_trash_entry() {
    let temp = project();
    let root = temp.path();
    let path = "sprites/a.png";
    AssetImportDraft::load(root, path).unwrap().apply().unwrap();
    let tx_dir = SafeDir::open_root(root)
        .unwrap()
        .open_nested_dir(ProjectWorkspaceLayout::TX_COMPONENTS)
        .unwrap();
    let lock = tx_dir
        .lock_file(ProjectWorkspaceLayout::TX_LOCK_FILE)
        .unwrap();
    lock.try_lock().unwrap();
    assert!(delete_project_asset(root, path, true).is_err());
    assert!(root.join("assets/sprites/a.png").exists());
    assert!(root.join("assets/sprites/a.png.meta").exists());
    assert_eq!(
        fs::read_dir(ProjectWorkspaceLayout::new(root).trash_dir())
            .unwrap()
            .count(),
        0
    );
    drop(lock);
    let item = delete_project_asset(root, path, true).unwrap();
    let dir = ProjectWorkspaceLayout::new(root)
        .trash_dir()
        .join(&item.key);
    let lock = tx_dir
        .lock_file(ProjectWorkspaceLayout::TX_LOCK_FILE)
        .unwrap();
    lock.try_lock().unwrap();
    assert!(restore_trashed_asset(root, &item.key).is_err());
    assert!(!root.join("assets/sprites/a.png").exists());
    assert!(!root.join("assets/sprites/a.png.meta").exists());
    for name in ["manifest.ron", "asset", "asset.meta"] {
        assert!(dir.join(name).exists());
    }
    drop(lock);
    restore_trashed_asset(root, &item.key).unwrap();
    assert!(!dir.exists());
}

#[test]
fn restore_without_sidecar_rejects_an_orphan_and_recreates_missing_parents() {
    let temp = project();
    let root = temp.path();
    let item = delete_project_asset(root, "sprites/a.png", false).unwrap();
    assert!(!item.has_meta);
    let sidecar = root.join("assets/sprites/a.png.meta");
    fs::write(&sidecar, "reserved").unwrap();
    assert!(matches!(
        restore_trashed_asset(root, &item.key),
        Err(AssetFileError::Exists(_))
    ));
    assert_eq!(fs::read_to_string(&sidecar).unwrap(), "reserved");
    fs::remove_file(&sidecar).unwrap();
    fs::remove_dir(root.join("assets/sprites")).unwrap();
    restore_trashed_asset(root, &item.key).unwrap();
    assert_eq!(fs::read(root.join("assets/sprites/a.png")).unwrap(), [21]);
    assert!(!sidecar.exists());
    assert!(trashed_assets(root).unwrap().is_empty());
}

#[test]
fn canonical_project_path_deletes_and_restores_trash_cleanly() {
    let temp = project();
    // On Windows fs::canonicalize yields a verbatim \\?\... path where '/' suffixes fail.
    let canonical = fs::canonicalize(temp.path()).unwrap();
    let path = "sprites/a.png";
    let mut draft = AssetImportDraft::load(&canonical, path).unwrap();
    draft.apply().unwrap();
    let meta = fs::read(canonical.join("assets").join("sprites").join("a.png.meta")).unwrap();

    // Exercise discard on a clean failure (busy lock) through the canonical path first.
    let tx_dir = SafeDir::open_root(&canonical)
        .unwrap()
        .open_nested_dir(ProjectWorkspaceLayout::TX_COMPONENTS)
        .unwrap();
    let held = tx_dir
        .lock_file(ProjectWorkspaceLayout::TX_LOCK_FILE)
        .unwrap();
    held.try_lock().unwrap();
    assert!(delete_project_asset(&canonical, path, true).is_err());
    assert_eq!(
        fs::read_dir(ProjectWorkspaceLayout::new(&canonical).trash_dir())
            .unwrap()
            .count(),
        0
    );
    drop(held);

    // Exercise delete + restore + trash cleanup through the canonical path.
    let entry = delete_project_asset(&canonical, path, false).unwrap();
    assert_eq!(
        trashed_assets(&canonical).unwrap(),
        std::slice::from_ref(&entry)
    );
    assert_eq!(
        restore_trashed_asset(&canonical, &entry.key)
            .unwrap()
            .as_str(),
        path
    );
    assert_eq!(
        fs::read(canonical.join("assets").join("sprites").join("a.png")).unwrap(),
        [21]
    );
    assert_eq!(
        fs::read(canonical.join("assets").join("sprites").join("a.png.meta")).unwrap(),
        meta
    );
    assert!(trashed_assets(&canonical).unwrap().is_empty());
    assert_eq!(
        fs::read_dir(ProjectWorkspaceLayout::new(&canonical).trash_dir())
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn delete_retains_trash_backup_when_rollback_fails_on_conflict() {
    let temp = project();
    let root = temp.path();
    let path = "sprites/a.png";
    AssetImportDraft::load(root, path).unwrap().apply().unwrap();
    let original_meta = fs::read(root.join("assets/sprites/a.png.meta")).unwrap();

    let mut calls = 0usize;
    let err =
        trash::delete_project_asset_with_hooks(root, path, true, &mut |_| Ok(()), &mut || {
            calls += 1;
            if calls == 2 {
                // Asset was deleted in step 1; replace it with conflicting bytes so rollback
                // fails with TxError::Rollback(TxError::Conflict) and leaves the pending journal on disk.
                fs::write(root.join("assets/sprites/a.png"), [99])?;
                return Err(TxError::Hook("interrupted before sidecar delete".into()));
            }
            Ok(())
        })
        .unwrap_err();
    assert!(matches!(
        err,
        AssetFileError::Transaction(TxError::Rollback { ref source, .. })
            if matches!(source.as_ref(), TxError::Conflict(_))
    ));
    let trashed = trashed_assets(root).unwrap();
    assert_eq!(
        trashed.len(),
        1,
        "backup must be preserved on rollback conflict"
    );
    let backup_dir = ProjectWorkspaceLayout::new(root)
        .trash_dir()
        .join(&trashed[0].key);
    assert_eq!(fs::read(backup_dir.join("asset")).unwrap(), [21]);
    assert_eq!(
        fs::read(backup_dir.join("asset.meta")).unwrap(),
        original_meta
    );
    assert!(
        fs::read_dir(ProjectWorkspaceLayout::new(root).tx_dir())
            .unwrap()
            .any(|entry| {
                entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .ends_with(".journal")
            })
    );
}

#[test]
fn import_apply_distinguishes_pending_journal_recovery_from_disk_conflicts() {
    let temp = project();
    let root = temp.path();
    let path = "sprites/a.png";
    let mut draft = AssetImportDraft::load(root, path).unwrap();
    let tx_dir = ProjectWorkspaceLayout::new(root).tx_dir();
    fs::create_dir_all(&tx_dir).unwrap();
    fs::write(
        tx_dir.join("0193f100-2222-7000-8000-000000000099.journal"),
        b"pending",
    )
    .unwrap();
    let err = draft.apply().unwrap_err();
    assert!(
        matches!(err, AssetFileError::Transaction(ref tx) if tx.is_pending_recovery()),
        "expected pending recovery error, got {err:?}"
    );
    let message = err.to_string();
    assert!(
        message.contains("requires recovery"),
        "expected recovery guidance in '{message}'"
    );
    assert!(
        !message.contains("changed on disk"),
        "pending journal must not masquerade as disk change: '{message}'"
    );

    // Clear the pending journal and confirm a real disk change still yields Conflict.
    fs::remove_file(tx_dir.join("0193f100-2222-7000-8000-000000000099.journal")).unwrap();
    fs::write(root.join("assets/sprites/a.png"), [77]).unwrap();
    let disk_err = draft.apply().unwrap_err();
    assert!(matches!(disk_err, AssetFileError::Conflict(_)));
    assert!(disk_err.to_string().contains("changed on disk"));
}

#[test]
fn delete_blocks_entry_scene_referenced_by_editor_state_and_keeps_project_openable() {
    use crate::EditorProject;
    use nara_scene::authoring::SceneDocument;

    let temp = project();
    let root = temp.path();
    write_manifest(root, "assets");
    let scene_rel = "levels/intro.scene.ron";
    fs::create_dir_all(root.join("assets/levels")).unwrap();
    let doc = SceneDocument::new("0193f100-3333-7000-8000-000000000001".parse().unwrap());
    doc.write(root.join("assets").join(scene_rel)).unwrap();
    AssetImportDraft::load(root, scene_rel)
        .unwrap()
        .apply()
        .unwrap();

    let scene_vfs = VfsPath::new(scene_rel).unwrap();
    let mut editor_project = EditorProject::open(root).unwrap();
    editor_project
        .set_entry_scene(Some(scene_vfs.clone()))
        .unwrap();

    // Non-forced delete must reject because `.nara/local/editor-state.ron` references the scene.
    let hits = scan_asset_references(root, scene_rel).unwrap();
    assert_eq!(
        hits,
        vec![AssetReferenceHit {
            path: ProjectWorkspaceLayout::EDITOR_STATE_REL.into()
        }]
    );
    assert!(matches!(
        delete_project_asset(root, scene_rel, false),
        Err(AssetFileError::Referenced(found)) if found == hits
    ));

    // Reopening the project must still succeed with the intact entry scene.
    let reopened = EditorProject::open(root).unwrap();
    assert_eq!(reopened.entry_scene(), Some(&scene_vfs));

    // Even when `scene` is absent and only `scene_id` remains in editor-state.ron, deletion
    // must still be blocked by UUID match.
    let scene_id = AssetImportDraft::load(root, scene_rel).unwrap().meta().id();
    fs::write(
        ProjectWorkspaceLayout::new(root).editor_state(),
        format!("(scene_id: Some(\"{scene_id}\"))\n"),
    )
    .unwrap();
    assert!(matches!(
        delete_project_asset(root, scene_rel, false),
        Err(AssetFileError::Referenced(found)) if found == hits
    ));

    // Clearing the entry scene allows clean non-forced deletion.
    editor_project.set_entry_scene(None).unwrap();
    delete_project_asset(root, scene_rel, false).unwrap();
    assert!(!root.join("assets").join(scene_rel).exists());
}

#[test]
fn cutout_sidecars_survive_inspector_edits_and_reject_invalid_combinations() {
    let temp = project();
    let root = temp.path();
    let path = "sprites/a.png";
    let sidecar = root.join("assets/sprites/a.png.meta");
    let id = "0193a100-1111-7000-8000-000000000101";
    for codec in ["Bc7", "Astc4x4", "Etc2Rgba8"] {
        fs::write(&sidecar,format!(r#"AssetMeta(id:"{id}",importer:"nara.image",settings:(compression:{codec},mipmaps:true,alpha_cutoff:Some(137),alpha_edge_dilation:Some(3)))"#)).unwrap();
        let mut draft = AssetImportDraft::load(root, path).unwrap();
        let image = draft.image_mut().unwrap();
        assert_eq!(image.alpha_cutoff, Some(137));
        assert_eq!(image.alpha_edge_dilation, Some(3));
        image.filter = ImageFilter::Linear;
        draft.apply().unwrap();
        let loaded = AssetImportDraft::load(root, path).unwrap();
        assert_eq!(loaded.image(), draft.image());
        assert!(loaded.meta().settings_ron().contains(codec));
        let image = draft.image_mut().unwrap();
        image.premultiplied_alpha = true;
        assert!(image.validate().is_err());
        image.premultiplied_alpha = false;
        image.mipmaps = false;
        assert!(image.validate().is_err());
        image.mipmaps = true;
        image.compression = ImageCompression::Bc5;
        assert!(image.validate().is_err());
        image.compression = ImageCompression::Bc4;
        image.alpha_cutoff = None;
        image.alpha_edge_dilation = None;
        image.premultiplied_alpha = true;
        assert!(image.validate().is_err());
    }

    // Malformed field on a desktop codec must report the field error instead of blaming Bc7.
    fs::write(
        &sidecar,
        format!(
            r#"AssetMeta(id:"{id}",importer:"nara.image",settings:(compression:Bc7,mipmaps:"yes"))"#
        ),
    )
    .unwrap();
    let err = AssetImportDraft::load(root, path).unwrap_err().to_string();
    assert!(
        !err.contains("Bc7"),
        "error should blame mipmaps, not Bc7: {err}"
    );

    // Preserved Etc2Rgb8 must reject alpha_cutoff via draft.validate() and allow clear_mobile_compression().
    fs::write(
        &sidecar,
        format!(r#"AssetMeta(id:"{id}",importer:"nara.image",settings:(compression:Etc2Rgb8,mipmaps:true))"#),
    )
    .unwrap();
    let mut draft = AssetImportDraft::load(root, path).unwrap();
    draft.image_mut().unwrap().alpha_cutoff = Some(128);
    assert!(draft.validate().is_err());
    draft.clear_mobile_compression();
    assert!(draft.validate().is_ok());
    draft.apply().unwrap();
    assert!(draft.meta().settings_ron().contains("Auto"));
}
