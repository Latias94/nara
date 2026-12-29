use nara_dev_protocol::editor_ipc::{
    AuthoringConflictWire, EditorControlEnvelope, EditorControlRequest as Request,
    EditorControlResponse as Response, EditorIpcErrorCode, MAX_AUTHORING_LEASE_PATHS,
    MAX_AUTHORING_LEASE_TTL_MS, default_host_runtime_dir,
    transport::{DiscoveredEndpoint, EditorControlClient, EditorIpcError},
};
use std::{
    io,
    path::Path,
    time::{Duration, Instant},
};

#[derive(Debug, thiserror::Error)]
pub enum AuthoringLeaseError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Editor(#[from] EditorIpcError),
    #[error("Editor refused the authoring write lease: {0:?}")]
    Conflict(Vec<AuthoringConflictWire>),
    #[error("Editor returned an incomplete or expired authoring lease")]
    InvalidLease,
}

pub struct AuthoringLease {
    client: EditorControlClient,
    ids: Vec<String>,
    next_request: u64,
    deadline: Instant,
}

impl AuthoringLease {
    pub fn acquire(
        project: &Path,
        explicit: Option<&Path>,
        client_prefix: &str,
        paths: &[String],
    ) -> Result<Option<Self>, AuthoringLeaseError> {
        let runtime = explicit.map_or_else(default_host_runtime_dir, Path::to_owned);
        if !runtime.is_absolute() {
            return Err(EditorIpcError::new(
                EditorIpcErrorCode::InvalidRequest,
                "Expected an absolute IPC directory",
            )
            .into());
        }
        if paths.is_empty() {
            return Ok(None);
        }
        let endpoint = match DiscoveredEndpoint::discover(&runtime, project) {
            Err(err) if explicit.is_none() && err.code == EditorIpcErrorCode::NotFound => {
                return Ok(None);
            }
            result => result?,
        };
        // Keep asset/sidecar pairs and case aliases in the same conflict domain, even
        // when a batch boundary would split them. One representative leases the pair.
        let mut expected = paths.to_vec();
        expected.sort();
        let mut seen = std::collections::BTreeSet::new();
        expected.retain(|path| {
            let key = path.to_lowercase();
            seen.insert(key.strip_suffix(".meta").unwrap_or(&key).to_owned())
        });
        let mut guard = Self {
            client: endpoint.connect()?,
            ids: Vec::new(),
            next_request: 1,
            deadline: Instant::now() + Duration::from_millis(MAX_AUTHORING_LEASE_TTL_MS),
        };
        for chunk in expected.chunks(MAX_AUTHORING_LEASE_PATHS) {
            let request = Request::AcquireAuthoringLease {
                client_id: format!("{client_prefix}-{}", nara_core::identity::try_uuid_v7()?),
                paths: chunk.to_vec(),
                ttl_ms: MAX_AUTHORING_LEASE_TTL_MS,
            };
            let request_id = guard.next_request;
            guard.next_request += 1;
            let start = Instant::now();
            match guard
                .client
                .request(EditorControlEnvelope {
                    request_id,
                    request,
                })?
                .response
            {
                Response::AuthoringLeaseGranted {
                    lease_id,
                    expires_in_ms,
                    paths: mut granted,
                } => {
                    if lease_id.is_empty() {
                        return Err(AuthoringLeaseError::InvalidLease);
                    }
                    guard.ids.push(lease_id);
                    guard.deadline = guard.deadline.min(
                        start
                            + Duration::from_millis(expires_in_ms.min(MAX_AUTHORING_LEASE_TTL_MS)),
                    );
                    granted.sort();
                    if granted != chunk {
                        return Err(AuthoringLeaseError::InvalidLease);
                    }
                    guard.check()?;
                }
                Response::AuthoringLeaseDenied { conflicts } => {
                    return Err(AuthoringLeaseError::Conflict(conflicts));
                }
                Response::Error { code, message } => {
                    return Err(EditorIpcError::new(code, message).into());
                }
                _ => return Err(AuthoringLeaseError::InvalidLease),
            }
        }
        Ok(Some(guard))
    }

    pub fn check(&self) -> Result<(), AuthoringLeaseError> {
        if Instant::now() >= self.deadline {
            return Err(AuthoringLeaseError::InvalidLease);
        }
        Ok(())
    }

    /// Release all chunks within one budget. The editor also expires abandoned leases.
    pub fn release(mut self, timeout: Duration) -> Result<(), AuthoringLeaseError> {
        self.release_until(Instant::now().checked_add(timeout).unwrap_or(self.deadline))
    }

    fn release_until(&mut self, deadline: Instant) -> Result<(), AuthoringLeaseError> {
        for lease_id in std::mem::take(&mut self.ids) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::from(io::ErrorKind::TimedOut).into());
            }
            let reply = self.client.request_with_timeout(
                EditorControlEnvelope {
                    request_id: self.next_request,
                    request: Request::ReleaseAuthoringLease {
                        lease_id: lease_id.clone(),
                    },
                },
                remaining,
            )?;
            match reply.response {
                Response::AuthoringLeaseReleased { lease_id: id, .. } if id == lease_id => (),
                Response::Error { code, message } => {
                    return Err(EditorIpcError::new(code, message).into());
                }
                _ => return Err(AuthoringLeaseError::InvalidLease),
            }
            self.next_request += 1;
        }
        Ok(())
    }
}

/// Total shared budget across all lease chunks when releasing inside `Drop`.
/// Bounded well below the old per-chunk 2s loop while giving 60Hz editor UI
/// frames and loaded CI hosts ample room to answer the local release RPC.
const DROP_RELEASE_BUDGET: Duration = Duration::from_millis(500);

impl Drop for AuthoringLease {
    fn drop(&mut self) {
        if !self.ids.is_empty() {
            let _ = self.release_until(Instant::now() + DROP_RELEASE_BUDGET);
        }
    }
}
