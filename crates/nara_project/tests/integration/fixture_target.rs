use std::{
    env,
    path::{self, Path, PathBuf},
};

pub(super) fn fixture_target(name: &str) -> PathBuf {
    let configured = env::var_os("CARGO_TARGET_DIR").map(PathBuf::from);
    let root = configured
        .as_deref()
        .filter(|path| path.is_absolute())
        .map(Path::to_path_buf)
        .or_else(|| {
            // Cargo can place the test executable under a custom target directory or target triple.
            let executable = env::current_exe().ok()?;
            executable
                .ancestors()
                .skip(1)
                .find(|path| path.join("CACHEDIR.TAG").is_file() || path.ends_with("target"))
                .map(Path::to_path_buf)
        })
        .or_else(|| configured.and_then(|path| path::absolute(path).ok()))
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target"));
    root.join("test-fixtures").join(name)
}
