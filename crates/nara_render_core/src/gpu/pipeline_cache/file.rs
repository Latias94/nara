use std::{
    fs::{self, File},
    io::{self, Read},
    path::Path,
};

// NPLC v1 stores magic, version (u32 LE), identity, payload length (u64 LE), and payload digest.
const PREFIX: [u8; 8] = *b"NPLC\x01\0\0\0";
const IDENTITY_OFFSET: usize = PREFIX.len();
const LENGTH_OFFSET: usize = IDENTITY_OFFSET + blake3::OUT_LEN;
const DIGEST_OFFSET: usize = LENGTH_OFFSET + size_of::<u64>();
const HEADER_BYTES: usize = DIGEST_OFFSET + blake3::OUT_LEN;
const MAX_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;

pub(super) fn identity(adapter: &wgpu::AdapterInfo, shader: blake3::Hash) -> blake3::Hash {
    let mut hash = blake3::Hasher::new_keyed(shader.as_bytes());
    hash.update(b"nara.pipeline-cache.identity.v1");
    hash.update(&adapter.vendor.to_le_bytes());
    hash.update(&adapter.device.to_le_bytes());
    for field in [
        adapter.backend.to_str(),
        adapter.driver.as_str(),
        adapter.driver_info.as_str(),
    ] {
        hash.update(&(field.len() as u64).to_le_bytes());
        hash.update(field.as_bytes());
    }
    hash.finalize()
}

pub(super) fn read(path: &Path, identity: blake3::Hash) -> Option<Vec<u8>> {
    if !fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let file = File::open(path).ok()?;
    let file_len = file.metadata().ok()?.len();
    read_payload(file, file_len, identity)
}

fn read_payload(mut reader: impl Read, file_len: u64, identity: blake3::Hash) -> Option<Vec<u8>> {
    let mut header = [0; HEADER_BYTES];
    reader.read_exact(&mut header).ok()?;
    if header[..IDENTITY_OFFSET] != PREFIX
        || &header[IDENTITY_OFFSET..LENGTH_OFFSET] != identity.as_bytes()
    {
        return None;
    }
    let length = u64::from_le_bytes(header[LENGTH_OFFSET..DIGEST_OFFSET].try_into().ok()?);
    let payload_len = usize::try_from(length).ok()?;
    if !(1..=MAX_PAYLOAD_BYTES).contains(&payload_len)
        || file_len != (HEADER_BYTES + payload_len) as u64
    {
        return None;
    }

    let mut payload = Vec::new();
    payload.try_reserve_exact(payload_len).ok()?;
    payload.resize(payload_len, 0);
    reader.read_exact(&mut payload).ok()?;
    if !matches!(
        reader.read_exact(&mut [0]),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof
    ) || &header[DIGEST_OFFSET..] != blake3::hash(&payload).as_bytes()
    {
        return None;
    }
    Some(payload)
}

pub(super) fn write(path: &Path, identity: blake3::Hash, payload: &[u8]) -> io::Result<()> {
    nara_core::vfs::reject_link_components(path)?;
    let encoded = encode(identity, payload)?;
    write_encoded(path, &encoded)
}

pub(super) fn write_creating_dir(
    path: &Path,
    identity: blake3::Hash,
    payload: &[u8],
) -> io::Result<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        nara_core::vfs::reject_link_components(parent)?;
        fs::create_dir_all(parent)?;
        nara_core::vfs::reject_link_components(parent)?;
    }
    write(path, identity, payload)
}

fn write_encoded(path: &Path, encoded: &[u8]) -> io::Result<()> {
    #[cfg(windows)]
    {
        const MAX_ATTEMPTS: usize = 4;
        for attempt in 0..MAX_ATTEMPTS {
            match nara_core::vfs::write_atomic_ephemeral(path, encoded) {
                Ok(()) => return Ok(()),
                Err(error)
                    if attempt + 1 < MAX_ATTEMPTS
                        && is_transient_windows_replace_error(path, &error) =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(2 << attempt));
                }
                Err(error) => return Err(error),
            }
        }
        unreachable!("atomic pipeline cache write loop returns on the final attempt")
    }
    #[cfg(not(windows))]
    {
        nara_core::vfs::write_atomic_ephemeral(path, encoded)
    }
}

#[cfg(windows)]
fn is_transient_windows_replace_error(path: &Path, error: &io::Error) -> bool {
    const ERROR_SHARING_VIOLATION: i32 = 32;
    let is_dir = fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir());
    !is_dir
        && (error.kind() == io::ErrorKind::PermissionDenied
            || error.raw_os_error() == Some(ERROR_SHARING_VIOLATION))
}

fn encode(identity: blake3::Hash, payload: &[u8]) -> io::Result<Vec<u8>> {
    if !(1..=MAX_PAYLOAD_BYTES).contains(&payload.len()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "pipeline cache payload must be between 1 byte and 64 MiB",
        ));
    }
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(HEADER_BYTES + payload.len())
        .map_err(io::Error::other)?;
    bytes.extend_from_slice(&PREFIX);
    bytes.extend_from_slice(identity.as_bytes());
    bytes.extend_from_slice(&(payload.len() as u64).to_le_bytes());
    bytes.extend_from_slice(blake3::hash(payload).as_bytes());
    bytes.extend_from_slice(payload);
    Ok(bytes)
}

#[cfg(test)]
#[path = "../../../tests/unit/gpu/pipeline_cache/file.rs"]
mod tests;
