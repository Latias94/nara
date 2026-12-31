use super::*;

#[test]
fn wave_102a_asset_ops_codegen_and_check_fix_work_end_to_end() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    project(root, "");
    fs::create_dir_all(root.join("assets/a")).unwrap();
    let png = nara_asset::image::encode_rgba8_png(2, 2, &[255; 16]).unwrap();
    fs::write(root.join("assets/a/hero.png"), &png).unwrap();
    const HERO_ID: &str = "0193f100-2222-7000-8000-000000000042";
    fs::write(
        root.join("assets/a/hero.png.meta"),
        format!(
            r#"AssetMeta(id: "{HERO_ID}", importer: "nara.image", settings: (color_space: Srgb))"#
        ),
    )
    .unwrap();

    // 1. `asset mv --dry-run` leaves disk untouched and reports preserved ID.
    let before = directory_contents(root);
    let out = cli(root)
        .args([
            "asset",
            "mv",
            "assets/a/hero.png",
            "assets/b/hero.png",
            "--dry-run",
            "--json",
        ])
        .bounded_output();
    let dry = payload(&out, true);
    assert_eq!(dry["applied"], false);
    assert_eq!(dry["preserved_asset_id"], HERO_ID);
    assert!(dry["receipt"]["transaction_id"].is_null());
    assert_eq!(directory_contents(root), before);

    // 2. Real `asset mv` preserves UUID and moves both files atomically.
    let out = cli(root)
        .args([
            "asset",
            "mv",
            "assets/a/hero.png",
            "assets/b/hero.png",
            "--json",
        ])
        .bounded_output();
    let moved = payload(&out, true);
    assert_eq!(moved["applied"], true);
    assert_eq!(moved["receipt"]["applied"], true);
    assert!(
        moved["transaction_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty())
    );
    assert_eq!(moved["receipt"]["transaction_id"], moved["transaction_id"]);
    assert_eq!(moved["preserved_asset_id"], HERO_ID);
    assert!(!root.join("assets/a/hero.png").exists());
    assert!(root.join("assets/b/hero.png.meta").is_file());

    // 3. `asset cp` mints a distinct UUIDv7 while preserving settings.
    let out = cli(root)
        .args([
            "asset",
            "cp",
            "assets/b/hero.png",
            "assets/c/hero.png",
            "--json",
        ])
        .bounded_output();
    let copied = payload(&out, true);
    assert_eq!(copied["applied"], true);
    let copy_id = copied["asset_id"].as_str().unwrap().to_owned();
    assert_ne!(copy_id, HERO_ID);
    assert!(
        fs::read_to_string(root.join("assets/c/hero.png.meta"))
            .unwrap()
            .contains("color_space: Srgb")
    );

    // 4. `asset apply` preserves target UUID and updates sidecar settings with diff.
    let out = cli(root)
        .args([
            "asset",
            "apply",
            "assets/c/hero.png",
            "--settings",
            "(color_space: Linear)",
            "--overwrite",
            "--json",
        ])
        .bounded_output();
    let applied = payload(&out, true);
    assert_eq!(applied["applied"], true);
    assert_eq!(applied["asset_id"], copy_id);
    assert_eq!(applied["preserved_asset_id"], copy_id);
    assert!(
        applied["meta_diff"]["after"]
            .as_str()
            .unwrap()
            .contains("Linear")
    );

    // 5. `asset apply --target-height` writes a valid sidecar and returns computed placement.
    fs::write(
        root.join("assets/prop.gltf"),
        serde_json::json!({
            "asset":{"version":"2.0"},
            "nodes":[{"mesh":0}],
            "meshes":[{"primitives":[{"attributes":{"POSITION":0}}]}],
            "accessors":[{"count":3,"type":"VEC3","min":[0,0,0],"max":[1,4,1]}]
        })
        .to_string(),
    )
    .unwrap();
    let out = cli(root)
        .args([
            "asset",
            "apply",
            "assets/prop.gltf",
            "--target-height",
            "2.0",
            "--json",
        ])
        .bounded_output();
    let model_apply = payload(&out, true);
    assert_eq!(model_apply["applied"], true);
    assert!(root.join("assets/prop.gltf.meta").is_file());
    assert_eq!(model_apply["placement"]["uniform_scale"], 0.5);

    let original = fs::read(root.join("assets/prop.gltf.meta")).unwrap();
    let out = cli(root)
        .args([
            "asset",
            "apply",
            "assets/prop.gltf",
            "--target-height",
            "4",
            "--overwrite",
            "--json",
        ])
        .bounded_output();
    let advisory = payload(&out, true);
    assert_eq!(advisory["applied"], false);
    assert_eq!(advisory["sidecar_changed"], false);
    assert_eq!(advisory["placement_advisory"]["uniform_scale"], 1.0);
    assert_eq!(
        original,
        fs::read(root.join("assets/prop.gltf.meta")).unwrap()
    );
    let out = cli(root)
        .args([
            "asset",
            "apply",
            "assets/c/hero.png",
            "--target-height",
            "4",
            "--json",
        ])
        .bounded_output();
    let invalid = payload(&out, false);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        invalid["diagnostics"][0]["code"],
        "nara.asset.invalid_target_height"
    );

    // 6. `nara codegen`: 1st run writes 3 files, 2nd run = 0 writes, `--check` passes then catches drift.
    let out = cli(root).args(["codegen", "--json"]).bounded_output();
    let gen1 = payload(&out, true);
    assert_eq!(gen1["written_files"], 3);
    assert_eq!(gen1["in_sync"], true);
    let out = cli(root).args(["codegen", "--json"]).bounded_output();
    let gen2 = payload(&out, true);
    assert_eq!(gen2["written_files"], 0);
    assert_eq!(gen2["unchanged_files"], 3);
    let out = cli(root)
        .args(["codegen", "--check", "--json"])
        .bounded_output();
    assert_eq!(payload(&out, true)["in_sync"], true);
    fs::write(root.join("src/generated/mod.rs"), b"// drifted\n").unwrap();
    let out = cli(root)
        .args(["codegen", "--check", "--json"])
        .bounded_output();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        payload(&out, false)["diagnostics"][0]["code"],
        "nara.codegen.out_of_date"
    );

    // 7. `nara check --fix --dry-run` plans sidecar creation without touching disk.
    fs::write(root.join("assets/extra.bin"), b"raw").unwrap();
    let out = cli(root)
        .args(["check", "--scope", "assets", "--fix", "--dry-run", "--json"])
        .bounded_output();
    let plan = payload(&out, false);
    assert_eq!(plan["dry_run"], true);
    assert_eq!(plan["applied"], false);
    assert_eq!(
        plan["would_create"],
        serde_json::json!(["assets/extra.bin.meta"])
    );
    assert!(!root.join("assets/extra.bin.meta").exists());

    // 8. `nara asset recover` cleans orphan WAL staging files cleanly.
    let tx_dir = nara_core::ProjectWorkspaceLayout::new(root).tx_dir();
    fs::create_dir_all(&tx_dir).unwrap();
    fs::write(
        tx_dir.join(".nara-tx-0123456789abcdef0123456789abcdef"),
        b"orphan",
    )
    .unwrap();
    let out = cli(root)
        .args(["asset", "recover", "--json"])
        .bounded_output();
    let recovered = payload(&out, true);
    assert_eq!(recovered["action"], "recover");
    assert_eq!(recovered["cleaned_orphans"], 1);
    assert_eq!(recovered["applied"], true);
}

#[test]
fn asset_fix_does_not_require_cargo_manifest() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    project(root, "");
    fs::remove_file(root.join("Cargo.toml")).unwrap();
    fs::write(root.join("assets/new.bin"), b"new asset").unwrap();
    let out = cli(root)
        .args(["check", "--scope", "assets", "--fix", "--json"])
        .bounded_output();
    payload(&out, true);
    assert!(root.join("assets/new.bin.meta").is_file());
}
#[test]
fn pending_journal_prevents_safe_retry_even_when_recovery_fails() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    project(root, "");
    fs::write(
        root.join("assets/sample.png"),
        include_bytes!("../../fixtures/power-cell.png"),
    )
    .unwrap();
    fs::create_dir_all(root.join(".nara/local/tx")).unwrap();
    fs::write(root.join(".nara/local/tx/broken.journal"), "truncated").unwrap();
    for cmd in [
        "asset apply assets/sample.png --settings (color_space:Linear)",
        "asset recover",
    ] {
        let out = cli(root)
            .arg("--json")
            .args(cmd.split_whitespace())
            .bounded_output();
        let data = payload(&out, false);
        let receipt = &data["receipt"];
        assert_eq!(receipt["needs_recovery"], true, "{data}");
        assert_eq!(receipt["retry_safe"], false);
        assert_eq!(receipt["next_command"], "nara asset recover");
        assert_eq!(receipt["outcome_unknown"], cmd == "asset recover");
    }
    assert!(!root.join("assets/sample.png.meta").exists());
}
