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
