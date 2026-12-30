use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

use nara_core::{ProjectWorkspaceLayout, fs::SafeDir};
use serde_json::Value;

fn run_nara(project: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_nara"))
        .current_dir(project)
        .env("NARA_SHARED_CACHE_MODE", "off")
        .args(args)
        .output()
        .unwrap()
}

fn clean_json(project: &Path, args: &[&str]) -> Value {
    let mut full = vec!["clean", "--json"];
    full.extend_from_slice(args);
    let output = run_nara(project, &full);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stdout}\n{stderr}");
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["schema_version"], 1);
    assert_eq!(value["ok"], true);
    value
}

fn write_bytes(path: &Path, data: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, data).unwrap();
}

fn write_nic1_bundle(dir: &Path, hex_char: char, total_len: usize) -> std::path::PathBuf {
    let mut data = Vec::with_capacity(total_len);
    data.extend_from_slice(b"NIC1");
    data.resize(total_len, 0x2a);
    let path = dir.join(format!("bundle-{}.bin", hex_char.to_string().repeat(64)));
    write_bytes(&path, &data);
    path
}

fn write_nplc_cache(dir: &Path, name: &str, total_len: usize) -> std::path::PathBuf {
    let mut data = Vec::with_capacity(total_len);
    data.extend_from_slice(b"NPLC\x01\0\0\0");
    data.resize(total_len, 0x3b);
    let path = dir.join(name);
    write_bytes(&path, &data);
    path
}

fn populate_all_tiers(root: &Path) {
    let layout = ProjectWorkspaceLayout::new(root);
    write_bytes(&layout.import_cache_dir().join("bundle-a.bin"), &[1; 100]);
    write_bytes(&layout.cook_archive(), &[2; 200]);
    write_bytes(&layout.cook_packs_dir().join("boot.npak"), &[3; 50]);
    write_bytes(&layout.authoring_schema_cache(), b"{}");
    write_bytes(&layout.tool_describe_cache(), b"{}");
    write_bytes(
        &layout.rebuild_generation_dir(1).join("game.bin"),
        &[4; 120],
    );
    write_bytes(
        &layout.rebuild_generation_dir(2).join("game.bin"),
        &[5; 130],
    );

    write_bytes(&layout.editor_layout(), b"{}");
    write_bytes(&layout.editor_state(), b"()");
    write_bytes(&layout.autosave_dir().join("draft.scene.ron"), b"draft");
    write_bytes(&layout.trash_dir().join("old/asset"), &[6; 80]);
    write_bytes(&layout.save_journal_pending(), b"pending");
    write_bytes(&layout.tx_dir().join("tx-1.journal"), b"wal");

    write_bytes(&layout.tools_lock(), b"");
    write_bytes(&layout.bake_lighting_lock(), b"");
    write_bytes(&layout.session_state(), b"{}");
    write_bytes(&layout.run_dir().join("mcp-play-old/bin"), &[7; 40]);
}

#[test]
fn clean_waits_for_session_staging_and_preserves_the_root_lock() {
    use nara_project::dev_session::rebuild::CleanupGuard;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let layout = ProjectWorkspaceLayout::new(root);
    let lock = layout.state_dir().join("session-cleanup.lock");
    let rebuild = layout.rebuild_generation_dir(1).join("game.bin");
    let play = layout.run_dir().join("mcp-play-new/game.bin");
    let scopes = [&[][..], &["--rebuild"], &["--run"], &["--all"]];
    write_bytes(&lock, b"persistent");
    let guard = CleanupGuard::acquire(root).unwrap();
    // Staging has created both directories but has not acquired either .active lease.
    write_bytes(&rebuild, b"building");
    write_bytes(&play, b"starting");
    std::thread::scope(|scope| {
        for args in scopes {
            scope.spawn(move || {
                let mut command = vec!["clean", "--json"];
                command.extend_from_slice(args);
                let output = run_nara(root, &command);
                assert!(!output.status.success(), "{command:?}");
                let report: Value = serde_json::from_slice(&output.stdout).unwrap();
                assert!(
                    report
                        .to_string()
                        .contains("timed out waiting for file lock"),
                    "{report}"
                );
            });
        }
    });
    assert!(rebuild.exists() && play.exists());
    drop(guard);

    for args in scopes {
        write_bytes(&rebuild, b"stale");
        write_bytes(&play, b"stale");
        clean_json(root, args);
        assert_eq!(rebuild.exists(), args == ["--run"]);
        assert_eq!(
            play.exists(),
            !args.contains(&"--run") && !args.contains(&"--all")
        );
        assert_eq!(fs::read(&lock).unwrap(), b"persistent");
    }
}

#[test]
fn clean_default_wipes_derived_preserves_local_and_run_and_dry_run_matches() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    populate_all_tiers(root);
    let layout = ProjectWorkspaceLayout::new(root);

    for scope in ["--rebuild", "--run", "--all"] {
        let estimate = clean_json(root, &[scope, "--dry-run"]);
        assert_eq!(estimate["uncoordinated_estimate"], true);
        assert!(!layout.state_dir().join("session-cleanup.lock").exists());
    }
    let dry = clean_json(root, &["--dry-run"]);
    assert!(!layout.state_dir().join("session-cleanup.lock").exists());
    assert_eq!(dry["dry_run"], true);
    assert_eq!(dry["applied"], false);
    assert_eq!(dry["scopes"], serde_json::json!(["derived"]));
    let expected_bytes = dry["reclaimed_bytes"].as_u64().unwrap();
    let expected_files = dry["reclaimed_files"].as_u64().unwrap();
    assert_eq!(expected_bytes, 100 + 200 + 50 + 2 + 2 + 120 + 130);
    assert_eq!(expected_files, 7);
    // Dry run must delete nothing.
    assert!(layout.cook_archive().is_file());
    assert!(layout.import_cache_dir().join("bundle-a.bin").is_file());

    let real = clean_json(root, &[]);
    assert_eq!(real["dry_run"], false);
    assert_eq!(real["applied"], true);
    assert_eq!(real["reclaimed_bytes"], expected_bytes);
    assert_eq!(real["reclaimed_files"], expected_files);
    assert_eq!(real["skipped"], serde_json::json!([]));

    // Derived tier is gone; local and run tiers are intact.
    assert!(!layout.derived_dir().exists());
    assert!(layout.editor_layout().is_file());
    assert!(layout.editor_state().is_file());
    assert!(layout.autosave_dir().join("draft.scene.ron").is_file());
    assert!(layout.trash_dir().join("old/asset").is_file());
    assert!(layout.save_journal_pending().is_file());
    assert!(layout.tx_dir().join("tx-1.journal").is_file());
    assert!(layout.session_state().is_file());
}

#[test]
fn clean_trash_and_all_preserve_local_settings_and_os_caches() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let shared = tempfile::tempdir().unwrap();
    let gpu = tempfile::tempdir().unwrap();
    write_bytes(&shared.path().join("bundle-shared.bin"), &[9; 64]);
    write_bytes(&gpu.path().join("app-1234.nplc"), &[8; 32]);
    populate_all_tiers(root);
    let layout = ProjectWorkspaceLayout::new(root);

    let trash_only = clean_json(root, &["--trash"]);
    assert_eq!(trash_only["reclaimed_bytes"], 80);
    assert!(!layout.trash_dir().exists());
    assert!(layout.cook_archive().is_file());
    assert!(layout.editor_layout().is_file());

    // Re-seed trash and run --all with OS cache env vars set; --all must NOT wipe OS caches or local settings.
    write_bytes(&layout.trash_dir().join("old2/asset"), &[6; 25]);
    let output = Command::new(env!("CARGO_BIN_EXE_nara"))
        .current_dir(root)
        .env("NARA_SHARED_CACHE_DIR", shared.path())
        .env("NARA_PIPELINE_CACHE_DIR", gpu.path())
        .args(["clean", "--all", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["ok"], true);
    assert!(!layout.derived_dir().exists());
    assert!(!layout.trash_dir().exists());
    // Stable coordination lockfiles in `.nara/run/locks` stay in place, while transient run files
    // and stale `mcp-play-*` staging dirs are removed.
    assert!(layout.tools_lock().is_file());
    assert!(layout.bake_lighting_lock().is_file());
    assert!(!layout.session_state().exists());
    assert!(!layout.run_dir().join("mcp-play-old").exists());
    // Local settings, autosave, and WALs are preserved by --all.
    assert!(layout.editor_layout().is_file());
    assert!(layout.editor_state().is_file());
    assert!(layout.autosave_dir().join("draft.scene.ron").is_file());
    assert!(layout.save_journal_pending().is_file());
    assert!(layout.tx_dir().join("tx-1.journal").is_file());
    // OS-level caches are preserved by --all.
    assert!(shared.path().join("bundle-shared.bin").is_file());
    assert!(gpu.path().join("app-1234.nplc").is_file());
}

#[test]
fn clean_local_always_protects_pending_save_journal_and_tx_wals() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    populate_all_tiers(root);
    let layout = ProjectWorkspaceLayout::new(root);

    let report = clean_json(root, &["--local"]);
    assert_eq!(report["receipt"]["needs_recovery"], true);
    assert_eq!(report["receipt"]["next_command"], "nara asset recover");
    assert_eq!(report["receipt"]["retry_safe"], false);
    assert!(!layout.editor_layout().exists());
    assert!(!layout.editor_state().exists());
    assert!(!layout.autosave_dir().exists());
    assert!(!layout.trash_dir().exists());
    // Pending WALs MUST survive `--local` and be reported in `skipped`.
    assert!(layout.save_journal_pending().is_file());
    assert!(layout.tx_dir().join("tx-1.journal").is_file());
    let skipped = report["skipped"].as_array().unwrap();
    assert!(skipped.iter().any(|entry| {
        entry["path"] == ProjectWorkspaceLayout::SAVE_JOURNAL_REL
            && entry["reason"] == "pending_wal"
    }));
    assert!(skipped.iter().any(|entry| {
        entry["path"] == ProjectWorkspaceLayout::TX_REL && entry["reason"] == "pending_wal"
    }));

    // Once pending WALs are cleared, `--local` cleans save-journal cleanly while keeping
    // the stable `tx.lock` coordination file (and its ancestor directory) intact.
    fs::remove_file(layout.save_journal_pending()).unwrap();
    fs::remove_file(layout.tx_dir().join("tx-1.journal")).unwrap();
    write_bytes(&layout.tx_lock(), b"");
    let after = clean_json(root, &["--local"]);
    assert_eq!(after["skipped"], serde_json::json!([]));
    assert!(!layout.save_journal_dir().exists());
    assert!(layout.tx_lock().is_file());
}

#[test]
fn clean_protects_every_active_lock_and_leased_rebuild_generation() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    populate_all_tiers(root);
    let layout = ProjectWorkspaceLayout::new(root);

    let safe_root = SafeDir::open_canonical_root(root).unwrap();
    let cook_lock = safe_root
        .ensure_nested_dir(ProjectWorkspaceLayout::COOK_COMPONENTS)
        .unwrap()
        .lock_file(ProjectWorkspaceLayout::COOK_LOCK_FILE)
        .unwrap();
    cook_lock.try_lock().unwrap();

    let gc_lock = safe_root
        .ensure_nested_dir(ProjectWorkspaceLayout::IMPORT_CACHE_COMPONENTS)
        .unwrap()
        .lock_file(ProjectWorkspaceLayout::IMPORT_CACHE_GC_LOCK_FILE)
        .unwrap();
    gc_lock.try_lock().unwrap();

    let locks_dir = safe_root
        .ensure_nested_dir(ProjectWorkspaceLayout::LOCKS_COMPONENTS)
        .unwrap();
    let tools_lock = locks_dir
        .lock_file(ProjectWorkspaceLayout::TOOLS_LOCK_FILE)
        .unwrap();
    tools_lock.try_lock().unwrap();
    let bake_lock = locks_dir
        .lock_file(ProjectWorkspaceLayout::BAKE_LIGHTING_LOCK_FILE)
        .unwrap();
    bake_lock.try_lock().unwrap();

    let session_lock = safe_root
        .ensure_nested_dir(ProjectWorkspaceLayout::SESSION_COMPONENTS)
        .unwrap()
        .lock_file(ProjectWorkspaceLayout::SESSION_LOCK_FILE)
        .unwrap();
    session_lock.try_lock().unwrap();

    let tx_lock = safe_root
        .ensure_nested_dir(ProjectWorkspaceLayout::TX_COMPONENTS)
        .unwrap()
        .lock_file(ProjectWorkspaceLayout::TX_LOCK_FILE)
        .unwrap();
    tx_lock.try_lock().unwrap();

    let gen1_lease = safe_root
        .ensure_nested_dir(ProjectWorkspaceLayout::REBUILD_COMPONENTS)
        .unwrap()
        .ensure_dir("gen-1")
        .unwrap()
        .lock_file(".active")
        .unwrap();
    gen1_lease.try_lock().unwrap();

    // Remove tx journal so tx protection is exercised specifically via tx.lock.
    fs::remove_file(layout.tx_dir().join("tx-1.journal")).unwrap();

    let report = clean_json(root, &["--all", "--local"]);
    let skipped = report["skipped"].as_array().unwrap();
    for expected_path in [
        ProjectWorkspaceLayout::COOK_DIR_REL,
        ProjectWorkspaceLayout::IMPORT_CACHE_REL,
        ProjectWorkspaceLayout::TOOLS_DIR_REL,
        ".nara/derived/rebuild/gen-1",
        ".nara/run/locks/tools.lock",
        ".nara/run/locks/bake-lighting.lock",
        ProjectWorkspaceLayout::SESSION_REL,
        ProjectWorkspaceLayout::TX_REL,
    ] {
        assert!(
            skipped.iter().any(|entry| {
                entry["path"] == expected_path && entry["reason"] == "active_lock"
            }),
            "missing active_lock skip for {expected_path}: {skipped:?}"
        );
    }

    // Locked items survive; unlocked items (schema, gen-2, mcp-play-old, trash) are removed.
    assert!(layout.cook_archive().is_file());
    assert!(layout.import_cache_dir().join("bundle-a.bin").is_file());
    assert!(layout.tool_describe_cache().is_file());
    assert!(layout.rebuild_generation_dir(1).join("game.bin").is_file());
    assert!(!layout.rebuild_generation_dir(2).exists());
    assert!(!layout.schema_dir().exists());
    assert!(layout.session_state().is_file());
    assert!(!layout.run_dir().join("mcp-play-old").exists());
    assert!(!layout.trash_dir().exists());

    drop((
        cook_lock,
        gc_lock,
        tools_lock,
        bake_lock,
        session_lock,
        tx_lock,
        gen1_lease,
    ));
}

#[test]
fn clean_shared_and_gpu_caches_use_isolated_env_dirs_and_respect_gc_lock() {
    let project = tempfile::tempdir().unwrap();
    let shared = tempfile::tempdir().unwrap();
    let gpu = tempfile::tempdir().unwrap();
    let layout = ProjectWorkspaceLayout::new(project.path());
    write_bytes(&layout.cook_archive(), &[1; 50]);
    let nic1_bundle = write_nic1_bundle(shared.path(), 'a', 128);
    let nplc_file = write_nplc_cache(gpu.path(), "demo-abcdef0123456789.nplc", 96);

    // Hold `.gc.lock` in shared DDC: `--shared-cache` skips safely, while `--gpu-cache` cleans.
    let shared_dir = SafeDir::open_canonical_root(shared.path()).unwrap();
    let gc_lock = shared_dir
        .lock_file(ProjectWorkspaceLayout::IMPORT_CACHE_GC_LOCK_FILE)
        .unwrap();
    gc_lock.try_lock().unwrap();

    let locked_out = Command::new(env!("CARGO_BIN_EXE_nara"))
        .current_dir(project.path())
        .env("NARA_SHARED_CACHE_DIR", shared.path())
        .env("NARA_PIPELINE_CACHE_DIR", gpu.path())
        .args(["clean", "--shared-cache", "--gpu-cache", "--json"])
        .output()
        .unwrap();
    assert!(locked_out.status.success());
    let locked_report: Value = serde_json::from_slice(&locked_out.stdout).unwrap();
    assert_eq!(locked_report["reclaimed_bytes"], 96);
    assert!(
        locked_report["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["scope"] == "shared-cache" && e["reason"] == "active_lock")
    );
    assert!(nic1_bundle.is_file());
    assert!(!nplc_file.exists());
    // Project `.nara/derived` was NOT requested so it remains untouched.
    assert!(layout.cook_archive().is_file());

    drop(gc_lock);

    let unlocked_out = Command::new(env!("CARGO_BIN_EXE_nara"))
        .current_dir(project.path())
        .env("NARA_SHARED_CACHE_DIR", shared.path())
        .args(["clean", "--shared-cache", "--json"])
        .output()
        .unwrap();
    assert!(unlocked_out.status.success());
    let unlocked_report: Value = serde_json::from_slice(&unlocked_out.stdout).unwrap();
    assert_eq!(unlocked_report["reclaimed_bytes"], 128);
    assert_eq!(unlocked_report["skipped"], serde_json::json!([]));
    assert!(!nic1_bundle.exists());
    // `.gc.lock` stays in place so waiting processes never lock an unlinked inode.
    assert!(
        shared
            .path()
            .join(ProjectWorkspaceLayout::IMPORT_CACHE_GC_LOCK_FILE)
            .is_file()
    );
}

#[test]
fn clean_os_caches_only_remove_nara_owned_artifacts_in_mixed_directories() {
    let project = tempfile::tempdir().unwrap();
    let mixed = tempfile::tempdir().unwrap();
    let dir = mixed.path();

    // Seed both NIC1 and NPLC artifacts alongside unrelated files and subdirectories in the
    // exact same OS cache directory.
    let nic1_bundle = write_nic1_bundle(dir, '1', 128);
    let nic1_staging = dir.join(format!(".nara-cache-{}", "b".repeat(32)));
    write_bytes(&nic1_staging, &[0; 32]);
    let fake_nic1 = dir.join(format!("bundle-{}.bin", "f".repeat(64)));
    write_bytes(&fake_nic1, b"NOT_NIC1_USER_DATA");
    let gc_lock = dir.join(ProjectWorkspaceLayout::IMPORT_CACHE_GC_LOCK_FILE);
    write_bytes(&gc_lock, b"");

    let nplc_file = write_nplc_cache(dir, "demo-0123456789abcdef.nplc", 96);
    let safe_stage = dir.join(format!(".stage-{}", "c".repeat(32)));
    write_bytes(&safe_stage, &[0; 24]);
    let nplc_tmp = dir.join("demo-0123456789abcdef.nplc.tmp");
    write_bytes(&nplc_tmp, b"partial");
    let atomic_tmp = write_nplc_cache(dir, "1234abcd.tmp", 16);
    let fake_nplc = dir.join("other-tool.nplc");
    write_bytes(&fake_nplc, b"FOREIGN_BINARY_DATA");
    let foreign_tmp = dir.join("deadbeef.tmp");
    write_bytes(&foreign_tmp, b"OTHER_APP_TMP");

    let user_file = dir.join("notes.txt");
    write_bytes(&user_file, b"keep my notes");
    let nested_dir = dir.join("other-tool");
    let nested_nic1 = write_nic1_bundle(&nested_dir, '2', 64);
    let nested_nplc = write_nplc_cache(&nested_dir, "nested-0123456789abcdef.nplc", 64);
    let nested_user = nested_dir.join("keep.dat");
    write_bytes(&nested_user, b"nested payload");

    // 1. `--shared-cache` removes ONLY NIC1 bundle + `.nara-cache-*` staging, preserving
    //    `.gc.lock`, NPLC files, fake NIC1 files, unknown files, and all subdirectories.
    let shared_out = Command::new(env!("CARGO_BIN_EXE_nara"))
        .current_dir(project.path())
        .env("NARA_SHARED_CACHE_DIR", dir)
        .env("NARA_PIPELINE_CACHE_DIR", dir)
        .args(["clean", "--shared-cache", "--json"])
        .output()
        .unwrap();
    assert!(shared_out.status.success());
    let shared_report: Value = serde_json::from_slice(&shared_out.stdout).unwrap();
    assert_eq!(shared_report["ok"], true);
    assert_eq!(shared_report["reclaimed_files"], 2);
    assert_eq!(shared_report["reclaimed_bytes"], 128 + 32);
    assert!(!nic1_bundle.exists());
    assert!(!nic1_staging.exists());
    assert!(gc_lock.is_file());
    assert!(fake_nic1.is_file());
    assert!(nplc_file.is_file());
    assert!(safe_stage.is_file());
    assert!(nplc_tmp.is_file());
    assert!(atomic_tmp.is_file());
    assert!(fake_nplc.is_file());
    assert!(foreign_tmp.is_file());
    assert!(user_file.is_file());
    assert!(nested_nic1.is_file());
    assert!(nested_nplc.is_file());
    assert!(nested_user.is_file());

    // Re-seed NIC1 bundle to prove `--gpu-cache` also leaves NIC1 files completely untouched.
    let nic1_again = write_nic1_bundle(dir, '3', 80);

    // 2. `--gpu-cache` removes ONLY verified NPLC + NPLC staging files, preserving NIC1,
    //    `.gc.lock`, fake `.nplc`, foreign `.tmp`, unknown files, and all subdirectories.
    let gpu_out = Command::new(env!("CARGO_BIN_EXE_nara"))
        .current_dir(project.path())
        .env("NARA_SHARED_CACHE_DIR", dir)
        .env("NARA_PIPELINE_CACHE_DIR", dir)
        .args(["clean", "--gpu-cache", "--json"])
        .output()
        .unwrap();
    assert!(gpu_out.status.success());
    let gpu_report: Value = serde_json::from_slice(&gpu_out.stdout).unwrap();
    assert_eq!(gpu_report["ok"], true);
    assert_eq!(gpu_report["reclaimed_files"], 4);
    assert_eq!(gpu_report["reclaimed_bytes"], 96 + 24 + 7 + 16);
    assert!(!nplc_file.exists());
    assert!(!safe_stage.exists());
    assert!(!nplc_tmp.exists());
    assert!(!atomic_tmp.exists());
    assert!(nic1_again.is_file());
    assert!(gc_lock.is_file());
    assert!(fake_nic1.is_file());
    assert!(fake_nplc.is_file());
    assert!(foreign_tmp.is_file());
    assert!(user_file.is_file());
    assert!(nested_nic1.is_file());
    assert!(nested_nplc.is_file());
    assert!(nested_user.is_file());
}

#[test]
fn clean_never_unlinks_stable_coordination_lockfiles() {
    let tmp = tempfile::tempdir().unwrap();
    let shared = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let layout = ProjectWorkspaceLayout::new(root);

    // Seed every stable coordination lockfile alongside disposable data in its directory.
    write_bytes(&layout.cook_lock(), b"");
    write_bytes(&layout.cook_archive(), &[1; 100]);
    write_bytes(&layout.import_cache_gc_lock(), b"");
    let l1_bundle = write_nic1_bundle(&layout.import_cache_dir(), 'a', 80);
    write_bytes(&layout.session_lock(), b"");
    write_bytes(&layout.session_client_lock(), b"");
    write_bytes(&layout.session_state(), b"{}");
    write_bytes(&layout.tools_lock(), b"");
    write_bytes(&layout.bake_lighting_lock(), b"");
    let doc_lock = layout.document_lock(0x12ab);
    write_bytes(&doc_lock, b"");
    let journal_lock = layout.save_journal_dir().join("transaction.lock");
    write_bytes(&journal_lock, b"");
    let journal_backup = layout.save_journal_dir().join("backup-0.tmp");
    write_bytes(&journal_backup, b"stale backup");
    write_bytes(&layout.tx_lock(), b"");
    let shared_gc_lock = shared
        .path()
        .join(ProjectWorkspaceLayout::IMPORT_CACHE_GC_LOCK_FILE);
    write_bytes(&shared_gc_lock, b"");
    let shared_bundle = write_nic1_bundle(shared.path(), 'b', 64);

    // Dry run and real run must match and report zero skips.
    let dry_out = Command::new(env!("CARGO_BIN_EXE_nara"))
        .current_dir(root)
        .env("NARA_SHARED_CACHE_DIR", shared.path())
        .args([
            "clean",
            "--all",
            "--local",
            "--shared-cache",
            "--dry-run",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(dry_out.status.success());
    let dry: Value = serde_json::from_slice(&dry_out.stdout).unwrap();
    assert_eq!(dry["skipped"], serde_json::json!([]));

    let real_out = Command::new(env!("CARGO_BIN_EXE_nara"))
        .current_dir(root)
        .env("NARA_SHARED_CACHE_DIR", shared.path())
        .args(["clean", "--all", "--local", "--shared-cache", "--json"])
        .output()
        .unwrap();
    assert!(real_out.status.success());
    let real: Value = serde_json::from_slice(&real_out.stdout).unwrap();
    assert_eq!(real["skipped"], serde_json::json!([]));
    assert_eq!(real["reclaimed_bytes"], dry["reclaimed_bytes"]);
    assert_eq!(real["reclaimed_files"], dry["reclaimed_files"]);
    assert_eq!(real["reclaimed_files"], 5);
    assert_eq!(real["reclaimed_bytes"], 100 + 80 + 2 + 12 + 64);

    // All disposable payload files are cleaned.
    assert!(!layout.cook_archive().exists());
    assert!(!l1_bundle.exists());
    assert!(!layout.session_state().exists());
    assert!(!journal_backup.exists());
    assert!(!shared_bundle.exists());

    // Every stable coordination lockfile remains in place.
    for lock_path in [
        layout.cook_lock(),
        layout.import_cache_gc_lock(),
        layout.session_lock(),
        layout.session_client_lock(),
        layout.tools_lock(),
        layout.bake_lighting_lock(),
        doc_lock,
        journal_lock,
        layout.tx_lock(),
        shared_gc_lock,
    ] {
        assert!(
            lock_path.is_file(),
            "coordination lockfile must never be unlinked: {}",
            lock_path.display()
        );
    }

    // Running clean a second time reports nothing left to clean and zero skips.
    let second_out = Command::new(env!("CARGO_BIN_EXE_nara"))
        .current_dir(root)
        .env("NARA_SHARED_CACHE_DIR", shared.path())
        .args(["clean", "--all", "--local", "--shared-cache", "--json"])
        .output()
        .unwrap();
    assert!(second_out.status.success());
    let second: Value = serde_json::from_slice(&second_out.stdout).unwrap();
    assert_eq!(second["reclaimed_files"], 0);
    assert_eq!(second["reclaimed_bytes"], 0);
    assert_eq!(second["cleaned"], serde_json::json!([]));
    assert_eq!(second["skipped"], serde_json::json!([]));
}

#[test]
fn clean_skips_actively_leased_mcp_play_dir_and_removes_stale_ones() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let layout = ProjectWorkspaceLayout::new(root);

    let live_dir = layout.run_dir().join("mcp-play-live");
    let stale_leased_dir = layout.run_dir().join("mcp-play-stale-leased");
    let stale_bare_dir = layout.run_dir().join("mcp-play-stale-bare");
    write_bytes(&live_dir.join("game.bin"), &[1; 90]);
    write_bytes(&stale_leased_dir.join("game.bin"), &[2; 50]);
    write_bytes(&stale_leased_dir.join(".active"), b"");
    write_bytes(&stale_bare_dir.join("game.bin"), &[3; 40]);

    let safe_root = SafeDir::open_canonical_root(root).unwrap();
    let live_lease = safe_root
        .ensure_nested_dir(ProjectWorkspaceLayout::RUN_COMPONENTS)
        .unwrap()
        .ensure_dir("mcp-play-live")
        .unwrap()
        .lock_file(".active")
        .unwrap();
    live_lease.try_lock().unwrap();

    // `nara clean --run` skips the actively leased staging dir and removes both stale dirs.
    let run_report = clean_json(root, &["--run"]);
    assert!(
        run_report["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| {
                entry["path"] == ".nara/run/mcp-play-live" && entry["reason"] == "active_lock"
            }),
        "{run_report}"
    );
    assert!(live_dir.join("game.bin").is_file());
    assert!(live_dir.join(".active").is_file());
    assert!(!stale_leased_dir.exists());
    assert!(!stale_bare_dir.exists());

    // `nara clean --all` also preserves the actively leased staging dir.
    write_bytes(&stale_leased_dir.join("game.bin"), &[4; 30]);
    write_bytes(&stale_leased_dir.join(".active"), b"");
    let all_report = clean_json(root, &["--all"]);
    assert!(
        all_report["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| {
                entry["path"] == ".nara/run/mcp-play-live" && entry["reason"] == "active_lock"
            }),
        "{all_report}"
    );
    assert!(live_dir.join("game.bin").is_file());
    assert!(!stale_leased_dir.exists());

    // Once the lease is released, `nara clean --run` cleans the now-stale staging dir.
    drop(live_lease);
    let after = clean_json(root, &["--run"]);
    assert_eq!(after["skipped"], serde_json::json!([]));
    assert!(!live_dir.exists());
}

#[test]
fn clean_is_discoverable_via_help_and_find() {
    let tmp = tempfile::tempdir().unwrap();
    let help = run_nara(tmp.path(), &["help", "clean"]);
    assert!(help.status.success());
    let help_text = String::from_utf8_lossy(&help.stdout);
    assert!(help_text.contains("nara clean"), "{help_text}");
    assert!(help_text.contains("--shared-cache"), "{help_text}");
    assert!(help_text.contains("--gpu-cache"), "{help_text}");

    let found = run_nara(tmp.path(), &["find", "clean", "--json"]);
    assert!(found.status.success());
    let report: Value = serde_json::from_slice(&found.stdout).unwrap();
    let items = report["items"].as_array().unwrap();
    assert!(
        items
            .iter()
            .any(|item| item["name"] == "clean" || item["command"] == "nara clean"),
        "{report}"
    );
}

#[cfg(unix)]
#[test]
fn clean_never_follows_symlinks_outside_project_root() {
    let project = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let sentinel = outside.path().join("important.txt");
    fs::write(&sentinel, b"keep me").unwrap();

    let layout = ProjectWorkspaceLayout::new(project.path());
    fs::create_dir_all(layout.derived_dir()).unwrap();
    std::os::unix::fs::symlink(outside.path(), layout.cook_dir()).unwrap();

    let report = clean_json(project.path(), &[]);
    assert!(sentinel.is_file());
    assert_eq!(fs::read(&sentinel).unwrap(), b"keep me");
    assert!(
        report["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["reason"] == "symlink"),
        "{report}"
    );
}

#[test]
fn a_late_clean_error_retains_completed_removals() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path();
    let layout = ProjectWorkspaceLayout::new(project);
    write_bytes(&layout.import_cache_dir().join("data"), b"removed");
    fs::create_dir_all(
        layout
            .cook_archive()
            .parent()
            .unwrap()
            .join(ProjectWorkspaceLayout::COOK_LOCK_FILE),
    )
    .unwrap();
    let out = run_nara(project, &["clean", "--cache", "--cook", "--json"]);
    let data: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(!out.status.success(), "{data}");
    assert_eq!(data["reclaimed_files"], 1);
    assert_eq!(data["receipt"]["applied"], true);
    assert_eq!(data["receipt"]["retry_safe"], false);
}

#[test]
fn pending_wal_alone_requires_recovery_without_claiming_removals() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path();
    let journal = ProjectWorkspaceLayout::new(project)
        .tx_dir()
        .join("pending.journal");
    write_bytes(&journal, b"pending");
    let report = clean_json(project, &["--local"]);
    assert!(journal.exists());
    let receipt = &report["receipt"];
    assert_eq!(receipt["applied"], false);
    assert_eq!(receipt["needs_recovery"], true);
    assert_eq!(receipt["next_command"], "nara asset recover");
    assert_eq!(receipt["retry_safe"], false);
}
