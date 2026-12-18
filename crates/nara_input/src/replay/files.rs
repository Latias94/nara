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
    check_envelope(&bytes)?;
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

// The byte reader is shared by logs and verification reports. The caller owns the JSON codec.
// Inspect only top-level keys here, skipping quoted strings and nested values without allocating.
fn check_envelope(bytes: &[u8]) -> io::Result<()> {
    let invalid = |message| io::Error::new(io::ErrorKind::InvalidData, message);
    let mut input = bytes.trim_ascii();
    if !input.starts_with(b"{") {
        return Err(invalid("expected a replay object with schema_version"));
    }
    let mut depth = 0_usize;
    let mut version = None;
    while let Some((&byte, rest)) = input.split_first() {
        input = rest;
        match byte {
            b'{' | b'[' => depth += 1,
            b'}' | b']' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    break;
                }
            }
            b'"' => {
                let mut escaped = false;
                let end = input
                    .iter()
                    .position(|&b| {
                        let close = b == b'"' && !escaped;
                        escaped = b == b'\\' && !escaped;
                        close
                    })
                    .ok_or_else(|| invalid("unterminated replay JSON string"))?;
                let text = &input[..end];
                input = &input[end + 1..];
                if depth != 1 || !is_version_key(text) {
                    continue;
                }
                let Some(value) = input.trim_ascii_start().strip_prefix(b":") else {
                    continue;
                };
                if version.is_some() {
                    return Err(invalid("duplicate replay schema_version"));
                }
                let value = value
                    .split(|&b| matches!(b, b',' | b'}'))
                    .next()
                    .unwrap_or_default();
                let raw = value.trim_ascii();
                version = std::str::from_utf8(raw)
                    .ok()
                    .filter(|s| !s.starts_with(['+', '0']) || *s == "0")
                    .and_then(|s| s.parse::<u32>().ok());
                if version.is_none() {
                    return Err(invalid("invalid replay schema_version"));
                }
            }
            _ => {}
        }
    }
    let version = version.ok_or_else(|| invalid("missing replay schema_version"))?;
    super::log::check_version(version).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

fn is_version_key(mut key: &[u8]) -> bool {
    for &byte in b"schema_version" {
        if let Some(rest) = key.strip_prefix(&[byte]) {
            key = rest;
        } else if let Some([a, b, c, d, rest @ ..]) = key.strip_prefix(br"\u") {
            let digits = [*a, *b, *c, *d];
            let code = std::str::from_utf8(&digits)
                .ok()
                .and_then(|s| u16::from_str_radix(s, 16).ok());
            if code != Some(u16::from(byte)) {
                return false;
            }
            key = rest;
        } else {
            return false;
        }
    }
    key.is_empty()
}

#[test]
fn replay_file_version_must_be_at_the_top_level() {
    check_envelope(br#"{"ticks":[],"schema_version": 1}"#).unwrap();
    check_envelope(br#"{"schema\u005fversion": 1, "ticks":[]}"#).unwrap();
    for invalid in [
        r#"{"ticks":[{"schema_version":1}]}"#,
        r#"{"ticks":[],"schema_version":0}"#,
        r#"{"schema_version":99,"ticks":[]}"#,
        r#"{"schema_version":1,"schema_version":1}"#,
        r#"{"text":"\"schema_version\":1"}"#,
    ] {
        let error = check_envelope(invalid.as_bytes()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("schema_version"));
    }
}
