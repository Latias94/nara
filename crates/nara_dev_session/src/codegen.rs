//! Explicit metadata-only source generation. Watchers may request a rebuild, never codegen.

mod lease;
mod plan;

pub use lease::{AuthoringLease, AuthoringLeaseError};
use nara_asset_authoring::transaction::{AuthoringTransaction, TxError, TxOp};
use nara_core::fs::SafeDir;
use nara_dev_protocol::editor_ipc::{AuthoringConflictWire, transport::EditorIpcError};
pub use nara_dev_protocol::rebuild::CodegenProvenance;
use serde::Serialize;
use std::{
    collections::BTreeMap,
    io::{self, Read},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

#[derive(Debug, Default, Clone)]
pub struct CodegenOptions {
    pub check: bool,
    pub editor_ipc_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CodegenFileStatus {
    Unchanged,
    WouldWrite,
    Written,
    OutOfDate,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CodegenFileChange {
    pub path: String,
    pub status: CodegenFileStatus,
    /// BLAKE3 of the complete planned bytes, including the final provenance receipt.
    pub digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CodegenReport {
    pub project: PathBuf,
    pub check: bool,
    pub in_sync: bool,
    pub written_files: usize,
    pub unchanged_files: usize,
    pub provenance: CodegenProvenance,
    pub files: Vec<CodegenFileChange>,
    pub coalesced_rebuild_triggers: usize,
}

#[derive(Debug, thiserror::Error)]
pub enum CodegenError {
    #[error(transparent)]
    Project(#[from] nara_cook::project::ProjectCheckError),
    #[error(transparent)]
    Inventory(#[from] nara_cook::source::InspectError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Editor(#[from] EditorIpcError),
    #[error("Editor refused the generated source lease: {0:?}")]
    EditorConflict(Vec<AuthoringConflictWire>),
    #[error("Editor returned an incomplete or expired authoring lease")]
    InvalidLease,
    #[error(transparent)]
    Transaction(TxError),
}

impl From<AuthoringLeaseError> for CodegenError {
    fn from(error: AuthoringLeaseError) -> Self {
        match error {
            AuthoringLeaseError::Io(err) => Self::Io(err),
            AuthoringLeaseError::Editor(err) => Self::Editor(err),
            AuthoringLeaseError::Conflict(conflicts) => Self::EditorConflict(conflicts),
            AuthoringLeaseError::InvalidLease => Self::InvalidLease,
        }
    }
}

fn map_tx_error(error: TxError) -> CodegenError {
    match error {
        TxError::Io(err) => CodegenError::Io(err),
        other => CodegenError::Transaction(other),
    }
}

/// Retain one per project. Record each completed batch once, then filter duplicate notifications
/// by project-relative path and observed digest. Unrelated edits always reach the rebuild watcher.
#[derive(Debug)]
pub struct CodegenWatcherCoalescer {
    window: Duration,
    writes: BTreeMap<String, GeneratedWrite>,
}
#[derive(Debug)]
struct GeneratedWrite {
    digest: String,
    started: Instant,
    finished: Instant,
}
impl Default for CodegenWatcherCoalescer {
    fn default() -> Self {
        Self::new(Duration::from_secs(2))
    }
}
impl CodegenWatcherCoalescer {
    pub fn new(window: Duration) -> Self {
        Self {
            window,
            writes: BTreeMap::new(),
        }
    }

    /// Returns the number of rebuilds to enqueue for this batch.
    pub fn record_batch(&mut self, files: &[CodegenFileChange], now: Instant) -> usize {
        self.record_window(files, now, now)
    }

    fn record_window(
        &mut self,
        files: &[CodegenFileChange],
        started: Instant,
        finished: Instant,
    ) -> usize {
        self.writes
            .retain(|_, write| finished.saturating_duration_since(write.finished) < self.window);
        let mut rebuild = false;
        for file in files
            .iter()
            .filter(|file| file.status == CodegenFileStatus::Written)
        {
            self.writes.insert(
                file.path.clone(),
                GeneratedWrite {
                    digest: file.digest.clone(),
                    started,
                    finished,
                },
            );
            rebuild = true;
        }
        usize::from(rebuild)
    }

    pub fn suppresses(&self, path: &str, digest: &str, now: Instant) -> bool {
        self.writes.get(path).is_some_and(|write| {
            write.digest == digest
                && now >= write.started
                && now.saturating_duration_since(write.finished) < self.window
        })
    }
}

fn digest(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}
fn optional<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        other => other.map(Some),
    }
}
fn generated(root: &SafeDir) -> io::Result<SafeDir> {
    root.open_dir("src")?.open_dir("generated")
}

fn matches_disk(dir: Option<&SafeDir>, name: &str, planned: &[u8]) -> io::Result<bool> {
    let Some(dir) = dir else { return Ok(false) };
    let Some(file) = optional(dir.open_file(name))? else {
        return Ok(false);
    };
    if file.metadata()?.len() != planned.len() as u64 {
        return Ok(false);
    }
    let mut bytes = Vec::with_capacity(planned.len());
    file.take(planned.len() as u64 + 1)
        .read_to_end(&mut bytes)?;
    Ok(bytes == planned)
}

/// Generate only admitted assets. The Rust constants use the Nara facade and uuid 1.x.
pub fn run_codegen(
    project_root: &Path,
    options: &CodegenOptions,
) -> Result<CodegenReport, CodegenError> {
    CodegenWatcherCoalescer::default().run_codegen(project_root, options)
}

impl CodegenWatcherCoalescer {
    /// Run explicit codegen and retain its output fingerprints for the caller's watcher.
    pub fn run_codegen(
        &mut self,
        project_root: &Path,
        options: &CodegenOptions,
    ) -> Result<CodegenReport, CodegenError> {
        use CodegenFileStatus::*;
        let root = SafeDir::open_root(project_root)?;
        let plan = plan::build(project_root, &root)?;
        let existing = optional(generated(&root))?;
        let mut files = Vec::new();
        for (name, bytes) in &plan.outputs {
            let status = if matches_disk(existing.as_ref(), name, bytes)? {
                Unchanged
            } else if options.check {
                OutOfDate
            } else {
                WouldWrite
            };
            files.push(CodegenFileChange {
                path: format!("src/generated/{name}"),
                status,
                digest: digest(bytes),
            });
        }
        let mut coalesced_rebuild_triggers = 0;
        if files.iter().any(|file| file.status == WouldWrite) {
            let lease_paths: Vec<String> = files.iter().map(|file| file.path.clone()).collect();
            let lease = AuthoringLease::acquire(
                project_root,
                options.editor_ipc_dir.as_deref(),
                "codegen",
                &lease_paths,
            )?;
            // Recheck all destinations after waiting for the editor, then publish every modified
            // file inside one crash-recoverable AuthoringTransaction while holding the lease.
            let current = optional(generated(&root))?;
            let mut tx = AuthoringTransaction::new(project_root).map_err(map_tx_error)?;
            let mut to_write = Vec::new();
            for (idx, (file, (name, bytes))) in files.iter_mut().zip(&plan.outputs).enumerate() {
                if matches_disk(current.as_ref(), name, bytes)? {
                    file.status = Unchanged;
                    continue;
                }
                tx.push(TxOp::WriteFile {
                    rel_path: file.path.clone(),
                    bytes: bytes.clone(),
                    overwrite: true,
                });
                to_write.push(idx);
            }
            if !to_write.is_empty() {
                // A watcher can timestamp an event before the last rename or IPC release finishes.
                let started = Instant::now();
                let mut lease_expired = false;
                tx.commit_with_hook(&mut |_| {
                    if let Some(lease) = &lease
                        && lease.check().is_err()
                    {
                        lease_expired = true;
                        return Err(TxError::Hook("editor authoring lease expired".into()));
                    }
                    Ok(())
                })
                .map_err(|err| {
                    if lease_expired {
                        CodegenError::InvalidLease
                    } else {
                        map_tx_error(err)
                    }
                })?;
                for idx in to_write {
                    files[idx].status = Written;
                }
                drop(lease);
                coalesced_rebuild_triggers = self.record_window(&files, started, Instant::now());
            } else {
                drop(lease);
            }
        }
        let written_files = files.iter().filter(|file| file.status == Written).count();
        let unchanged_files = files.iter().filter(|file| file.status == Unchanged).count();
        Ok(CodegenReport {
            project: project_root.to_owned(),
            check: options.check,
            in_sync: written_files + unchanged_files == files.len(),
            written_files,
            unchanged_files,
            provenance: plan.provenance,
            coalesced_rebuild_triggers,
            files,
        })
    }
}
