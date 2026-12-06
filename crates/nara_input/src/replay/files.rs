use std::{
    fs::OpenOptions,
    io::{self, Read},
    path::Path,
};

use super::MAX_REPLAY_JSON_BYTES;

/// Reads replay JSON from a regular native file with a cap that also applies if the file grows.
pub fn read_replay_json(path: &Path) -> io::Result<Vec<u8>> {
    let regular_file = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular replay file",
        )
    };
    #[cfg(windows)]
    if !path.metadata()?.is_file() {
        return Err(regular_file());
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(nonblocking_flag()?);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(regular_file());
    }
    let limit = u64::from(MAX_REPLAY_JSON_BYTES);
    let too_large = || io::Error::new(io::ErrorKind::FileTooLarge, "replay JSON exceeds 64 MiB");
    if metadata.len() > limit {
        return Err(too_large());
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(too_large());
    }
    Ok(bytes)
}

#[cfg(unix)]
fn nonblocking_flag() -> io::Result<i32> {
    use std::env::consts::{ARCH, OS};

    // O_NONBLOCK varies by Unix ABI. Unknown targets fail before opening a path.
    Ok(match (OS, ARCH) {
        ("linux", "mips" | "mips64" | "mips32r6" | "mips64r6") => 0x80,
        ("linux", "sparc" | "sparc64") => 0x4000,
        ("linux" | "android" | "emscripten" | "l4re" | "nuttx", _) => 0x800,
        ("aix" | "dragonfly" | "freebsd" | "netbsd" | "openbsd", _) => 0x4,
        ("haiku" | "illumos" | "nto" | "solaris", _) => 0x80,
        ("cygwin" | "espidf" | "vita" | "vxworks", _) => 0x4000,
        ("fuchsia", _) => 0x10,
        ("hurd", _) => 0x8,
        ("redox", _) => 0x40000,
        _ if cfg!(target_vendor = "apple") => 0x4,
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "unknown Unix O_NONBLOCK flag",
            ));
        }
    })
}
