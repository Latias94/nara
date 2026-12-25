//! One persistent JSON-lines worker per trusted project. Only verified descriptors
//! enter the cache. Cached data is for inspection and grants no execution rights.

mod transport;

use super::{ProjectTrust, diagnostics::Diagnostic};
pub use nara_cook::tool_cache::{
    MAX_DESCRIPTOR_ITEMS, MAX_FRAME_BYTES, PROJECT_TOOLS_PROTOCOL_VERSION,
    TOOL_DESCRIPTOR_CACHE_PATH, ToolCacheError, ToolDescribeReport, ToolDescriptorCache,
};
use nara_manifest::TargetCapabilityManifest;
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsString,
    io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};
use transport::Worker;

pub const PROJECT_TOOLS_BINARY: &str = "nara_tools";
const MAX_RESULTS: usize = 256;

#[derive(Debug, thiserror::Error)]
pub enum ProjectToolsError {
    #[error("project tools require explicit project trust")]
    UntrustedProject,
    #[error("another project worker or request is active")]
    Busy,
    #[error("no active project tools generation")]
    Dead,
    #[error("request fence is no longer active")]
    Fenced,
    #[error("unsupported project tools protocol major {0}")]
    ProtocolMismatch(u32),
    #[error("tool project identity mismatch")]
    IdentityMismatch,
    #[error("invalid or incomplete tool descriptor")]
    InvalidDescriptor,
    #[error("unexpected project tool reply or plan scope")]
    InvalidReply,
    #[error("project tool budget exceeded")]
    Budget,
    #[error("project tool deadline exceeded")]
    TimedOut,
    #[error("project tool exited: {stderr}")]
    Exited { stderr: String },
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

type Result<T> = std::result::Result<T, ProjectToolsError>;

impl From<ToolCacheError> for ProjectToolsError {
    fn from(error: ToolCacheError) -> Self {
        match error {
            ToolCacheError::ProtocolMismatch(major) => Self::ProtocolMismatch(major),
            ToolCacheError::IdentityMismatch => Self::IdentityMismatch,
            ToolCacheError::InvalidDescriptor => Self::InvalidDescriptor,
            ToolCacheError::Budget => Self::Budget,
            ToolCacheError::Io(error) => Self::Io(error),
            ToolCacheError::Json(error) => Self::Json(error),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestFence {
    pub session: u64,
    pub generation: u64,
    pub request_id: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Frame<T> {
    pub fence: RequestFence,
    pub body: T,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanScope {
    pub document_stamp: String,
    pub targets: Vec<String>,
    pub permissions: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EditIntent {
    pub target: String,
    pub permission: String,
    pub value: serde_json::Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolRequestStatus {
    Committed,
    Rejected,
    InFlight,
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum ToolRequest {
    Hello {
        protocol_major: u32,
        project_identity: String,
    },
    Describe,
    Query {
        query: String,
    },
    Validate {
        document_stamp: String,
    },
    Plan {
        scope: PlanScope,
    },
    Cancel {
        original: RequestFence,
    },
    Status {
        original: RequestFence,
    },
    Retire,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum ToolReply {
    Hello {
        protocol_major: u32,
        project_identity: String,
    },
    Describe {
        project_identity: String,
        manifest: TargetCapabilityManifest,
    },
    Query {
        view: serde_json::Value,
    },
    Validate {
        diagnostics: Vec<Diagnostic>,
    },
    Plan {
        scope: PlanScope,
        edits: Vec<EditIntent>,
    },
    Status {
        original: RequestFence,
        status: ToolRequestStatus,
    },
}

/// A session is published only after both handshake replies pass validation.
/// Each begin/finish pair allows explicit cancellation before waiting for a reply.
pub struct ProjectToolSession {
    project: PathBuf,
    identity: String,
    executable: PathBuf,
    arguments: Vec<OsString>,
    timeout: Duration,
    session: u64,
    generation: u64,
    worker: Option<Worker>,
}

impl ProjectToolSession {
    /// Construction only records host inputs. Supply the stable project identity
    /// expected by the worker and the path of its already built executable.
    pub fn new(
        project: &Path,
        identity: impl Into<String>,
        executable: &Path,
        arguments: &[OsString],
        timeout: Duration,
    ) -> Self {
        static NEXT_SESSION: AtomicU64 = AtomicU64::new(1);
        Self {
            project: project.into(),
            identity: identity.into(),
            executable: executable.into(),
            arguments: arguments.into(),
            timeout,
            session: (u64::from(std::process::id()) << 32)
                | NEXT_SESSION.fetch_add(1, Ordering::Relaxed),
            generation: 0,
            worker: None,
        }
    }

    pub fn active_generation(&self) -> Option<u64> {
        self.worker.as_ref().map(|_| self.generation)
    }

    /// Untrusted discovery is exclusively a confined cache read.
    pub fn describe(&mut self, trust: ProjectTrust) -> Result<ToolDescribeReport> {
        if trust != ProjectTrust::Trusted {
            return Ok(ToolDescriptorCache::read(&self.project, &self.identity)?);
        }
        self.start(trust)
    }

    pub fn start(&mut self, trust: ProjectTrust) -> Result<ToolDescribeReport> {
        if trust != ProjectTrust::Trusted {
            return Err(ProjectToolsError::UntrustedProject);
        }
        if self.worker.is_some() {
            return Err(ProjectToolsError::Busy);
        }
        if self.identity.trim().is_empty() {
            return Err(ProjectToolsError::IdentityMismatch);
        }
        self.generation += 1;
        let mut worker = Worker::spawn(self)?;
        let reply = worker.exchange(ToolRequest::Hello {
            protocol_major: PROJECT_TOOLS_PROTOCOL_VERSION,
            project_identity: self.identity.clone(),
        })?;
        let ToolReply::Hello {
            protocol_major,
            project_identity,
        } = reply
        else {
            return Err(ProjectToolsError::InvalidReply);
        };
        if protocol_major != PROJECT_TOOLS_PROTOCOL_VERSION {
            return Err(ProjectToolsError::ProtocolMismatch(protocol_major));
        }
        if project_identity != self.identity {
            return Err(ProjectToolsError::IdentityMismatch);
        }
        let ToolReply::Describe {
            project_identity,
            manifest,
        } = worker.exchange(ToolRequest::Describe)?
        else {
            return Err(ProjectToolsError::InvalidReply);
        };
        if project_identity != self.identity {
            return Err(ProjectToolsError::IdentityMismatch);
        }
        let report = ToolDescriptorCache::publish(&self.project, project_identity, manifest)?;
        self.worker = Some(worker);
        Ok(report)
    }

    fn worker(&mut self) -> Result<&mut Worker> {
        self.worker.as_mut().ok_or(ProjectToolsError::Dead)
    }

    /// A failure after transmission invalidates the entire generation. Local
    /// stale handles cannot consume, cancel, or poison somebody else's request.
    fn run<T>(&mut self, op: impl FnOnce(&mut Worker) -> Result<T>) -> Result<T> {
        let result = op(self.worker()?);
        if result.is_err() {
            self.worker.take();
        }
        result
    }

    pub fn begin(&mut self, request: ToolRequest) -> Result<RequestFence> {
        if !matches!(
            request,
            ToolRequest::Query { .. } | ToolRequest::Validate { .. } | ToolRequest::Plan { .. }
        ) {
            return Err(ProjectToolsError::InvalidReply);
        }
        if self.worker()?.pending.is_some() {
            return Err(ProjectToolsError::Busy);
        }
        let prepared = self.worker()?.prepare(request)?;
        self.run(|worker| worker.begin(prepared))
    }

    pub fn finish(&mut self, fence: RequestFence) -> Result<ToolReply> {
        self.worker()?.check(fence)?;
        self.run(Worker::receive)
    }

    pub fn cancel(&mut self, original: RequestFence) -> Result<()> {
        self.worker()?.check(original)?;
        self.run(|worker| worker.cancel(original))
    }

    pub fn status(&mut self, original: RequestFence) -> Result<ToolRequestStatus> {
        if self.worker()?.pending.is_some() {
            return Err(ProjectToolsError::Busy);
        }
        self.run(
            |worker| match worker.exchange(ToolRequest::Status { original })? {
                ToolReply::Status { status, .. } => Ok(status),
                _ => Err(ProjectToolsError::InvalidReply),
            },
        )
    }

    /// Invalidate first, then allow bounded graceful exit before forced reaping.
    pub fn retire(&mut self) -> Result<()> {
        if let Some(mut worker) = self.worker.take() {
            worker.pending = None;
            worker.notify(ToolRequest::Retire)?;
            worker.shutdown()?;
        }
        Ok(())
    }
}
