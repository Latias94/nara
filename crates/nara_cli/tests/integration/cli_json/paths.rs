use super::*;

#[test]
fn new_and_ui_compile_reject_non_unicode_paths_before_writing() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::write(
        root.join("hud.fret"),
        "@fret(1)\nexport component Hud() { frame }\n",
    )
    .unwrap();
    let before = directory_contents(root);
    let engine = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for (words, index) in [
        (
            &[
                "new",
                "demo",
                "--package",
                "demo",
                "--engine-path",
                engine.to_str().unwrap(),
            ][..],
            1,
        ),
        (&["ui", "compile", "hud.fret", "--out", "hud.fretb"], 2),
        (&["ui", "compile", "hud.fret", "--out", "hud.fretb"], 4),
    ] {
        let mut args: Vec<_> = words.iter().map(std::ffi::OsString::from).collect();
        args[index] = invalid_path();
        let output =
            Process::spawn(cli(root).args(args).arg("--json")).finish(Duration::from_secs(10));
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        let report = payload(&output, false);
        assert_eq!(report["failure_kind"], "usage");
        assert_eq!(
            report["diagnostics"][0]["code"],
            "nara.cli.invalid_arguments"
        );
        assert!(
            report["diagnostics"][0]["message"]
                .as_str()
                .unwrap()
                .contains("UTF-8")
        );
        assert_eq!(directory_contents(root), before);
    }
}

#[test]
fn oversized_fret_source_does_not_replace_the_output() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::File::create(root.join("hud.fret"))
        .unwrap()
        .set_len(nara_asset::fret::MAX_FRET_DOCUMENT_BYTES as u64 + 1)
        .unwrap();
    fs::write(root.join("hud.fretb"), b"old").unwrap();
    let output = cli(root)
        .args(["ui", "compile", "hud.fret", "--out", "hud.fretb", "--json"])
        .bounded_output();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        payload(&output, false)["diagnostics"][0]["code"],
        "nara.ui.source_too_large"
    );
    assert_eq!(fs::read(root.join("hud.fretb")).unwrap(), b"old");
}

#[test]
fn check_rejects_missing_oversized_and_same_length_stale_images_without_writing() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let source = "@fret(1)\nexport component Hud() { frame }\n";
    fs::write(root.join("hud.fret"), source).unwrap();
    let target = root.join("hud.fretb");
    let check = |code: &str| {
        let output = cli(root)
            .args([
                "ui",
                "compile",
                "hud.fret",
                "--out",
                "hud.fretb",
                "--check",
                "--json",
            ])
            .bounded_output();
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(payload(&output, false)["diagnostics"][0]["code"], code);
    };
    check("nara.ui.output_missing");
    assert!(!target.exists());
    fs::File::create(&target)
        .unwrap()
        .set_len(64 * 1024 * 1024)
        .unwrap();
    check("nara.ui.output_stale");
    assert_eq!(target.metadata().unwrap().len(), 64 * 1024 * 1024);
    let mut image = nara_ui::compile_fretb(source).unwrap();
    image[0] ^= 1;
    fs::write(&target, &image).unwrap();
    check("nara.ui.output_stale");
    assert_eq!(fs::read(target).unwrap(), image);
}

#[test]
fn ui_compile_rejects_final_symlinks_for_source_and_checked_image() {
    #[cfg(unix)]
    use std::os::unix::fs::symlink;
    #[cfg(windows)]
    use std::os::windows::fs::symlink_file as symlink;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let source = "@fret(1)\nexport component Hud() { frame }\n";
    let image = nara_ui::compile_fretb(source).unwrap();
    fs::write(root.join("hud.fret"), source).unwrap();
    fs::write(root.join("hud.fretb"), &image).unwrap();
    for name in ["hud.fret", "hud.fretb"] {
        let result = symlink(root.join(name), root.join(format!("link-{name}")));
        #[cfg(windows)]
        if result
            .as_ref()
            .is_err_and(|e| e.raw_os_error() == Some(1314))
        {
            eprintln!("symlink creation requires Windows Developer Mode or link privileges");
            return;
        }
        result.unwrap();
    }
    for args in [
        &["link-hud.fret", "--out", "new.fretb"][..],
        &["hud.fret", "--out", "link-hud.fretb", "--check"],
    ] {
        let output = cli(root)
            .args(["ui", "compile", "--json"])
            .args(args)
            .bounded_output();
        assert_eq!(output.status.code(), Some(3), "{output:?}");
        assert_eq!(
            payload(&output, false)["diagnostics"][0]["code"],
            "nara.cli.io"
        );
        assert!(!root.join("new.fretb").exists());
        assert_eq!(fs::read(root.join("hud.fretb")).unwrap(), image);
    }
}

// macOS APFS/HFS+ reject non-UTF-8 filenames with EILSEQ at the VFS layer.
#[cfg(all(unix, not(target_os = "macos")))]
#[test]
fn non_unicode_cwd_only_affects_paths_resolved_against_it() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join(invalid_path());
    fs::create_dir(&cwd).unwrap();
    let root = tmp.path().join("project");
    fs::create_dir(&root).unwrap();
    project(&root, "");
    let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    png.extend(20000u32.to_be_bytes().repeat(2));
    png.extend([8, 6, 0, 0, 0, 0, 0, 0, 0]);
    fs::write(root.join("bomb.png"), &png).unwrap();
    for args in [["help", "--json"], ["completions", "bash"]] {
        let output = cli(&cwd)
            .env_remove("NARA_PROJECT_ROOT")
            .args(args)
            .bounded_output();
        assert!(output.status.success(), "{output:?}");
        assert!(!output.stdout.is_empty());
    }
    let output = cli(&cwd)
        .arg("-p")
        .arg(&root)
        .args(["asset", "probe", "bomb.png", "--json", "--max-ram-mb=512"])
        .bounded_output();
    let report = payload(&output, false);
    assert_eq!(report["status"], "resource_limit");
    assert_eq!(report["file_bytes"], png.len());
    let output = cli(&cwd)
        .arg("-p")
        .arg(&root)
        .args(["ui", "compile", "hud.fret", "--out", "hud.fretb", "--json"])
        .bounded_output();
    assert_eq!(output.status.code(), Some(2));
    assert!(
        payload(&output, false)["diagnostics"][0]["message"]
            .as_str()
            .unwrap()
            .contains("UTF-8")
    );
}
