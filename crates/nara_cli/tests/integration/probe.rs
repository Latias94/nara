use super::process::BoundedCommand;
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
    sync::OnceLock,
};

// Each CLI test runs its own copy, with the filename selecting the protocol.
pub(super) fn install_probe(destination: impl AsRef<Path>) {
    static PROBE: OnceLock<PathBuf> = OnceLock::new();
    let binary = PROBE.get_or_init(build_probe);
    let size = fs::metadata(binary).unwrap().len();
    assert!(size > 0, "empty probe: {binary:?}");
    assert_eq!(fs::copy(binary, destination).unwrap(), size);
}

fn build_probe() -> PathBuf {
    const SOURCES: &[(&str, &str)] = &[
        ("main.rs", include_str!("../fixtures/probe.rs")),
        (
            "budget_probe.rs",
            include_str!("../fixtures/budget_probe.rs"),
        ),
        ("run_probe.rs", include_str!("../fixtures/run_probe.rs")),
        ("shot_probe.rs", include_str!("../fixtures/shot_probe.rs")),
        (
            "verify_probe.rs",
            include_str!("../fixtures/verify_probe.rs"),
        ),
    ];
    let compiler = env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let version = env!("CARGO_PKG_VERSION");
    let inputs = serde_json::to_vec(&(
        SOURCES,
        version,
        compiler.as_encoded_bytes(),
        env::consts::ARCH,
        env::consts::OS,
        option_env!("RUSTUP_TOOLCHAIN"),
    ))
    .unwrap();
    let key = blake3::hash(&inputs).to_hex();
    let cache = Path::new(env!("CARGO_TARGET_TMPDIR")).join("nara-stubs");
    fs::create_dir_all(&cache).unwrap();
    let directory = cache.join(format!("cli-{key}"));
    let binary = directory.join(format!("probe{}", env::consts::EXE_SUFFIX));
    if binary.is_file() {
        return binary;
    }
    // nextest runs tests in separate processes. Only the lock holder can publish a new
    // binary, and a killed compiler cannot leave a partial executable at its final path.
    let lock = fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(directory.with_extension("lock"))
        .unwrap();
    lock.lock().unwrap();
    if !binary.is_file() {
        let stage = tempfile::tempdir_in(&cache).unwrap();
        for (name, source) in SOURCES {
            fs::write(stage.path().join(name), source).unwrap();
        }
        let output = stage
            .path()
            .join(format!("probe{}", env::consts::EXE_SUFFIX));
        let built = Command::new(compiler)
            .env("SHOT_TEST_VERSION", version)
            .arg("--edition=2024")
            .arg(stage.path().join("main.rs"))
            .arg("-o")
            .arg(&output)
            .bounded_output();
        assert!(
            built.status.success(),
            "{}",
            String::from_utf8_lossy(&built.stderr)
        );
        if !directory.exists() {
            static OWNER: OnceLock<tempfile::TempDir> = OnceLock::new();
            OWNER.get_or_init(|| {
                tempfile::Builder::new()
                    .prefix(directory.file_name().unwrap())
                    .rand_bytes(0)
                    .tempdir_in(&cache)
                    .unwrap()
            });
        }
        fs::rename(output, &binary).unwrap();
    }
    binary
}
