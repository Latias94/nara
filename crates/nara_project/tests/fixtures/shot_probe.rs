use std::{
    env,
    io::{self, Write},
    path::Path,
    process::ExitCode,
    thread,
    time::Duration,
};

fn main() -> ExitCode {
    let cwd = env::current_dir().unwrap().canonicalize().unwrap();
    let executable = env::current_exe().unwrap().canonicalize().unwrap();
    assert_eq!(executable.parent(), Some(cwd.as_path()));
    let args: Vec<_> = env::args_os().skip(1).collect();
    if args == ["--version"] {
        println!("nara-shot {}", env!("SHOT_TEST_VERSION"));
        return ExitCode::SUCCESS;
    }
    let path = |flag| Path::new(&args[args.iter().position(|value| value == flag).unwrap() + 1]);
    for flag in ["--archive", "--out", "--compare"] {
        assert!(path(flag).is_absolute());
    }
    assert_eq!(
        std::fs::read(path("--archive")).unwrap(),
        b"archive fixture"
    );
    assert_eq!(
        std::fs::read(path("--compare")).unwrap(),
        b"reference fixture"
    );
    if path("--out").ends_with("wait.png") {
        std::fs::write(path("--out").with_extension("ready"), b"ready").unwrap();
        thread::sleep(Duration::from_secs(30));
    }
    if path("--out").ends_with("incomplete.png") {
        println!(r#"{{"schema_version":1,"ok":true,"diagnostics":[]}}"#);
        return ExitCode::SUCCESS;
    }
    let data = "x".repeat(1024);
    let mut stderr = io::stderr().lock();
    for _ in 0..1024 {
        writeln!(stderr, "{data}").unwrap();
    }
    println!(
        r#"{{"schema_version":1,"ok":false,"diagnostics":[{{"code":"nara.shot.fixture","severity":"error","stage":"shot","message":"fixture"}}]}}"#
    );
    ExitCode::FAILURE
}
