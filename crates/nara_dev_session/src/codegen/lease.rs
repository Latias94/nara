use super::{CodegenError, CodegenFileChange};
use nara_dev_protocol::editor_ipc::{
    EditorControlEnvelope, EditorControlRequest as Request, EditorControlResponse as Response,
    EditorIpcErrorCode, MAX_AUTHORING_LEASE_TTL_MS, default_host_runtime_dir,
    transport::{DiscoveredEndpoint, EditorControlClient, EditorIpcError},
};
use std::{
    path::Path,
    time::{Duration, Instant},
};

pub(super) struct Lease {
    client: EditorControlClient,
    id: String,
    deadline: Instant,
}

impl Lease {
    pub fn acquire(
        project: &Path,
        explicit: Option<&Path>,
        files: &[CodegenFileChange],
    ) -> Result<Option<Self>, CodegenError> {
        let runtime = explicit.map_or_else(default_host_runtime_dir, Path::to_owned);
        if !runtime.is_absolute() {
            return Err(EditorIpcError::new(
                EditorIpcErrorCode::InvalidRequest,
                "Expected an absolute IPC directory",
            )
            .into());
        }
        let endpoint = match DiscoveredEndpoint::discover(&runtime, project) {
            Err(err) if explicit.is_none() && err.code == EditorIpcErrorCode::NotFound => {
                return Ok(None);
            }
            result => result?,
        };
        let mut client = endpoint.connect()?;
        let paths: Vec<_> = files.iter().map(|file| file.path.clone()).collect();
        let request = Request::AcquireAuthoringLease {
            client_id: format!("codegen-{}", nara_core::identity::try_uuid_v7()?),
            paths: paths.clone(),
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
                if granted != paths || guard.id.is_empty() {
                    return Err(CodegenError::InvalidLease);
                }
                guard.check()?;
                Ok(Some(guard))
            }
            Response::AuthoringLeaseDenied { conflicts } => {
                Err(CodegenError::EditorConflict(conflicts))
            }
            Response::Error { code, message } => Err(EditorIpcError::new(code, message).into()),
            _ => Err(CodegenError::InvalidLease),
        }
    }

    pub fn check(&self) -> Result<(), CodegenError> {
        if Instant::now() >= self.deadline {
            return Err(CodegenError::InvalidLease);
        }
        Ok(())
    }
}

impl Drop for Lease {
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
