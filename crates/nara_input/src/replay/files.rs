use std::{
    fs::File,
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
    if !path.metadata()?.is_file() {
        return Err(regular_file());
    }
    let file = File::open(path)?;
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
