use std::{
    env, fs,
    io::{self, Seek},
    path::Path,
    process::{Command, Stdio},
    sync::OnceLock,
    thread,
    time::{Duration, Instant},
};

/// One immutable executable per source/flag combination. Only private copies are run or swapped.
pub(crate) struct Stub {
    source: &'static str,
    flags: &'static [&'static str],
}

impl Stub {
    pub(crate) const fn new(source: &'static str, flags: &'static [&'static str]) -> Self {
        Self { source, flags }
    }

    pub(crate) fn install(&self, destination: impl AsRef<Path>) {
        static COMPILER_ID: OnceLock<String> = OnceLock::new();
        let compiler = env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        let identity = COMPILER_ID.get_or_init(|| run_rustc(Command::new(&compiler).arg("-vV")));
        let inputs = serde_json::to_vec(&(
            self.source,
            BASE_ARGS,
            self.flags,
            compiler.as_encoded_bytes(),
            identity,
        ))
        .unwrap();
        let key = blake3::hash(&inputs).to_hex();
        install_cached(
            key.as_str(),
            "stub",
            destination.as_ref(),
            |stage, output| {
                let source = stage.join("main.rs");
                fs::write(&source, self.source).unwrap();
                run_rustc(
                    Command::new(&compiler)
                        .args(BASE_ARGS)
                        .args(self.flags)
                        .arg(source)
                        .arg("-o")
                        .arg(output),
                );
            },
        );
    }
}

// File-backed output cannot block the compiler on a full pipe or hang on an inherited writer.
fn run_rustc(command: &mut Command) -> String {
    let mut stdout = tempfile::tempfile().unwrap();
    let mut stderr = tempfile::tempfile().unwrap();
    let mut child = command
        .stdin(Stdio::null())
        .stdout(stdout.try_clone().unwrap())
        .stderr(stderr.try_clone().unwrap())
        .spawn()
        .unwrap_or_else(|error| panic!("spawn {command:?}: {error}"));
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if start.elapsed() < COMPILE_TIMEOUT => {
                thread::sleep(Duration::from_millis(5))
            }
            result => {
                let kill = child.kill();
                // Don't hold the cache lock indefinitely even if termination fails.
                let (tx, rx) = std::sync::mpsc::channel();
                thread::spawn(move || {
                    let _ = tx.send(child.wait());
                });
                let wait = rx.recv_timeout(Duration::from_millis(250));
                panic!(
                    "{command:?} timed out or failed after {:?}: {result:?}, kill {kill:?}, wait {wait:?}",
                    start.elapsed()
                );
            }
        }
    };
    stderr.rewind().unwrap();
    assert!(
        status.success(),
        "{command:?} failed with {status}: {}",
        io::read_to_string(stderr).unwrap()
    );
    stdout.rewind().unwrap();
    io::read_to_string(stdout).unwrap()
}

const BASE_ARGS: &[&str] = &["--edition=2024"];
const COMPILE_TIMEOUT: Duration = Duration::from_secs(60);
// Allow 60 s for rustc, four 5 s removal/publication retries and 10 s of headroom.
const LOCK_WAIT_TIMEOUT: Duration = Duration::from_secs(90);

fn binary_digest(binary: &Path) -> io::Result<blake3::Hash> {
    let mut hasher = blake3::Hasher::new();
    hasher.update_reader(fs::File::open(binary)?)?;
    Ok(hasher.finalize())
}

fn is_valid_cached_binary(binary: &Path, digest_path: &Path) -> bool {
    let Ok(metadata) = binary.symlink_metadata() else {
        return false;
    };
    if !metadata.is_file() || metadata.len() == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 == 0 {
            return false;
        }
    }
    if !digest_path
        .symlink_metadata()
        .is_ok_and(|m| m.is_file() && m.len() == 64)
    {
        return false;
    }
    let Ok(expected) = fs::read(digest_path) else {
        return false;
    };
    binary_digest(binary).is_ok_and(|hash| hash.to_hex().as_bytes() == expected)
}

fn lock_key(directory: &Path) -> fs::File {
    let path = directory.with_extension("lock");
    let lock = fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .unwrap_or_else(|error| panic!("open {path:?}: {error}"));
    let start = Instant::now();
    loop {
        match lock.try_lock() {
            Ok(()) => return lock,
            Err(fs::TryLockError::WouldBlock) => {
                let elapsed = start.elapsed();
                assert!(
                    elapsed < LOCK_WAIT_TIMEOUT,
                    "cache key {:?} timed out locking {path:?} after {elapsed:?}",
                    directory.file_name().unwrap()
                );
                thread::sleep((LOCK_WAIT_TIMEOUT - elapsed).min(Duration::from_millis(5)));
            }
            Err(error) => panic!("lock {path:?}: {error}"),
        }
    }
}

fn retry_io<T>(from: &Path, to: &Path, mut op: impl FnMut() -> io::Result<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut attempts = 0;
    loop {
        attempts += 1;
        match op() {
            Ok(value) => return value,
            Err(error)
                if cfg!(windows)
                    && matches!(error.raw_os_error(), Some(5 | 32))
                    && Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("{from:?} -> {to:?} after {attempts} attempts: {error}"),
        }
    }
}

// nextest uses a process per test. Only a complete binary and digest pair is a cache hit.
fn install_cached(key: &str, name: &str, destination: &Path, build: impl FnOnce(&Path, &Path)) {
    let cache = Path::new(env!("CARGO_TARGET_TMPDIR")).join("nara-stubs");
    let directory = cache.join(key);
    let binary = directory.join(format!("{name}{}", env::consts::EXE_SUFFIX));
    let digest = binary.with_extension("blake3");
    let valid = || is_valid_cached_binary(&binary, &digest);
    if !valid() {
        fs::create_dir_all(&directory).unwrap();
        let _lock = lock_key(&directory);
        if !valid() {
            for path in [&digest, &binary] {
                retry_io(path, path, || {
                    let result = if path.symlink_metadata().is_ok_and(|m| m.is_dir()) {
                        fs::remove_dir(path)
                    } else {
                        fs::remove_file(path)
                    };
                    match result {
                        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                        other => other,
                    }
                });
            }
            let stage = tempfile::tempdir_in(&cache).unwrap();
            let output = stage.path().join(binary.file_name().unwrap());
            build(stage.path(), &output);
            let staged_digest = output.with_extension("blake3");
            fs::write(
                &staged_digest,
                binary_digest(&output).unwrap().to_hex().as_bytes(),
            )
            .unwrap();
            for (from, to) in [(&output, &binary), (&staged_digest, &digest)] {
                retry_io(from, to, || {
                    if valid() {
                        Ok(())
                    } else {
                        fs::rename(from, to)
                    }
                });
            }
            assert!(valid(), "invalid published helper {binary:?}");
        }
    }
    let size = fs::metadata(&binary).unwrap().len();
    assert!(size > 0, "empty helper: {binary:?}");
    assert_eq!(
        retry_io(&binary, destination, || fs::copy(&binary, destination)),
        size
    );
}
