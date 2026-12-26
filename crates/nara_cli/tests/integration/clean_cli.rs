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
fn clean_default_wipes_derived_preserves_local_and_run_and_dry_run_matches() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    populate_all_tiers(root);
    let layout = ProjectWorkspaceLayout::new(root);

    let dry = clean_json(root, &["--dry-run"]);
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
    assert!(!layout.run_dir().exists());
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

    // Once pending WALs are cleared, `--local` cleans both directories cleanly.
    fs::remove_file(layout.save_journal_pending()).unwrap();
    fs::remove_file(layout.tx_dir().join("tx-1.journal")).unwrap();
    write_bytes(&layout.tx_lock(), b"");
    let after = clean_json(root, &["--local"]);
    assert_eq!(after["skipped"], serde_json::json!([]));
    assert!(!layout.save_journal_dir().exists());
    assert!(!layout.tx_dir().exists());
    assert!(!layout.local_dir().exists());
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
    write_bytes(&shared.path().join("bundle-1.bin"), &[2; 128]);
    write_bytes(&gpu.path().join("demo-abcdef0123456789.nplc"), &[3; 96]);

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
    assert!(shared.path().join("bundle-1.bin").is_file());
    assert!(!gpu.path().join("demo-abcdef0123456789.nplc").exists());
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
    assert!(!shared.path().join("bundle-1.bin").exists());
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
