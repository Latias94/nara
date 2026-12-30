use std::{fs, process::Command};

const SOURCE: &str = "@fret(1)\nexport component Hud() { frame }\n";

#[test]
fn ui_compile_writes_a_mountable_image_and_check_is_read_only() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    fs::create_dir_all(root.join("games/demo")).unwrap();
    fs::write(root.join("games/demo/hud.fret"), "invalid").unwrap();
    let input = root.join("hud.fret");
    let output = root.join("hud.fretb");
    fs::write(&input, SOURCE).unwrap();
    let compile = |check: bool| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_nara"));
        command.current_dir(root).args([
            "-p",
            "games/demo",
            "ui",
            "compile",
            "--out=hud.fretb",
            "hud.fret",
        ]);
        if check {
            command.arg("--check");
        }
        command.output().unwrap()
    };
    let missing = compile(true);
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("is missing"));
    assert!(!output.exists());

    let built = compile(false);
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let image = fs::read(&output).unwrap();
    assert_eq!(image, nara_ui::compile_fretb(SOURCE).unwrap());
    nara_ui::UiDocument::from_fretb(&image, "Hud").unwrap();
    let matched = compile(true);
    assert!(
        matched.status.success(),
        "{}",
        String::from_utf8_lossy(&matched.stderr)
    );

    fs::write(
        &input,
        "@fret(1)\nexport component Hud() { frame(w: 123px) }\n",
    )
    .unwrap();
    let stale = compile(true);
    assert!(!stale.status.success());
    assert!(String::from_utf8_lossy(&stale.stderr).contains("is out of date"));
    assert_eq!(fs::read(&output).unwrap(), image);

    fs::write(&input, "not a Fret document").unwrap();
    let invalid = compile(false);
    assert!(!invalid.status.success());
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("hud.fret"));
    assert_eq!(fs::read(&output).unwrap(), image);
}
