//! A Cargo stand-in that reports either a missing game or itself as the built game.
use std::{env, process::ExitCode};

pub(super) fn main() -> ExitCode {
    let root = env::current_dir().unwrap();
    let line = "build-log ".repeat(512);
    for _ in 0..512 {
        eprintln!("{line}");
    }
    if env::args().nth(1).as_deref() != Some("build") {
        std::fs::write(root.join("game.ready"), b"ready").unwrap();
        return ExitCode::from(17);
    }
    let game = if root.join("missing-game").exists() {
        root.join("nonexistent-game")
    } else {
        env::current_exe().unwrap()
    };
    let manifest = root.join("Cargo.toml");
    println!(
        r#"{{"reason":"compiler-artifact","manifest_path":{manifest:?},"target":{{"name":"game","kind":["bin"]}},"executable":{game:?}}}"#
    );
    println!(r#"{{"reason":"build-finished","success":true}}"#);
    ExitCode::SUCCESS
}
