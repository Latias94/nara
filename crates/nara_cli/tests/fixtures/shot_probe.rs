use std::{
    env,
    io::{self, Write},
    path::Path,
    process::ExitCode,
    thread,
};

pub(super) fn main() -> ExitCode {
    let cwd = env::current_dir().unwrap().canonicalize().unwrap();
    let executable = env::current_exe().unwrap().canonicalize().unwrap();
    assert_eq!(executable.parent(), Some(cwd.as_path()));
    let args: Vec<_> = env::args_os().skip(1).collect();
    if let Ok(address) = std::fs::read_to_string(cwd.join("handshake")) {
        use std::io::Read;
        let mut gate = std::net::TcpStream::connect(address).unwrap();
        gate.set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        gate.write_all(&[u8::from(args == ["--version"])]).unwrap();
        gate.read_exact(&mut [0]).unwrap();
    }
    if args == ["--version"] {
        println!("nara-shot {}", env!("SHOT_TEST_VERSION"));
        return ExitCode::SUCCESS;
    }
    let path = |flag| Path::new(&args[args.iter().position(|value| value == flag).unwrap() + 1]);
    if args.first().is_some_and(|arg| arg == "budget") {
        let archive = path("--archive");
        if archive.ends_with("custom.npak") {
            assert_eq!(std::fs::read(archive).unwrap(), b"project");
        }
        let scene = path("--scene").to_str().unwrap();
        println!(
            r#"{{"schema_version":1,"ok":true,"exit_code":0,"scene_id":"{scene}","archive_blake3":"{}","adapter":{{"name":"fixture","backend":"vulkan","device_type":"cpu","vendor_id":0,"device_id":0,"driver":"","driver_info":""}},"skipped_component_count":0,"skipped_dependency_count":0,"vram_bytes_source":"wgpu_allocator_reserved","diagnostics":[{{"severity":"info","stage":"budget","code":"nara.shot.gpu_timing.collected","message":"collected","sample_count":1}}],"snapshots":[{{"entity_count":1}}]}}"#,
            "0".repeat(64)
        );
        return ExitCode::SUCCESS;
    }
    if args.iter().any(|arg| arg == "ui") {
        let file = path("ui");
        assert_eq!(
            args.iter().any(|arg| arg == "summary"),
            path("--out").ends_with("mcp.png")
        );
        let out = path("--out");
        assert!(file.is_absolute() && out.is_absolute());
        assert!(args.iter().any(|arg| arg == "--json"));
        assert_eq!(path("--width"), Path::new("8"));
        assert_eq!(path("--height"), Path::new("8"));
        assert_eq!(path("--scale"), Path::new("2"));
        if args.iter().any(|arg| arg == "--project") {
            assert_eq!(path("--project").join("hud.fret"), file);
        }
        std::fs::copy(cwd.parent().unwrap().join("power-cell.png"), out).unwrap();
        println!(
            r#"{{"schema_version":1,"ok":true,"diagnostics":[{{"code":"fixed_height_text_leaf","stage":"fret","severity":"warning","message":"size the container","path":"hud.fret","line":2,"column":7,"suggestion":"use intrinsic height"}}],"ui_preview":{{"out":{out:?},"fret_file":{file:?},"width":8,"height":8,"logical_width":8,"logical_height":8,"physical_width":16,"physical_height":16,"scale_factor":2,"inspect":{{"surfaces":[{{"ui_id":1,"mode":"screen_overlay","logical_width":8,"logical_height":8,"scale_factor":2,"node_count":42,"layout_revision":1,"prepared_revision":1,"presented_frame":1,"stale_geometry":false}}],"nodes":[],"truncated":true,"total_nodes":42,"total_overlaps":173,"overlaps":[],"clipped_text":[],"layout_blames":[]}}}}}}"#
        );
        return ExitCode::SUCCESS;
    }
    if path("--out").ends_with("cooked.png") {
        let archive = path("--archive");
        assert!(archive.is_absolute());
        assert_eq!(archive.extension().unwrap(), "npak");
        assert!(std::fs::read(archive).unwrap().starts_with(b"NPAK"));
        std::fs::write(
            path("--out").with_extension("used-archive"),
            archive.to_string_lossy().as_bytes(),
        )
        .unwrap();
        println!(
            r#"{{"schema_version":1,"ok":false,"diagnostics":[{{"code":"nara.shot.fixture","severity":"error","stage":"shot","message":"cooked fixture"}}]}}"#
        );
        return ExitCode::FAILURE;
    }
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
        // A detached helper can outlive a killed CLI. Release the lock on exit so
        // tests can check cleanup without probing a potentially reused PID.
        let lock = std::fs::File::create(path("--out").with_extension("lock")).unwrap();
        lock.lock().unwrap();
        let ready = path("--out").with_extension("ready");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        std::fs::write(&ready, b"ready").unwrap();
        while ready.is_file() && std::time::Instant::now() < deadline {
            thread::park_timeout(std::time::Duration::from_millis(50));
        }
        return ExitCode::FAILURE;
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
