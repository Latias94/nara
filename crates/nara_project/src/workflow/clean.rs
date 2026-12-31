//! Clean one coordinated subtree at a time. Preview and apply share discovery,
//! ownership checks and lock probes. Only the executor may mutate the tree.
mod cache;
mod execute;
mod plan;
mod safety;
mod targets;
#[cfg(test)]
mod tests;

use cache::{OsCacheFileMatch, OsCacheKind, classify_os_cache_file};
use execute::Cleaner;
use nara_core::ProjectWorkspaceLayout as Layout;
use nara_core::fs::{
    CanonicalPath, FileEntry, FileIdentity,
    journal::{directory_identity, remove_empty_directory_unsynced},
};
use plan::{Candidate, DirectoryPlan, Selection};
use safety::*;
use std::{
    fs::{self, File, TryLockError},
    io,
    path::{Path, PathBuf},
};
use targets::{Directory, Kind};

use crate::dev_session::rebuild::CleanupGuard;
use nara_core::{
    fs::{LinkedEntry, SafeDir, is_link, is_link_at},
    paths::{pipeline_cache_dir, shared_ddc_dir},
};
use serde::Serialize;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CleanOptions {
    pub cache: bool,
    pub cook: bool,
    pub rebuild: bool,
    pub run: bool,
    pub trash: bool,
    pub local: bool,
    pub all: bool,
    pub shared_cache: bool,
    pub gpu_cache: bool,
    pub dry_run: bool,
}

const MAX_WALK_DEPTH: usize = 64;

#[derive(Debug, Default, Serialize)]
pub struct CleanEntry {
    pub scope: &'static str,
    pub path: String,
    pub bytes: u64,
    pub files: u64,
}

#[derive(Debug, Serialize)]
pub struct SkippedEntry {
    pub scope: &'static str,
    pub path: String,
    pub reason: &'static str,
    pub detail: String,
}

#[derive(Debug, Default)]
pub struct CleanSummary {
    pub scopes: Vec<&'static str>,
    pub uncoordinated_estimate: bool,
    pub reclaimed_bytes: u64,
    pub reclaimed_files: u64,
    pub removed_any: bool,
    pub cleaned: Vec<CleanEntry>,
    pub skipped: Vec<SkippedEntry>,
}

impl CleanSummary {
    fn record_cleaned(&mut self, scope: &'static str, path: String, bytes: u64, files: u64) {
        self.reclaimed_bytes = self.reclaimed_bytes.saturating_add(bytes);
        self.reclaimed_files = self.reclaimed_files.saturating_add(files);
        if let Some(last) = self
            .cleaned
            .last_mut()
            .filter(|last| last.scope == scope && last.path == path)
        {
            last.bytes = last.bytes.saturating_add(bytes);
            last.files = last.files.saturating_add(files);
            return;
        }
        self.cleaned.push(CleanEntry {
            scope,
            path,
            bytes,
            files,
        });
    }

    fn record_skipped(
        &mut self,
        scope: &'static str,
        path: String,
        reason: &'static str,
        detail: impl Into<String>,
    ) {
        self.skipped.push(SkippedEntry {
            scope,
            path,
            reason,
            detail: detail.into(),
        });
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{source}")]
pub struct CleanError {
    pub summary: Box<CleanSummary>,
    pub source: io::Error,
}

pub fn run(project: &Path, options: CleanOptions) -> Result<CleanSummary, CleanError> {
    let mut summary = CleanSummary::default();
    let selection = Selection::new(options);
    summary.scopes = selection.scopes();
    let result = Cleaner::new(&mut summary, options.dry_run).run(project, selection);
    match result {
        Ok(()) => Ok(summary),
        Err(source) => Err(CleanError {
            summary: Box::new(summary),
            source,
        }),
    }
}
