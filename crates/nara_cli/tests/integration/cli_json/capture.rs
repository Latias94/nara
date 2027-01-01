use super::*;

#[test]
fn shot_checks_the_helper_version_without_building_or_creating_sidecars() {
    const SCENE: &str = "0193f300-657f-7000-8000-000000000101";
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    project(root, &format!("[delivery]\nscenes = ['{SCENE}']\n"));
    fs::write(root.join("assets/untracked.bin"), b"no sidecar").unwrap();

    let shot = |helper: &Path| {
        cli(root)
            .env("CARGO", root.join("unavailable-cargo"))
            .args([
                "capture",
                "scene",
                "--archive",
                "game.npak",
                "--out",
                "view.png",
                "--helper",
            ])
            .arg(helper)
            .arg("--json")
            .bounded_output()
    };
    let missing = shot(&root.join("no-helper"));
    assert_eq!(missing.status.code(), Some(3));
    let report = payload(&missing, false);
    assert_eq!(report["domain"], "preview_helper");
    assert_eq!(report["diagnostics"][0]["code"], "nara.shot.helper_missing");
    assert_eq!(report["diagnostics"].as_array().unwrap().len(), 1);

    let wrong_version = shot(Path::new(env!("CARGO_BIN_EXE_nara")));
    assert_eq!(wrong_version.status.code(), Some(3));
    assert_eq!(
        payload(&wrong_version, false)["diagnostics"][0]["code"],
        "nara.shot.helper_version_mismatch"
    );
    assert!(!root.join("assets/untracked.bin.meta").exists());
    assert!(!root.join(".nara").exists());
}

#[test]
fn shot_rejects_invalid_capture_options_and_protected_outputs_before_cooking() {
    let root = tempfile::tempdir().unwrap();
    for options in [
        vec!["--width", "0"],
        vec!["--height", "4097"],
        vec!["--steps", "10001"],
        vec!["--frames", "0"],
        vec!["--fixed-dt-ms", "NaN"],
        vec!["--camera-2d", "0,0:1e-40"],
        vec!["--camera-3d", "0,0,0:0,0,0"],
        vec!["--color-conversion", "srgb-premultiplied"],
        vec!["--backend", "unknown"],
        vec!["--compare", "ref.png"],
        vec!["--timeout", "3601s"],
    ] {
        let output = cli(root.path())
            .args([
                "capture",
                "scene",
                "--out",
                "result.png",
                "--cook",
                "--trusted",
                "--json",
            ])
            .args(&options)
            .bounded_output();
        assert_eq!(output.status.code(), Some(2), "accepted {options:?}");
        assert_eq!(
            payload(&output, false)["diagnostics"][0]["code"],
            "nara.cli.invalid_arguments"
        );
    }
    project(
        root.path(),
        "[delivery]\nscenes = ['0193f300-657f-7000-8000-000000000101']\n",
    );
    let baseline = root.path().join("ref.png");
    let bytes = b"\x89PNG\r\n\x1a\n";
    fs::write(&baseline, bytes).unwrap();
    let output = cli(root.path())
        .args([
            "capture",
            "scene",
            "--out",
            "./ref.png",
            "--archive",
            "game.npak",
            "--compare",
            "ref.png",
            "--max-channel-diff",
            "0",
            "--json",
        ])
        .bounded_output();
    assert_eq!(
        payload(&output, false)["diagnostics"][0]["code"],
        "nara.shot.output_failed"
    );
    assert_eq!(fs::read(baseline).unwrap(), bytes);
    assert!(!root.path().join(".nara").exists());

    let layout = nara_core::ProjectWorkspaceLayout::new(root.path());
    fs::create_dir_all(layout.cook_packs_dir().join("nested")).unwrap();
    let before = directory_contents(&layout.state_dir());
    let shot = |out: &str| {
        cli(root.path())
            .args([
                "capture",
                "scene",
                "--out",
                out,
                "--archive",
                "game.npak",
                "--helper",
                "no-helper",
                "--camera",
                "2d:0,0",
                "--camera",
                "2d:1,0",
                "--aov",
                "entity_id",
                "--json",
            ])
            .bounded_output()
    };
    let packs_rel = nara_core::ProjectWorkspaceLayout::COOK_PACKS_REL;
    for out in [
        format!("{packs_rel}/view.png"),
        format!("{packs_rel}/nested/view.png"),
    ] {
        let report = payload(&shot(&out), false);
        assert_eq!(report["diagnostics"][0]["code"], "nara.shot.output_failed");
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(layout.cook_packs_dir(), root.path().join("alias")).unwrap();
        let report = payload(&shot("alias/view.png"), false);
        assert_eq!(report["diagnostics"][0]["code"], "nara.shot.output_failed");
    }
    assert_eq!(directory_contents(&layout.state_dir()), before);
}

#[test]
fn budget_and_scene_use_project_archive_and_resolve_the_entry_scene() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let game = root.join("game");
    fs::create_dir(&game).unwrap();
    let helper = shot_probe(root);
    project(
        &game,
        "[delivery]\nscenes=['entry.scene.ron','another.scene.ron']\n",
    );
    let entry = "0193f300-657f-7000-8000-000000000101";
    let second = "0193f300-657f-7000-8000-000000000102";
    for (name, id) in [("entry", entry), ("another", second)] {
        fs::write(
            game.join(format!("assets/{name}.scene.ron")),
            format!(r#"Scene(version:1,id:"{id}",entities:[])"#),
        )
        .unwrap();
        fs::write(
            game.join(format!("assets/{name}.scene.ron.meta")),
            format!(r#"AssetMeta(id:"{id}",importer:"nara.scene",settings:())"#),
        )
        .unwrap();
    }
    fs::write(game.join("custom.npak"), b"project").unwrap();
    fs::write(root.join("custom.npak"), b"cwd").unwrap();
    for (flags, id) in [
        (vec![], entry),
        (vec!["--scene", "another.scene.ron"], second),
        (vec!["--archive", "custom.npak", "--scene", entry], entry),
    ] {
        let out = cli(root)
            .args([
                "-p", "game", "capture", "budget", "--helper", &helper, "--json",
            ])
            .args(flags)
            .bounded_output();
        let report = payload(&out, true);
        assert_eq!(report["scene_id"], id);
        assert_eq!(report["diagnostics"][0]["sample_count"], 1);
        fs::write(root.join("series.json"), out.stdout).unwrap();
        let verified = cli(root)
            .args([
                "verify",
                "budget",
                "--budget-report",
                "series.json",
                "--max-entities",
                "2",
                "--json",
            ])
            .bounded_output();
        assert_eq!(payload(&verified, true)["budget"]["ok"], true);
    }
    fs::write(game.join("custom.npak"), b"archive fixture").unwrap();
    fs::write(root.join("ref.png"), b"reference fixture").unwrap();
    let out = cli(root)
        .args([
            "-p",
            "game",
            "capture",
            "scene",
            "--archive",
            "custom.npak",
            "--scene",
            entry,
            "--helper",
            &helper,
            "--compare",
            "ref.png",
            "--max-channel-diff",
            "1",
            "-o",
            "check.png",
            "--json",
        ])
        .bounded_output();
    assert_eq!(
        payload(&out, false)["diagnostics"][0]["code"],
        "nara.shot.fixture"
    );
}
pub(super) fn exercise_cooked_archive() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    project(
        root,
        "[delivery]\nscenes = ['0193f300-657f-7000-8000-000000000101']\n",
    );
    let helper_path = shot_probe(root);
    const SELECTED: &str = "0193f300-657f-7000-8000-000000000109";
    fs::write(
        root.join("assets/chosen.scene.ron"),
        format!(r#"Scene(version: 1, id: "{SELECTED}", entities: [])"#),
    )
    .unwrap();
    fs::write(
        root.join("assets/chosen.scene.ron.meta"),
        format!(r#"AssetMeta(id: "{SELECTED}", importer: "nara.scene", settings: ())"#),
    )
    .unwrap();
    let layout = nara_core::ProjectWorkspaceLayout::new(root);
    fs::create_dir_all(layout.cook_packs_dir()).unwrap();
    for name in [
        "game.npak",
        "assets.manifest",
        "packs/old.npak",
        "pso_manifest.json",
        "pso_manifest.npso",
    ] {
        fs::write(layout.cook_dir().join(name), name).unwrap();
    }
    let before = directory_contents(&layout.state_dir());
    fs::create_dir_all(root.join("src/bin")).unwrap();
    let catalog = nara_reflect::ComponentSchemaCatalog::default()
        .to_json_string()
        .unwrap();
    fs::write(root.join("src/bin/nara_schema.rs"), format!(
        "fn main() {{ eprintln!(\"shot schema producer ran\"); println!(\"{{}}\", {catalog:?}); }}"
    )).unwrap();
    let target = FixtureTarget::new("cli-shot-schema");
    for trusted in [false, true] {
        let mut command = cli(root);
        command.args(["capture", "scene"]);
        if trusted {
            command.arg("--trusted");
            command.env("CARGO_TARGET_DIR", target.as_ref());
        } else {
            command.env("CARGO", root.join("unavailable-cargo"));
        }
        let result = command
            .args([
                "--scene",
                SELECTED,
                "--cook",
                "--out",
                "cooked.png",
                "--helper",
                &helper_path,
                "--json",
            ])
            .bounded_output();
        assert_eq!(
            payload(&result, false)["diagnostics"][0]["code"],
            "nara.shot.fixture"
        );
        assert_eq!(
            String::from_utf8_lossy(&result.stderr).contains("shot schema producer ran"),
            trusted
        );
        assert_eq!(directory_contents(&root.join(".nara")), before);
        let used =
            std::path::PathBuf::from(fs::read_to_string(root.join("cooked.used-archive")).unwrap());
        assert!(!used.starts_with(root.join(".nara")));
        assert!(
            !used.exists(),
            "the invocation-owned archive survived helper exit"
        );
    }

    let baked = cli(root)
        .args([
            "asset",
            "bake-lighting",
            "--scene",
            SELECTED,
            "--samples",
            "1",
            "--atlas-size",
            "65",
            "--pin-baked",
            "--json",
        ])
        .bounded_output();
    let baked = payload(&baked, true);
    assert_eq!(baked["atlas_size"], 128);
    assert_eq!(baked["effective_atlas_size"], 128);
    assert_eq!(baked["scenes"][0]["selected_for_delivery"], false);
    assert!(
        baked["scenes"][0]["next_step"]
            .as_str()
            .unwrap()
            .contains("[delivery].scenes")
    );
    let baked_id = baked["scenes"][0]["baked_asset_id"].as_str().unwrap();
    fs::write(root.join("nara.toml"), format!(
        "[project]\nname = 'CLI fixture'\nversion = '0.1.0'\n[delivery]\nscenes = ['{baked_id}']\n[verify.budget]\nmax_entities = 1\n"
    )).unwrap();
    fs::remove_file(root.join("assets/chosen.scene.ron")).unwrap();
    assert!(root.join("assets/chosen.scene.ron.meta").exists());
    let cook = cli(root).args(["build", "--json"]).bounded_output();
    assert_eq!(
        payload(&cook, true)["delivery_scenes"][0]["freshness"],
        "pinned"
    );
    for cook in [false, true] {
        let mut command = cli(root);
        command.args([
            "capture",
            "scene",
            "--out",
            "cooked.png",
            "--helper",
            &helper_path,
            "--json",
        ]);
        if cook {
            command.arg("--cook");
        }
        let shot = command.bounded_output();
        let report = payload(&shot, false);
        let diagnostics = report["diagnostics"].as_array().unwrap();
        // The fixture helper answers only after opening the archive it was given.
        assert!(
            diagnostics
                .iter()
                .any(|row| row["code"] == "nara.shot.fixture")
        );
        if cook {
            assert!(
                diagnostics
                    .iter()
                    .any(|row| row["code"] == "nara.delivery.pinned_baked_scene")
            );
        }
    }
    fs::write(
        root.join("budget.json"),
        format!(r#"{{"scene_id":"{baked_id}","snapshots":[{{"entity_count":0}}]}}"#),
    )
    .unwrap();
    let budget = cli(root)
        .args([
            "verify",
            "budget",
            "--scene",
            baked_id,
            "--budget-report",
            "budget.json",
            "--json",
        ])
        .bounded_output();
    assert_eq!(payload(&budget, true)["budget"]["ok"], true);
}
