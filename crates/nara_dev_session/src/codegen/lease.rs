use nara_dev_protocol::editor_ipc::{
    AuthoringConflictWire, EditorControlEnvelope, EditorControlRequest as Request,
    EditorControlResponse as Response, EditorIpcErrorCode, MAX_AUTHORING_LEASE_TTL_MS,
    default_host_runtime_dir,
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
    id: String,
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
        let mut client = endpoint.connect()?;
        let mut expected = paths.to_vec();
        expected.sort();
        expected.dedup();
        let request = Request::AcquireAuthoringLease {
            client_id: format!("{client_prefix}-{}", nara_core::identity::try_uuid_v7()?),
            paths: expected.clone(),
            ttl_ms: MAX_AUTHORING_LEASE_TTL_MS,
        };
        let start = Instant::now();
        match client
            .request(EditorControlEnvelope {
                request_id: 1,
                request,
            })?
            .response
        {
            Response::AuthoringLeaseGranted {
                lease_id,
                expires_in_ms,
                paths: mut granted,
            } => {
                let guard = Self {
                    client,
                    id: lease_id,
                    deadline: start
                        + Duration::from_millis(expires_in_ms.min(MAX_AUTHORING_LEASE_TTL_MS)),
                };
                granted.sort();
                if granted != expected || guard.id.is_empty() {
                    return Err(AuthoringLeaseError::InvalidLease);
                }
                guard.check()?;
                Ok(Some(guard))
            }
            Response::AuthoringLeaseDenied { conflicts } => {
                Err(AuthoringLeaseError::Conflict(conflicts))
            }
            Response::Error { code, message } => Err(EditorIpcError::new(code, message).into()),
            _ => Err(AuthoringLeaseError::InvalidLease),
        }
    }

    pub fn check(&self) -> Result<(), AuthoringLeaseError> {
        if Instant::now() >= self.deadline {
            return Err(AuthoringLeaseError::InvalidLease);
        }
        Ok(())
    }
}

impl Drop for AuthoringLease {
    fn drop(&mut self) {
        let _ = self.client.request_with_timeout(
            EditorControlEnvelope {
                request_id: 2,
                request: Request::ReleaseAuthoringLease {
                    lease_id: std::mem::take(&mut self.id),
                },
            },
            Duration::from_secs(2),
        );
    }
}
