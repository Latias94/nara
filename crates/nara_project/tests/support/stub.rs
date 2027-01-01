use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
    sync::OnceLock,
};

/// One immutable executable per source/flag combination. Only private copies are run or swapped.
pub(crate) struct Stub {
    source: &'static str,
    flags: &'static [&'static str],
    binary: OnceLock<Prebuilt>,
}

struct Prebuilt {
    path: PathBuf,
    // The publishing process owns the directory. Other nextest processes only read it.
    _owner: Option<tempfile::TempDir>,
}

impl Stub {
    pub(crate) const fn new(source: &'static str, flags: &'static [&'static str]) -> Self {
        Self {
            source,
            flags,
            binary: OnceLock::new(),
        }
    }

    pub(crate) fn install(&self, destination: impl AsRef<Path>) {
        let binary = self.binary.get_or_init(|| self.compile());
        let size = fs::metadata(&binary.path).unwrap().len();
        assert!(size > 0, "empty stub: {:?}", binary.path);
        assert_eq!(fs::copy(&binary.path, destination).unwrap(), size);
    }

    fn compile(&self) -> Prebuilt {
        let compiler = env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        let inputs = serde_json::to_vec(&(
            self.source,
            self.flags,
            compiler.as_encoded_bytes(),
            env::consts::ARCH,
            env::consts::OS,
            option_env!("RUSTUP_TOOLCHAIN"),
        ))
        .unwrap();
        let key = blake3::hash(&inputs).to_hex();

        // nextest launches a fresh process per test. Publish only complete binaries in Cargo's
        // target directory, and drop the staging directory (including MSVC sidecars) immediately.
        let cache = Path::new(env!("CARGO_TARGET_TMPDIR")).join("nara-stubs");
        fs::create_dir_all(&cache).unwrap();
        let directory = cache.join(key.as_str());
        let binary = directory.join(format!("stub{}", env::consts::EXE_SUFFIX));
        if binary.is_file() {
            return Prebuilt {
                path: binary,
                _owner: None,
            };
        }
        let lock = fs::File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(cache.join(format!("{key}.lock")))
            .unwrap();
        lock.lock().unwrap();
        let mut owner = None;
        if !binary.is_file() {
            let stage = tempfile::tempdir_in(&cache).unwrap();
            fs::write(stage.path().join("main.rs"), self.source).unwrap();
            let output = stage
                .path()
                .join(format!("stub{}", env::consts::EXE_SUFFIX));
            let built = Command::new(compiler)
                .arg("--edition=2024")
                .args(self.flags)
                .arg(stage.path().join("main.rs"))
                .arg("-o")
                .arg(&output)
                .output()
                .unwrap();
            assert!(
                built.status.success(),
                "{}",
                String::from_utf8_lossy(&built.stderr)
            );
            // A killed publisher can leave an empty directory. The key lock also protects
            // recovery in that case. Never replace an already published executable.
            if !directory.exists() {
                owner = Some(
                    tempfile::Builder::new()
                        .prefix(key.as_str())
                        .rand_bytes(0)
                        .tempdir_in(&cache)
                        .unwrap(),
                );
            }
            fs::rename(output, &binary).unwrap();
        }
        Prebuilt {
            path: binary,
            _owner: owner,
        }
    }
}
