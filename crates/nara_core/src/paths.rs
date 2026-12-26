//! OS-level user data, shared cache, GPU pipeline cache, and runtime IPC directories.
//!
//! All path lookups enforce absolute paths for environment overrides and return `None` on
//! platforms without a desktop user filesystem (such as `wasm32-unknown-unknown`).

use std::{env, path::PathBuf};

/// Environment variable overriding the shared L2 Derived Data Cache (`NIC1 v1`) root directory.
pub const SHARED_CACHE_DIR_ENV: &str = "NARA_SHARED_CACHE_DIR";
/// Environment variable controlling L2 Shared DDC mode (`read-write`, `read-only`, `off`).
pub const SHARED_CACHE_MODE_ENV: &str = "NARA_SHARED_CACHE_MODE";
/// Environment variable overriding the L2 Shared DDC size budget in bytes.
pub const SHARED_CACHE_MAX_BYTES_ENV: &str = "NARA_SHARED_CACHE_MAX_BYTES";
/// Environment variable overriding the desktop GPU pipeline cache (`NPLC v1`) directory.
pub const PIPELINE_CACHE_DIR_ENV: &str = "NARA_PIPELINE_CACHE_DIR";
/// Environment variable toggling desktop GPU pipeline cache persistence (`0`/`false`/`off` disables).
pub const PIPELINE_CACHE_ENV: &str = "NARA_PIPELINE_CACHE";
/// Environment variable overriding the parent directory for Editor Control IPC sockets/endpoints.
pub const EDITOR_IPC_DIR_ENV: &str = "NARA_EDITOR_IPC_DIR";

/// Default L2 Shared DDC size budget (4 GiB).
pub const DEFAULT_SHARED_DDC_MAX_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Access policy for the OS-level L2 Shared Derived Data Cache (`NIC1 v1`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SharedDdcMode {
    /// Read from L2 on L1 miss and populate L2 best-effort on fresh imports.
    #[default]
    ReadWrite,
    /// Read from L2 on L1 miss without writing new entries back to L2.
    ReadOnly,
    /// Disable L2 Shared DDC lookups and writes (use project-local L1 only).
    Off,
}

impl SharedDdcMode {
    /// Parses a mode token (`rw`/`read-write`, `ro`/`read-only`, `off`/`0`/`false`/`disabled`).
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "rw" | "read-write" | "read_write" | "readwrite" => Some(Self::ReadWrite),
            "ro" | "read-only" | "read_only" | "readonly" => Some(Self::ReadOnly),
            "off" | "0" | "false" | "no" | "disabled" => Some(Self::Off),
            _ => None,
        }
    }

    /// Returns `true` when L2 lookups are allowed.
    #[must_use]
    pub const fn allows_read(self) -> bool {
        !matches!(self, Self::Off)
    }

    /// Returns `true` when L2 population writes are allowed.
    #[must_use]
    pub const fn allows_write(self) -> bool {
        matches!(self, Self::ReadWrite)
    }
}

/// Returns the platform's per-user application data root directory:
/// - Windows: `%LOCALAPPDATA%`
/// - macOS: `$HOME/Library/Application Support`
/// - Linux / BSD: `$XDG_DATA_HOME` or `$HOME/.local/share`
#[must_use]
pub fn user_data_dir() -> Option<PathBuf> {
    if cfg!(windows) {
        absolute_env_path("LOCALAPPDATA")
    } else if cfg!(target_os = "macos") {
        absolute_env_path("HOME").map(|home| home.join("Library/Application Support"))
    } else if cfg!(any(
        target_os = "linux",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "netbsd",
        target_os = "openbsd"
    )) {
        absolute_env_path("XDG_DATA_HOME")
            .or_else(|| absolute_env_path("HOME").map(|home| home.join(".local/share")))
    } else {
        None
    }
}

/// Returns the platform's per-user cache root directory:
/// - Windows: `%LOCALAPPDATA%`
/// - macOS: `$HOME/Library/Caches`
/// - Linux / BSD: `$XDG_CACHE_HOME` or `$HOME/.cache`
#[must_use]
pub fn user_cache_dir() -> Option<PathBuf> {
    if cfg!(windows) {
        absolute_env_path("LOCALAPPDATA")
    } else if cfg!(target_os = "macos") {
        absolute_env_path("HOME").map(|home| home.join("Library/Caches"))
    } else if cfg!(any(
        target_os = "linux",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "netbsd",
        target_os = "openbsd"
    )) {
        absolute_env_path("XDG_CACHE_HOME")
            .or_else(|| absolute_env_path("HOME").map(|home| home.join(".cache")))
    } else {
        None
    }
}

/// Returns Nara's per-user cache namespace (`<user_cache_dir>/nara`).
#[must_use]
pub fn nara_user_cache_dir() -> Option<PathBuf> {
    user_cache_dir().map(|dir| dir.join("nara"))
}

/// Returns the configured L2 Shared DDC directory:
/// `$NARA_SHARED_CACHE_DIR` (when absolute) or `<user_cache_dir>/nara/ddc/nic1`.
#[must_use]
pub fn shared_ddc_dir() -> Option<PathBuf> {
    absolute_env_path(SHARED_CACHE_DIR_ENV)
        .or_else(|| nara_user_cache_dir().map(|dir| dir.join("ddc").join("nic1")))
}

/// Returns the active L2 Shared DDC mode from `$NARA_SHARED_CACHE_MODE` (default [`SharedDdcMode::ReadWrite`]).
#[must_use]
pub fn shared_ddc_mode() -> SharedDdcMode {
    env::var(SHARED_CACHE_MODE_ENV)
        .ok()
        .as_deref()
        .and_then(SharedDdcMode::parse)
        .unwrap_or_default()
}

/// Returns the L2 Shared DDC directory and access mode when enabled (`mode != Off`).
#[must_use]
pub fn active_shared_ddc() -> Option<(PathBuf, SharedDdcMode)> {
    let mode = shared_ddc_mode();
    if !mode.allows_read() {
        return None;
    }
    shared_ddc_dir().map(|dir| (dir, mode))
}

/// Returns the L2 Shared DDC size budget in bytes from `$NARA_SHARED_CACHE_MAX_BYTES`,
/// defaulting to [`DEFAULT_SHARED_DDC_MAX_BYTES`] (4 GiB).
#[must_use]
pub fn shared_ddc_max_bytes() -> u64 {
    env::var(SHARED_CACHE_MAX_BYTES_ENV)
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|&bytes| bytes > 0)
        .unwrap_or(DEFAULT_SHARED_DDC_MAX_BYTES)
}

/// Returns `true` unless `$NARA_PIPELINE_CACHE` explicitly disables pipeline cache persistence.
#[must_use]
pub fn pipeline_cache_enabled() -> bool {
    env::var(PIPELINE_CACHE_ENV)
        .ok()
        .is_none_or(|raw| parse_toggle_enabled(&raw))
}

/// Returns the desktop GPU pipeline cache directory (`NPLC v1`):
/// `$NARA_PIPELINE_CACHE_DIR` (when absolute) or `<user_cache_dir>/nara/pipelines`.
#[must_use]
pub fn pipeline_cache_dir() -> Option<PathBuf> {
    absolute_env_path(PIPELINE_CACHE_DIR_ENV)
        .or_else(|| nara_user_cache_dir().map(|dir| dir.join("pipelines")))
}

/// Returns the active desktop GPU pipeline cache directory when enabled.
#[must_use]
pub fn active_pipeline_cache_dir() -> Option<PathBuf> {
    pipeline_cache_enabled().then(pipeline_cache_dir).flatten()
}

/// Returns the parent directory for Editor Control IPC endpoints:
/// `$NARA_EDITOR_IPC_DIR` -> `$XDG_RUNTIME_DIR` -> `std::env::temp_dir()`.
#[must_use]
pub fn editor_ipc_dir() -> Option<PathBuf> {
    absolute_env_path(EDITOR_IPC_DIR_ENV)
        .or_else(|| absolute_env_path("XDG_RUNTIME_DIR"))
        .or_else(|| {
            let temp = env::temp_dir();
            temp.is_absolute().then_some(temp)
        })
}

fn absolute_env_path(name: &str) -> Option<PathBuf> {
    env::var_os(name)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

fn parse_toggle_enabled(raw: &str) -> bool {
    !matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "0" | "false" | "off" | "no" | "disabled"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_ddc_mode_parses_known_spellings_and_rejects_unknown() {
        assert_eq!(SharedDdcMode::parse("rw"), Some(SharedDdcMode::ReadWrite));
        assert_eq!(
            SharedDdcMode::parse(" Read-Write "),
            Some(SharedDdcMode::ReadWrite)
        );
        assert_eq!(
            SharedDdcMode::parse("read_only"),
            Some(SharedDdcMode::ReadOnly)
        );
        assert_eq!(SharedDdcMode::parse("ro"), Some(SharedDdcMode::ReadOnly));
        assert_eq!(SharedDdcMode::parse("off"), Some(SharedDdcMode::Off));
        assert_eq!(SharedDdcMode::parse("0"), Some(SharedDdcMode::Off));
        assert_eq!(SharedDdcMode::parse("disabled"), Some(SharedDdcMode::Off));
        assert_eq!(SharedDdcMode::parse("bogus"), None);

        assert!(SharedDdcMode::ReadWrite.allows_read());
        assert!(SharedDdcMode::ReadWrite.allows_write());
        assert!(SharedDdcMode::ReadOnly.allows_read());
        assert!(!SharedDdcMode::ReadOnly.allows_write());
        assert!(!SharedDdcMode::Off.allows_read());
        assert!(!SharedDdcMode::Off.allows_write());
    }

    #[test]
    fn pipeline_cache_toggle_parser_accepts_false_spellings() {
        assert!(!parse_toggle_enabled("0"));
        assert!(!parse_toggle_enabled("false"));
        assert!(!parse_toggle_enabled(" OFF "));
        assert!(!parse_toggle_enabled("no"));
        assert!(!parse_toggle_enabled("disabled"));
        assert!(parse_toggle_enabled("1"));
        assert!(parse_toggle_enabled("true"));
        assert!(parse_toggle_enabled(""));
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn desktop_standard_directories_are_absolute_when_present() {
        if let Some(data) = user_data_dir() {
            assert!(
                data.is_absolute(),
                "user_data_dir must be absolute: {data:?}"
            );
        }
        if let Some(cache) = user_cache_dir() {
            assert!(
                cache.is_absolute(),
                "user_cache_dir must be absolute: {cache:?}"
            );
            assert_eq!(
                nara_user_cache_dir().as_deref(),
                Some(cache.join("nara").as_path())
            );
        }
        if let Some(ipc) = editor_ipc_dir() {
            assert!(
                ipc.is_absolute(),
                "editor_ipc_dir must be absolute: {ipc:?}"
            );
        }
    }
}
