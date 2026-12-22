use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use serde_json::{from_slice as decode_json, to_vec as encode_json};

use super::super::{
    EDITOR_IPC_PROTOCOL_VERSION, EditorIpcEndpointRecord, EditorIpcErrorCode, EditorIpcHandshake,
    EditorIpcHandshakeAck,
};
use super::{EditorIpcError, io_error, native::PrivateDirectory};
use crate::local_ipc::{ZeroizingBytes, constant_time_eq, zeroize_str};

const DIRECTORY_NAME: &str = "nara-editor-control";
const MAX_DISCOVERY_BYTES: u64 = 4096;
const LOCK_TIMEOUT: Duration = Duration::from_secs(2);
const HALF_TOKEN_HEX_BYTES: usize = 32;

/// Hashes the canonical workspace directory with BLAKE3 and encodes it as lowercase hex.
/// The input is the native path bytes on Unix and UTF-16LE code units on Windows.
pub fn workspace_hash(workspace_root: &Path) -> Result<String, EditorIpcError> {
    let canonical = workspace_root
        .canonicalize()
        .map_err(|error| io_error("resolve control workspace", error))?;
    if !canonical.is_dir() {
        return Err(EditorIpcError::new(
            EditorIpcErrorCode::InvalidRequest,
            "control workspace must be a directory",
        ));
    }
    #[cfg(unix)]
    let digest = {
        use std::os::unix::ffi::OsStrExt as _;
        blake3::hash(canonical.as_os_str().as_bytes())
    };
    #[cfg(windows)]
    let digest = {
        use std::os::windows::ffi::OsStrExt as _;
        let bytes: Vec<_> = canonical
            .as_os_str()
            .encode_wide()
            .flat_map(u16::to_le_bytes)
            .collect();
        blake3::hash(&bytes)
    };
    Ok(digest.to_hex().to_string())
}

/// Computes the discovery path without creating or reading an endpoint record.
pub fn discovery_path(
    runtime_dir: &Path,
    workspace_root: &Path,
) -> Result<PathBuf, EditorIpcError> {
    Ok(runtime_dir
        .join(DIRECTORY_NAME)
        .join(record_name(&workspace_hash(workspace_root)?)))
}

pub(super) fn open_directory(
    runtime_dir: &Path,
    create: bool,
) -> Result<PrivateDirectory, EditorIpcError> {
    if create {
        fs::create_dir_all(runtime_dir)
            .map_err(|error| io_error("create control runtime directory", error))?;
    }
    let runtime_dir = runtime_dir
        .canonicalize()
        .map_err(|error| io_error("resolve control runtime directory", error))?;
    PrivateDirectory::open(runtime_dir.join(DIRECTORY_NAME), create)
        .map_err(|error| private_access_error("open private control directory", error))
}

// This JSON wrapper stays inside the private directory. The `endpoint` field uses the shared DTO.
#[derive(Deserialize, Serialize)]
pub(super) struct Discovery {
    pub(super) endpoint: EditorIpcEndpointRecord,
    pub(super) client_half_token_hex: String,
    pub(super) server_half_token_hex: String,
}

impl Discovery {
    fn verify(&self, workspace_hash: &str) -> Result<(), EditorIpcError> {
        self.verify_identity(
            self.endpoint.protocol_version,
            workspace_hash,
            &self.endpoint.owner_nonce,
            self.endpoint.boot_epoch,
        )?;
        if !valid_half(&self.endpoint.owner_nonce)
            || !valid_half(&self.client_half_token_hex)
            || !valid_half(&self.server_half_token_hex)
            || matches_half(&self.client_half_token_hex, &self.server_half_token_hex)
        {
            return Err(auth_failed());
        }
        Ok(())
    }

    pub(super) fn handshake(&self) -> EditorIpcHandshake {
        EditorIpcHandshake {
            protocol_version: self.endpoint.protocol_version,
            workspace_hash: self.endpoint.workspace_hash.clone(),
            owner_nonce: self.endpoint.owner_nonce.clone(),
            boot_epoch: self.endpoint.boot_epoch,
            half_token_hex: self.client_half_token_hex.clone(),
        }
    }

    pub(super) fn acknowledgment(&self) -> EditorIpcHandshakeAck {
        EditorIpcHandshakeAck {
            protocol_version: self.endpoint.protocol_version,
            workspace_hash: self.endpoint.workspace_hash.clone(),
            owner_nonce: self.endpoint.owner_nonce.clone(),
            boot_epoch: self.endpoint.boot_epoch,
            half_token_hex: self.server_half_token_hex.clone(),
        }
    }

    pub(super) fn verify_handshake(
        &self,
        hello: &EditorIpcHandshake,
    ) -> Result<(), EditorIpcError> {
        self.verify_identity(
            hello.protocol_version,
            &hello.workspace_hash,
            &hello.owner_nonce,
            hello.boot_epoch,
        )?;
        if !matches_half(&self.client_half_token_hex, &hello.half_token_hex) {
            return Err(auth_failed());
        }
        Ok(())
    }

    pub(super) fn verify_acknowledgment(
        &self,
        ack: &EditorIpcHandshakeAck,
    ) -> Result<(), EditorIpcError> {
        self.verify_identity(
            ack.protocol_version,
            &ack.workspace_hash,
            &ack.owner_nonce,
            ack.boot_epoch,
        )?;
        if !matches_half(&self.server_half_token_hex, &ack.half_token_hex) {
            return Err(auth_failed());
        }
        Ok(())
    }

    fn verify_identity(
        &self,
        version: u32,
        workspace_hash: &str,
        owner_nonce: &str,
        boot_epoch: u64,
    ) -> Result<(), EditorIpcError> {
        if version != EDITOR_IPC_PROTOCOL_VERSION {
            return Err(EditorIpcError::new(
                EditorIpcErrorCode::ProtocolMismatch,
                format!(
                    "unsupported editor control protocol version {version} (expected {EDITOR_IPC_PROTOCOL_VERSION})"
                ),
            ));
        }
        if workspace_hash != self.endpoint.workspace_hash
            || !matches_half(&self.endpoint.owner_nonce, owner_nonce)
            || boot_epoch != self.endpoint.boot_epoch
        {
            return Err(auth_failed());
        }
        Ok(())
    }
}

fn valid_half(value: &str) -> bool {
    value.len() == HALF_TOKEN_HEX_BYTES
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

impl Drop for Discovery {
    fn drop(&mut self) {
        zeroize_str(&mut self.client_half_token_hex);
        zeroize_str(&mut self.server_half_token_hex);
        zeroize_str(&mut self.endpoint.owner_nonce);
    }
}

fn matches_half(expected: &str, supplied: &str) -> bool {
    constant_time_eq(expected.as_bytes(), supplied.as_bytes())
}

fn auth_failed() -> EditorIpcError {
    EditorIpcError::new(
        EditorIpcErrorCode::AuthFailed,
        "invalid editor control identity or proof",
    )
}

fn private_access_error(action: &str, error: io::Error) -> EditorIpcError {
    if error.kind() == io::ErrorKind::NotFound {
        return io_error(action, error);
    }
    EditorIpcError::new(EditorIpcErrorCode::AuthFailed, format!("{action}: {error}"))
}

fn record_name(workspace_hash: &str) -> String {
    format!("{workspace_hash}.v2.json")
}

fn read_record(directory: &PrivateDirectory, name: &str) -> Result<Discovery, EditorIpcError> {
    let file = directory
        .open_file(name)
        .map_err(|error| private_access_error("open private control discovery record", error))?;
    let mut bytes = ZeroizingBytes::default();
    file.take(MAX_DISCOVERY_BYTES + 1)
        .read_to_end(bytes.as_vec_mut())
        .map_err(|error| io_error("read control discovery record", error))?;
    if bytes.len() as u64 > MAX_DISCOVERY_BYTES {
        return Err(EditorIpcError::new(
            EditorIpcErrorCode::PayloadTooLarge,
            "control discovery record exceeds its size limit",
        ));
    }
    decode_json(&bytes).map_err(|_| {
        EditorIpcError::new(
            EditorIpcErrorCode::InvalidFrame,
            "invalid control discovery JSON",
        )
    })
}

pub(super) fn read(
    directory: &PrivateDirectory,
    workspace_hash: &str,
) -> Result<Discovery, EditorIpcError> {
    let info = match read_record(directory, &record_name(workspace_hash)) {
        Ok(info) => info,
        Err(error) if error.code == EditorIpcErrorCode::NotFound => {
            // Only diagnose an older publisher. Never connect through an unversioned path.
            if let Ok(legacy) = read_record(directory, &format!("{workspace_hash}.json"))
                && legacy.endpoint.workspace_hash == workspace_hash
                && legacy.endpoint.protocol_version != EDITOR_IPC_PROTOCOL_VERSION
            {
                legacy.verify(workspace_hash)?;
            }
            return Err(error);
        }
        Err(error) => return Err(error),
    };
    info.verify(workspace_hash)?;
    Ok(info)
}

pub(super) struct Publication {
    pub(super) info: Discovery,
    path: PathBuf,
    name: String,
    directory: PrivateDirectory,
}

impl Publication {
    pub(super) fn publish(
        runtime_dir: &Path,
        directory: PrivateDirectory,
        info: Discovery,
    ) -> Result<Self, EditorIpcError> {
        let hash = &info.endpoint.workspace_hash;
        info.verify(hash)?;
        let name = record_name(hash);
        Self::publish_record(runtime_dir, directory, info, name)
    }

    fn publish_record(
        runtime_dir: &Path,
        directory: PrivateDirectory,
        info: Discovery,
        name: String,
    ) -> Result<Self, EditorIpcError> {
        let hash = &info.endpoint.workspace_hash;
        let path = runtime_dir.join(DIRECTORY_NAME).join(&name);
        let bytes = ZeroizingBytes::new(encode_json(&info).map_err(|_| {
            EditorIpcError::new(
                EditorIpcErrorCode::Internal,
                "cannot encode control discovery record",
            )
        })?);
        let temporary_name = format!(".{}.tmp", info.endpoint.owner_nonce);
        let mut file = directory
            .create_file(&temporary_name)
            .map_err(|error| io_error("create private control staging file", error))?;
        let publish_error = |error| io_error("publish control discovery record", error);
        let result = (|| {
            file.write_all(&bytes).map_err(publish_error)?;
            file.sync_all().map_err(publish_error)?;
            drop(file);
            let _lock = lock_workspace(&directory, hash).map_err(publish_error)?;
            if read_record(&directory, &name).is_ok_and(|current| {
                &current.endpoint.workspace_hash == hash
                    && current.endpoint.boot_epoch > info.endpoint.boot_epoch
            }) {
                return Err(EditorIpcError::new(
                    EditorIpcErrorCode::Conflict,
                    "a newer editor boot epoch is already published for this workspace",
                ));
            }
            directory
                .replace(&temporary_name, &name)
                .map_err(publish_error)?;
            directory.sync_entries().map_err(publish_error)
        })();
        if let Err(error) = result {
            let _ = directory.remove(&temporary_name);
            return Err(error);
        }
        Ok(Self {
            info,
            path,
            name,
            directory,
        })
    }

    #[cfg(test)]
    pub(super) fn publish_v1(
        runtime_dir: &Path,
        directory: PrivateDirectory,
        mut info: Discovery,
    ) -> Result<Self, EditorIpcError> {
        info.endpoint.protocol_version = 1;
        let name = format!("{}.json", info.endpoint.workspace_hash);
        Self::publish_record(runtime_dir, directory, info, name)
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Publication {
    fn drop(&mut self) {
        if let Ok(_lock) = lock_workspace(&self.directory, &self.info.endpoint.workspace_hash)
            && let Ok(current) = read_record(&self.directory, &self.name)
            && current.endpoint == self.info.endpoint
        {
            let _ = self.directory.remove(&self.name);
        }
    }
}

fn lock_workspace(directory: &PrivateDirectory, workspace_hash: &str) -> io::Result<File> {
    // Keep the lock file in place across owners, so all publishers lock the same object.
    let name = format!("{workspace_hash}.lock");
    let lock = match directory.create_file(&name) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => directory.open_file(&name)?,
        Err(error) => return Err(error),
    };
    let deadline = Instant::now() + LOCK_TIMEOUT;
    if !nara_core::vfs::wait_for_lock(|| lock.try_lock(), || Instant::now() >= deadline)? {
        return Err(io::ErrorKind::TimedOut.into());
    }
    Ok(lock)
}
