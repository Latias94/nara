use nara_asset::{
    AssetMeta, ImportContext,
    cook::{ImportCache, host_import_target},
};
use nara_asset_authoring::transaction::TxError;
use nara_cook::{
    asset_ops::*,
    check::{CheckFixAction, apply_safe_fixes, check_project, plan_safe_fixes},
    diagnostics::Applicability,
    project::AuthoringSession,
};
use std::{
    fs,
    io::Write as _,
    path::Path,
    process::{Command, Stdio},
};

const ID: &str = "0193f100-2222-7000-8000-000000000011";
const META: &str = r#"// Original comment
AssetMeta(settings: (id: "nested", srgb: false), importer: "nara.raw", id: "0193f100-2222-7000-8000-000000000011")"#;
fn project() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("assets/a")).unwrap();
    fs::create_dir_all(root.join("assets/b")).unwrap();
    fs::write(
        root.join("nara.toml"),
        "[project]\nname='Game'\nversion='0.1.0'\n",
    )
    .unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='game'\nversion='0.1.0'\n",
    )
    .unwrap();
    dir
}
fn read_meta(root: &Path, path: &str) -> AssetMeta {
    AssetMeta::from_ron(fs::read_to_string(root.join(path)).unwrap()).unwrap()
}
#[test]
fn copy_and_move_preserve_settings_and_refuse_conflicts() {
    let dir = project();
    let root = dir.path();
    fs::write(root.join("assets/a/x.bin"), [0, 255]).unwrap();
    fs::write(root.join("assets/a/x.bin.meta"), META).unwrap();
    let mut cp = AssetCpRequest {
        src: "assets/a/x.bin".into(),
        dst: "assets/b/y.bin".into(),
        dry_run: true,
        overwrite: false,
    };
    let preview = asset_cp(root, &cp, &mut |_| panic!()).unwrap();
    assert!(!preview.applied && !root.join(".nara").exists());
    assert_eq!(fs::read_dir(root.join("assets/b")).unwrap().count(), 0);
    cp.dry_run = false;
    let report = asset_cp(root, &cp, &mut |_| Ok(())).unwrap();
    assert_eq!(preview.affected_paths, report.affected_paths);
    let copy = read_meta(root, "assets/b/y.bin.meta");
    assert_eq!(report.asset_id, Some(copy.id()));
    assert_ne!(copy.id().to_string(), ID);
    assert_eq!(&copy.id().to_string()[14..15], "7");
    assert_eq!(copy.importer(), "nara.raw");
    assert_eq!(
        copy.settings_ron(),
        read_meta(root, "assets/a/x.bin.meta").settings_ron()
    );
    assert!(asset_cp(root, &cp, &mut |_| panic!()).is_err());
    let mv = AssetMvRequest {
        src: cp.src,
        dst: cp.dst,
        dry_run: false,
        overwrite: false,
    };
    fs::remove_file(root.join(&mv.dst)).unwrap();
    assert!(asset_mv(root, &mv, &mut |_| panic!()).is_err());
    for path in ["assets/a/x.bin.meta", "../x", "src/x", "assets/../x"] {
        let bad = AssetMvRequest {
            dst: path.into(),
            ..mv.clone()
        };
        assert!(asset_mv(root, &bad, &mut |_| panic!()).is_err());
    }
    let mut mv = AssetMvRequest {
        overwrite: true,
        dry_run: true,
        ..mv
    };
    let plan = asset_mv(root, &mv, &mut |_| panic!()).unwrap();
    assert_eq!(plan.would_move.len(), 2);
    assert!(!root.join(&mv.dst).exists());
    mv.dry_run = false;
    assert!(asset_mv(root, &mv, &mut |_| Err(TxError::Hook("leased".into()))).is_err());
    assert_eq!(read_meta(root, "assets/b/y.bin.meta").id(), copy.id());
    let result = asset_mv(root, &mv, &mut |_| Ok(())).unwrap();
    assert_eq!(result.preserved_asset_id, plan.preserved_asset_id);
    assert_eq!(
        fs::read_to_string(root.join("assets/b/y.bin.meta")).unwrap(),
        META
    );
    assert_eq!(fs::read(root.join(&mv.dst)).unwrap(), [0, 255]);
    assert_eq!(fs::read_dir(root.join("assets/a")).unwrap().count(), 0);
}
#[test]
fn apply_create_update_and_invalid_proposal() {
    let dir = project();
    let root = dir.path();
    fs::write(root.join("assets/x.bin"), b"bytes").unwrap();
    let path = root.join("assets/x.bin.meta");
    let mut req = AssetApplyRequest {
        asset_path: "assets/x.bin".into(),
        meta_ron: META.into(),
        dry_run: true,
        overwrite: false,
    };
    let diff = asset_apply(root, &req, &mut |_| panic!())
        .unwrap()
        .meta_diff
        .unwrap();
    assert!(diff.before.is_none() && !path.exists() && !root.join(".nara").exists());
    req.dry_run = false;
    let id = asset_apply(root, &req, &mut |_| Ok(()))
        .unwrap()
        .asset_id
        .unwrap();
    assert_ne!(id.to_string(), ID);
    let before = fs::read_to_string(&path).unwrap();
    assert!(asset_apply(root, &req, &mut |_| panic!()).is_err());
    req.overwrite = true;
    req.meta_ron = "(invalid".into();
    assert!(asset_apply(root, &req, &mut |_| panic!()).is_err());
    req.meta_ron = META.replace("false", "true");
    req.dry_run = true;
    let diff = asset_apply(root, &req, &mut |_| panic!())
        .unwrap()
        .meta_diff
        .unwrap();
    assert_eq!(diff.before.unwrap(), before);
    assert_eq!(fs::read_to_string(&path).unwrap(), before);
    req.dry_run = false;
    assert_eq!(
        asset_apply(root, &req, &mut |_| Ok(())).unwrap().asset_id,
        Some(id)
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), diff.after);
    assert!(diff.after.contains("srgb: true"));
}
#[test]
fn safe_fixes_match_preview_and_arbitrate_once() {
    let dir = project();
    let root = dir.path();
    for p in ["assets/a/x.png", "assets/b/y.bin", "assets/manual.csv"] {
        fs::write(root.join(p), b"bytes").unwrap();
    }
    let preview = apply_safe_fixes(root, true, &mut |_| panic!(), &mut || false).unwrap();
    assert_eq!(preview.actions.len(), 2, "{preview:?}");
    assert!(!preview.applied && !root.join(".nara").exists());
    assert!(
        apply_safe_fixes(
            root,
            false,
            &mut |_| Err(TxError::Hook("leased".into())),
            &mut || false
        )
        .is_err()
    );
    assert!(
        preview
            .affected_paths
            .iter()
            .all(|p| !root.join(p).exists())
    );
    let mut calls = 0;
    let result = apply_safe_fixes(
        root,
        false,
        &mut |paths| {
            calls += 1;
            assert_eq!(paths, preview.affected_paths);
            Ok(())
        },
        &mut || false,
    )
    .unwrap();
    assert!(result.applied && calls == 1);
    for (a, b) in result.actions.iter().zip(preview.actions) {
        let CheckFixAction::CreateSidecar {
            path,
            asset_id,
            importer,
        } = a
        else {
            panic!()
        };
        assert!(
            matches!(b,CheckFixAction::CreateSidecar{path:p,importer:i,..} if p==*path && i==*importer)
        );
        let meta = read_meta(root, path);
        assert_eq!(meta.id(), *asset_id);
        assert_eq!(meta.importer(), importer);
    }
    assert!(!root.join("assets/manual.csv.meta").exists());
    assert!(plan_safe_fixes(root, &mut || false).unwrap().is_empty());
}
fn external_rename() -> tempfile::TempDir {
    let dir = project();
    let root = dir.path();
    fs::write(root.join("assets/a/x.bin"), b"original").unwrap();
    fs::write(root.join("assets/a/x.bin.meta"), META).unwrap();
    let meta = read_meta(root, "assets/a/x.bin.meta");
    let session = AuthoringSession::open(root).unwrap();
    ImportCache::new(root)
        .unwrap()
        .get_or_import_bundle(
            session.importers(),
            b"original",
            &ImportContext::new(&meta, &host_import_target()),
        )
        .unwrap();
    fs::rename(root.join("assets/a/x.bin"), root.join("assets/b/y.bin")).unwrap();
    dir
}
#[test]
fn nic1_is_only_advisory_even_for_unique_content() {
    let dir = external_rename();
    let root = dir.path();
    let diagnostics = check_project(root).unwrap();
    let hint = diagnostics
        .iter()
        .find(|d| d.code == "nara.assets.rename_detected")
        .unwrap_or_else(|| panic!("{diagnostics:?}"));
    assert_eq!(hint.applicability, Some(Applicability::MaybeIncorrect));
    assert_eq!(hint.asset_id.unwrap().to_string(), ID);
    let plan = plan_safe_fixes(root, &mut || false).unwrap();
    assert!(plan.is_empty());
    assert!(
        !nara_core::ProjectWorkspaceLayout::new(root)
            .tx_dir()
            .exists()
    );
    let result = apply_safe_fixes(root, false, &mut |_| panic!(), &mut || false).unwrap();
    assert_eq!(result.actions, plan);
    assert_eq!(
        fs::read_to_string(root.join("assets/a/x.bin.meta")).unwrap(),
        META
    );
    assert!(!root.join("assets/b/y.bin.meta").exists());
}
#[test]
fn ambiguous_or_unverified_rename_cannot_be_auto_fixed() {
    let dir = external_rename();
    let root = dir.path();
    let duplicate = root.join("assets/other.bin");
    fs::write(&duplicate, b"original").unwrap();
    let result = apply_safe_fixes(root, false, &mut |_| panic!(), &mut || false).unwrap();
    assert!(result.actions.is_empty());
    assert_eq!(
        result
            .diagnostics
            .iter()
            .filter(|d| d.code == "nara.assets.rename_detected"
                && d.applicability == Some(Applicability::MaybeIncorrect))
            .count(),
        2
    );
    fs::remove_file(duplicate).unwrap();
    fs::write(root.join("assets/b/y.bin"), b"different").unwrap();
    assert!(plan_safe_fixes(root, &mut || false).unwrap().is_empty());
    fs::write(root.join("assets/b/y.bin"), b"original").unwrap();
    for file in fs::read_dir(nara_core::ProjectWorkspaceLayout::new(root).import_cache_dir())
        .unwrap()
        .flatten()
    {
        if file.file_name().to_string_lossy().starts_with("bundle-") {
            fs::write(file.path(), b"NIC1").unwrap();
        }
    }
    assert!(plan_safe_fixes(root, &mut || false).unwrap().is_empty());
    assert!(!root.join("assets/b/y.bin.meta").exists());
}

#[test]
fn git_head_outweighs_scan_order_and_path_counts() {
    let dir = project();
    let root = dir.path();
    if Command::new("git").arg("--version").output().is_err() {
        return;
    }
    let git = |args: &[&str], input: &str| {
        let mut cmd = Command::new("git");
        cmd.current_dir(root)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for var in [
            "GIT_DIR",
            "GIT_INDEX_FILE",
            "GIT_WORK_TREE",
            "GIT_OBJECT_DIRECTORY",
            "GIT_COMMON_DIR",
        ] {
            cmd.env_remove(var);
        }
        let mut child = cmd.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    git(&["init", "-q"], "");
    fs::write(root.join("assets/z.bin"), b"original").unwrap();
    fs::write(root.join("assets/z.bin.meta"), META).unwrap();
    git(&["add", "assets"], "");
    let tree = git(&["write-tree"], "");
    let author = "Fixture <fixture@example.invalid> 1700000000 +0000";
    let object = format!("tree {tree}\nauthor {author}\ncommitter {author}\n\nfixture\n");
    let oid = git(&["hash-object", "-w", "-t", "commit", "--stdin"], &object);
    git(&["update-ref", "HEAD", &oid], "");
    for suffix in ["", ".meta"] {
        fs::copy(
            root.join(format!("assets/z.bin{suffix}")),
            root.join(format!("assets/a.bin{suffix}")),
        )
        .unwrap();
    }
    for suffix in ["", ".meta"] {
        fs::copy(
            root.join(format!("assets/z.bin{suffix}")),
            root.join(format!("assets/c.bin{suffix}")),
        )
        .unwrap();
    }
    fs::write(
        root.join("assets/world.scene.ron"),
        format!(r#"("{ID}", "assets/a.bin", "a.bin", "z.bin")"#),
    )
    .unwrap();
    let diagnostics = check_project(root).unwrap();
    let d = diagnostics
        .iter()
        .find(|d| d.code == "nara.assets.duplicate_asset_id")
        .unwrap_or_else(|| panic!("{diagnostics:?}"));
    assert_eq!(
        diagnostics
            .iter()
            .filter(|d| d.code == "nara.assets.duplicate_asset_id")
            .count(),
        1
    );
    assert!(d.message.contains("assets/c.bin"));
    assert_eq!(d.owner_path.as_deref(), Some("assets/z.bin"), "{d:?}");
    assert_eq!(d.path.as_deref(), Some("assets/a.bin"));
    assert!(d.message.contains("Git HEAD"));
    assert!(d.help.as_deref().unwrap().contains("fresh UUID"));
    assert!(
        d.notes
            .iter()
            .any(|s| s.contains(&format!("{ID}: 1")) && s.contains("'assets/a.bin': 2"))
    );
    assert!(
        d.suggested_command
            .as_ref()
            .unwrap()
            .contains("nara asset cp")
    );
    assert!(plan_safe_fixes(root, &mut || false).unwrap().is_empty());
}

#[test]
fn late_sidecar_creation_and_cancellation_leave_the_entire_plan_unapplied() {
    let dir = project();
    let root = dir.path();
    for path in ["assets/a/x.bin", "assets/b/y.bin"] {
        fs::write(root.join(path), b"input").unwrap();
    }
    let cancelled = std::cell::Cell::new(false);
    assert!(
        apply_safe_fixes(
            root,
            false,
            &mut |_| {
                cancelled.set(true);
                Ok(())
            },
            &mut || cancelled.get()
        )
        .is_err()
    );
    assert!(!root.join(".nara").exists());
    let winner = root.join("assets/b/y.bin.meta");
    let result = apply_safe_fixes(
        root,
        false,
        &mut |_| {
            fs::write(&winner, META)?;
            Ok(())
        },
        &mut || false,
    );
    assert!(result.is_err());
    assert_eq!(fs::read_to_string(winner).unwrap(), META);
    assert!(!root.join("assets/a/x.bin.meta").exists());
}

#[test]
fn historical_or_partial_cache_never_transfers_an_orphans_uuid() {
    for partial in [false, true] {
        let dir = external_rename();
        let root = dir.path();
        let old = root.join("assets/a/x.bin");
        let new = root.join("assets/b/y.bin");
        fs::rename(&new, &old).unwrap();
        if partial {
            fs::write(
                root.join("assets/second.bin.meta"),
                META.replace(ID, "0193f100-2222-7000-8000-000000000099"),
            )
            .unwrap();
            fs::write(root.join("assets/second.bin"), b"original").unwrap();
            fs::remove_file(root.join("assets/second.bin")).unwrap();
        } else {
            fs::write(&old, b"newer version").unwrap();
        }
        fs::remove_file(&old).unwrap();
        fs::write(&new, b"original").unwrap();
        let result = apply_safe_fixes(root, false, &mut |_| panic!(), &mut || false).unwrap();
        assert!(result.actions.is_empty());
        assert!(
            result
                .diagnostics
                .iter()
                .any(|d| d.code == "nara.assets.rename_detected"
                    && d.applicability == Some(Applicability::MaybeIncorrect))
        );
        assert!(!root.join("assets/b/y.bin.meta").exists());
        assert_eq!(
            fs::read_to_string(root.join("assets/a/x.bin.meta")).unwrap(),
            META
        );
    }
}
#[test]
fn orphan_appearing_under_write_lease_aborts_creation() {
    let dir = project();
    let root = dir.path();
    fs::write(root.join("assets/new.bin"), b"data").unwrap();
    let err = apply_safe_fixes(
        root,
        false,
        &mut |_| {
            fs::write(root.join("assets/old.bin.meta"), META)?;
            Ok(())
        },
        &mut || false,
    )
    .unwrap_err();
    assert!(
        err.to_string()
            .contains("project asset inventory changed before commit"),
        "{err}"
    );
    assert!(!root.join("assets/new.bin.meta").exists());
    assert!(root.join("assets/old.bin.meta").exists());
}
#[test]
fn configured_asset_root_is_a_complete_path_component() {
    let dir = project();
    let root = dir.path();
    fs::write(
        root.join("nara.toml"),
        "[project]\nname='Game'\nversion='0.1.0'\n[paths]\nassets='Content'\n",
    )
    .unwrap();
    fs::create_dir(root.join("Content")).unwrap();
    fs::write(root.join("Content/x.bin"), b"data").unwrap();
    fs::write(root.join("Content/x.bin.meta"), META).unwrap();
    let mut req = AssetCpRequest {
        src: "Content/x.bin".into(),
        dst: "Content/sub/y.bin".into(),
        dry_run: false,
        overwrite: false,
    };
    asset_cp(root, &req, &mut |_| Ok(())).unwrap();
    assert_eq!(fs::read(root.join(&req.dst)).unwrap(), b"data");
    for dst in ["Content2/y.bin", "assets/y.bin"] {
        req.dst = dst.into();
        assert!(asset_cp(root, &req, &mut |_| panic!()).is_err());
    }
}
#[test]
fn commented_settings_and_meta_share_a_guarded_apply_snapshot() {
    let dir = project();
    let root = dir.path();
    let asset = "assets/x.bin";
    let sidecar = root.join("assets/x.bin.meta");
    fs::write(root.join(asset), b"data").unwrap();
    fs::write(&sidecar, META).unwrap();
    fs::write(
        root.join("proposal.meta"),
        format!(" /* comment */\n{META}"),
    )
    .unwrap();
    fs::write(root.join("settings.ron"), "// comment\n(srgb:true)").unwrap();
    for settings in [
        META,
        "proposal.meta",
        "settings.ron",
        " /* outer /* nested */ */ // next\n (srgb: true)",
    ] {
        let proposal = prepare_apply_meta(root, asset, Some(settings)).unwrap();
        assert_eq!(AssetMeta::from_ron(proposal).unwrap().id().to_string(), ID);
    }
    for target in [root.join(asset), sidecar.clone()] {
        let result = asset_apply_settings_with_hooks(
            root,
            asset,
            Some("proposal.meta"),
            false,
            true,
            &mut |_| {
                fs::write(&target, b"user edit")?;
                Ok(())
            },
            &mut || panic!(),
        );
        assert!(
            matches!(result, Err(AssetOpError::Transaction(TxError::Conflict(_)))),
            "{result:?}"
        );
        assert_eq!(fs::read(&target).unwrap(), b"user edit");
    }
}

#[test]
fn rename_evidence_uses_the_verified_preset_even_without_a_host_cache() {
    let project = project();
    let root = project.path();
    fs::write(root.join("assets/a/x.bin"), b"original").unwrap();
    fs::write(root.join("assets/a/x.bin.meta"), META).unwrap();
    fs::write(root.join("nara.toml"),format!("[project]\nname='Game'\nversion='0.1.0'\n[delivery]\nassets=['{ID}']\n[delivery.presets.phone]\ntarget='host'\ntexture_profile='astc'\n")).unwrap();
    use nara_cook::delivery::{CookOptions, cook_project_with_options, default_importers};
    cook_project_with_options(
        root,
        nara_cook::process::ProjectTrust::Untrusted,
        CookOptions {
            preset: Some("phone".into()),
            ..Default::default()
        },
        default_importers().unwrap(),
        || false,
        |_| {},
    )
    .unwrap();
    fs::rename(root.join("assets/a/x.bin"), root.join("assets/b/y.bin")).unwrap();
    let diagnostics = check_project(root).unwrap();
    assert!(
        diagnostics
            .iter()
            .any(|d| d.code == "nara.assets.rename_detected"
                && d.asset_id == Some(ID.parse().unwrap())),
        "{diagnostics:?}"
    );
}
