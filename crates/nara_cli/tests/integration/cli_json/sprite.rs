use super::*;

#[test]
fn sprite_slice_and_atlas_cli_run_dry_and_write_atomically() {
    use nara_asset::image::encode_rgba8_png;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    project(root, "");
    let sprites_dir = root.join("assets/sprites");
    fs::create_dir_all(&sprites_dir).unwrap();

    // 16x8 sheet for slicing into 2x1 cells + two individual sprites for atlas packing.
    let sheet_png = encode_rgba8_png(16, 8, &[255; 16 * 8 * 4]).unwrap();
    fs::write(root.join("assets/hero.png"), &sheet_png).unwrap();
    let tile_png = encode_rgba8_png(8, 8, &[200; 8 * 8 * 4]).unwrap();
    fs::write(sprites_dir.join("a.png"), &tile_png).unwrap();
    fs::write(sprites_dir.join("b.png"), &tile_png).unwrap();

    let before = directory_contents(root);

    // Mutually exclusive slice modes are rejected as usage errors (exit code 2).
    let bad_mode = cli(root)
        .args([
            "asset",
            "sprite-slice",
            "assets/hero.png",
            "--cols",
            "2",
            "--rows",
            "1",
            "--alpha-islands",
            "--dry-run",
            "--json",
        ])
        .bounded_output();
    assert_eq!(bad_mode.status.code(), Some(2));
    payload(&bad_mode, false);

    // Dry-run slice produces 2 frames without touching disk.
    let slice_dry = cli(root)
        .args([
            "asset",
            "sprite-slice",
            "assets/hero.png",
            "--cols",
            "2",
            "--rows",
            "1",
            "--dry-run",
            "--out",
            "assets/hero.flipbook.ron",
            "--json",
        ])
        .bounded_output();
    let slice_dry_report = payload(&slice_dry, true);
    assert_eq!(slice_dry_report["applied"], false);
    assert_eq!(slice_dry_report["dry_run"], true);
    assert_eq!(
        slice_dry_report["report"]["frames"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(before, directory_contents(root));

    // Dry-run atlas with padding 0 surfaces hygiene warning without touching disk.
    let atlas_dry = cli(root)
        .args([
            "asset",
            "sprite-atlas",
            "assets/sprites",
            "--padding",
            "0",
            "--extrude",
            "0",
            "--max-size",
            "256",
            "--dry-run",
            "--out",
            "assets/out/sheet.json",
            "--json",
        ])
        .bounded_output();
    let atlas_dry_report = payload(&atlas_dry, true);
    assert_eq!(atlas_dry_report["applied"], false);
    assert_eq!(atlas_dry_report["stem"], "sheet");
    assert!(
        atlas_dry_report["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "nara.atlas.insufficient_padding"),
        "{atlas_dry_report}"
    );
    assert_eq!(before, directory_contents(root));

    // Real slice write creates .flipbook.ron and protects against accidental overwrite.
    let slice_write = cli(root)
        .args([
            "asset",
            "sprite-slice",
            "assets/hero.png",
            "--cols",
            "2",
            "--rows",
            "1",
            "--out",
            "assets/hero.flipbook.ron",
            "--json",
        ])
        .bounded_output();
    let slice_write_report = payload(&slice_write, true);
    assert_eq!(slice_write_report["applied"], true);
    assert!(root.join("assets/hero.flipbook.ron").is_file());

    let prior = b"existing flipbook";
    fs::write(root.join("assets/hero.flipbook.ron"), prior).unwrap();
    let slice_conflict = cli(root)
        .args([
            "asset",
            "sprite-slice",
            "assets/hero.png",
            "--cols",
            "2",
            "--rows",
            "1",
            "--out",
            "assets/hero.flipbook.ron",
            "--json",
        ])
        .bounded_output();
    assert_eq!(slice_conflict.status.code(), Some(1));
    assert_eq!(payload(&slice_conflict, false)["failure_kind"], "domain");
    assert_eq!(
        fs::read(root.join("assets/hero.flipbook.ron")).unwrap(),
        prior
    );

    let slice_overwrite = cli(root)
        .args([
            "asset",
            "sprite-slice",
            "assets/hero.png",
            "--cols",
            "2",
            "--rows",
            "1",
            "--out",
            "assets/hero.flipbook.ron",
            "--overwrite",
            "--json",
        ])
        .bounded_output();
    payload(&slice_overwrite, true);

    // Real atlas write emits manifest + page PNG.
    let atlas_write = cli(root)
        .args([
            "asset",
            "sprite-atlas",
            "assets/sprites",
            "--padding",
            "2",
            "--extrude",
            "1",
            "--max-size",
            "256",
            "--out",
            "assets/out/sheet.json",
            "--json",
        ])
        .bounded_output();
    assert_eq!(atlas_write.status.code(), Some(0));
    let atlas_write_report = payload(&atlas_write, true);
    assert_eq!(atlas_write_report["applied"], true);
    assert!(root.join("assets/out/sheet.json").is_file());
    assert!(root.join("assets/out/sheet_page0.png").is_file());
    let before = directory_contents(root);
    let conflict = cli(root)
        .args([
            "asset",
            "sprite-atlas",
            "assets/sprites",
            "--out",
            "assets/out/sheet.json",
            "--json",
        ])
        .bounded_output();
    assert_eq!(conflict.status.code(), Some(1));
    assert_eq!(payload(&conflict, false)["failure_kind"], "domain");
    assert_eq!(directory_contents(root), before);
    for action in ["sprite-slice", "sprite-atlas"] {
        let mut cmd = cli(root);
        cmd.args(["asset", action, "assets/missing", "--json"]);
        if action == "sprite-slice" {
            cmd.arg("--alpha-islands");
        }
        let missing = cmd.bounded_output();
        assert_eq!(missing.status.code(), Some(3));
        assert_eq!(payload(&missing, false)["failure_kind"], "tool");
    }
}

#[test]
fn sprite_cli_confines_sources_and_uncreated_outputs() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("project");
    let outside = tmp.path().join("outside");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&outside).unwrap();
    project(&root, "");
    let png = nara_asset::image::encode_rgba8_png(2, 2, &[255; 16]).unwrap();
    fs::write(root.join("assets/source.png"), &png).unwrap();
    fs::write(outside.join("source.png"), &png).unwrap();
    let before = directory_contents(&outside);
    let rejected = |slice: bool, src: &Path, output: &Path| {
        let mut cmd = cli(&root);
        cmd.args([
            "asset",
            if slice {
                "sprite-slice"
            } else {
                "sprite-atlas"
            },
        ])
        .arg(src)
        .arg("--out")
        .arg(output)
        .args(["--json", "--overwrite"]);
        if slice {
            cmd.arg("--alpha-islands");
        }
        let out = cmd.bounded_output();
        assert_eq!(payload(&out, false)["failure_kind"], "usage");
        assert_eq!(out.status.code(), Some(2));
        assert_eq!(directory_contents(&outside), before);
        assert!(!root.join("out").exists());
    };
    let check_escape = |bad: &Path| {
        rejected(
            true,
            &bad.join("source.png"),
            Path::new("out/x.flipbook.ron"),
        );
        rejected(
            true,
            Path::new("assets/source.png"),
            &bad.join("nested/x.flipbook.ron"),
        );
        rejected(false, bad, Path::new("out"));
        rejected(false, Path::new("assets"), &bad.join("nested/sheet.json"));
    };
    check_escape(&outside);
    check_escape(Path::new("../outside"));
    let link = root.join("escape");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, &link).unwrap();
    #[cfg(windows)]
    assert!(
        Command::new("cmd")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&link)
            .arg(&outside)
            .bounded_output()
            .status
            .success()
    );
    check_escape(&link);
}

#[test]
fn sprite_help_matches_parser() {
    let temp = tempfile::tempdir().unwrap();
    let output = cli(temp.path()).args(["asset", "--help"]).bounded_output();
    assert!(output.status.success());
    let help = String::from_utf8(output.stdout).unwrap();
    for (action, flags) in [
        (
            "sprite-atlas",
            "--padding --extrude --max-size --allow-rotation",
        ),
        (
            "sprite-slice",
            "--cols --rows --cell-width --cell-height --alpha-islands",
        ),
    ] {
        assert!(help.contains(action));
        let usage = String::from_utf8(
            cli(temp.path())
                .args(["asset", action, "--help"])
                .bounded_output()
                .stdout,
        )
        .unwrap();
        for flag in flags
            .split_whitespace()
            .chain(["--overwrite", "--dry-run", "--out"])
        {
            assert!(usage.contains(flag), "{usage}");
        }
    }

    let out = cli(temp.path())
        .args([
            "asset",
            "sprite-atlas",
            "one",
            "two",
            "--overwrite",
            "--json",
        ])
        .bounded_output();
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(payload(&out, false)["failure_kind"], "usage");
}

#[test]
fn sprite_non_utf8_paths_are_usage_errors_before_publication() {
    let invalid = invalid_path();
    let tmp = tempfile::tempdir().unwrap();
    for idx in [1, 4, 6] {
        let mut args = [
            "--project",
            ".",
            "asset",
            "sprite-slice",
            "source.png",
            "--out",
            "x.flipbook.ron",
            "--alpha-islands",
            "--json",
        ]
        .map(std::ffi::OsString::from);
        args[idx] = invalid.clone();
        let output = cli(tmp.path()).args(args).bounded_output();
        assert_eq!(payload(&output, false)["failure_kind"], "usage");
        assert_eq!(output.status.code(), Some(2));
    }
    assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 0);
}
