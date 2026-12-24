//! Non-blocking background operation manager and revision-pinned bounded report pagination.

use std::{
    collections::{BTreeMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;

const MAX_RETAINED_OPS: usize = 64;
const MAX_RETAINED_REPORTS: usize = 64;
const MAX_SINGLE_REPORT_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundOpState {
    Running,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackgroundOpStatus {
    pub op_id: String,
    pub kind: String,
    pub state: BackgroundOpState,
    pub started_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

struct OpEntry {
    status: BackgroundOpStatus,
    cancel: Arc<AtomicBool>,
    result: Option<Value>,
}

struct StoredReport {
    revision: String,
    total_bytes: usize,
    payload: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReportPage {
    pub report_id: String,
    pub revision: String,
    pub cursor: usize,
    pub next_cursor: Option<usize>,
    pub total_bytes: usize,
    pub has_more: bool,
    pub chunk: String,
}

struct ManagerState {
    ops: BTreeMap<String, OpEntry>,
    op_order: VecDeque<String>,
    reports: BTreeMap<String, StoredReport>,
    report_order: VecDeque<String>,
}

/// Coordinates non-blocking slow operations (`build`, `sync`, `capture`, `verify`) and
/// bounded revision-pinned report slices for `nara_read` so session controls never stall.
#[derive(Clone)]
pub struct BackgroundOpManager {
    seq: Arc<AtomicU64>,
    state: Arc<Mutex<ManagerState>>,
}

impl Default for BackgroundOpManager {
    fn default() -> Self {
        Self::new()
    }
}

impl BackgroundOpManager {
    pub fn new() -> Self {
        Self {
            seq: Arc::new(AtomicU64::new(1)),
            state: Arc::new(Mutex::new(ManagerState {
                ops: BTreeMap::new(),
                op_order: VecDeque::new(),
                reports: BTreeMap::new(),
                report_order: VecDeque::new(),
            })),
        }
    }

    /// Spawns a cancellable background task and returns its handle immediately without blocking.
    pub fn spawn<F>(&self, kind: impl Into<String>, work: F) -> BackgroundOpStatus
    where
        F: FnOnce(Arc<AtomicBool>) -> Result<Value, Value> + Send + 'static,
    {
        let id_num = self.seq.fetch_add(1, Ordering::Relaxed);
        let op_id = format!("op-{id_num:06}");
        let kind = kind.into();
        let started_ms = now_epoch_ms();
        let cancel = Arc::new(AtomicBool::new(false));
        let status = BackgroundOpStatus {
            op_id: op_id.clone(),
            kind,
            state: BackgroundOpState::Running,
            started_ms,
            finished_ms: None,
            report_id: None,
            summary: None,
        };
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.ops.insert(
                op_id.clone(),
                OpEntry {
                    status: status.clone(),
                    cancel: Arc::clone(&cancel),
                    result: None,
                },
            );
            state.op_order.push_back(op_id.clone());
            evict_old_ops(&mut state);
        }
        let manager = self.clone();
        let worker_op_id = op_id.clone();
        let _ = thread::Builder::new()
            .name(format!("nara-bg-{id_num}"))
            .spawn(move || {
                let outcome = work(Arc::clone(&cancel));
                let was_cancelled = cancel.load(Ordering::Acquire);
                let (final_state, payload) = match outcome {
                    Ok(val) if !was_cancelled => (BackgroundOpState::Completed, val),
                    Ok(val) => (BackgroundOpState::Cancelled, val),
                    Err(val) if was_cancelled => (BackgroundOpState::Cancelled, val),
                    Err(val) => (BackgroundOpState::Failed, val),
                };
                let report_id = manager.store_report(&payload, format!("{worker_op_id}-rev1"));
                let summary = payload
                    .get("summary")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let mut state = manager.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(entry) = state.ops.get_mut(&worker_op_id) {
                    entry.status.state = final_state;
                    entry.status.finished_ms = Some(now_epoch_ms());
                    entry.status.report_id = report_id;
                    entry.status.summary = summary;
                    entry.result = Some(payload);
                }
            });
        status
    }

    pub fn cancel(&self, op_id: &str) -> Option<BackgroundOpStatus> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let entry = state.ops.get_mut(op_id)?;
        entry.cancel.store(true, Ordering::Release);
        if entry.status.state == BackgroundOpState::Running {
            entry.status.state = BackgroundOpState::Cancelled;
            entry.status.finished_ms = Some(now_epoch_ms());
        }
        Some(entry.status.clone())
    }

    pub fn cancel_all(&self) -> Vec<BackgroundOpStatus> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut cancelled = Vec::new();
        for entry in state.ops.values_mut() {
            if entry.status.state == BackgroundOpState::Running {
                entry.cancel.store(true, Ordering::Release);
                entry.status.state = BackgroundOpState::Cancelled;
                entry.status.finished_ms = Some(now_epoch_ms());
                cancelled.push(entry.status.clone());
            }
        }
        cancelled
    }

    pub fn status(&self, op_id: &str) -> Option<BackgroundOpStatus> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.ops.get(op_id).map(|entry| entry.status.clone())
    }

    pub fn result(&self, op_id: &str) -> Option<Value> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.ops.get(op_id).and_then(|entry| entry.result.clone())
    }

    pub fn list_ops(&self) -> Vec<BackgroundOpStatus> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.ops.values().map(|e| e.status.clone()).collect()
    }

    /// Persists an immutable JSON report snapshot for revision-pinned paginated reads.
    pub fn store_report(&self, value: &Value, revision: impl Into<String>) -> Option<String> {
        let encoded = serde_json::to_vec(value).ok()?;
        if encoded.len() > MAX_SINGLE_REPORT_BYTES {
            return None;
        }
        let id_num = self.seq.fetch_add(1, Ordering::Relaxed);
        let report_id = format!("rpt-{id_num:06}");
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.reports.insert(
            report_id.clone(),
            StoredReport {
                revision: revision.into(),
                total_bytes: encoded.len(),
                payload: encoded,
            },
        );
        state.report_order.push_back(report_id.clone());
        while state.report_order.len() > MAX_RETAINED_REPORTS {
            if let Some(oldest) = state.report_order.pop_front() {
                state.reports.remove(&oldest);
            }
        }
        Some(report_id)
    }

    /// Reads a UTF-8 safe byte slice of a stored immutable report pinned to `expected_revision`.
    pub fn read_report_page(
        &self,
        report_id: &str,
        expected_revision: Option<&str>,
        cursor: usize,
        max_bytes: usize,
    ) -> Result<ReportPage, String> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let report = state
            .reports
            .get(report_id)
            .ok_or_else(|| format!("unknown report_id '{report_id}'"))?;
        if let Some(expected) = expected_revision
            && report.revision != expected
        {
            return Err(format!(
                "report '{report_id}' revision mismatch: expected '{expected}', found '{}'",
                report.revision
            ));
        }
        let cap = max_bytes.clamp(256, 12 * 1024);
        let text = std::str::from_utf8(&report.payload).unwrap_or("");
        let start = clamp_char_boundary(text, cursor.min(text.len()));
        let end = clamp_char_boundary(text, start.saturating_add(cap).min(text.len()));
        let has_more = end < text.len();
        Ok(ReportPage {
            report_id: report_id.to_owned(),
            revision: report.revision.clone(),
            cursor: start,
            next_cursor: has_more.then_some(end),
            total_bytes: report.total_bytes,
            has_more,
            chunk: text[start..end].to_owned(),
        })
    }
}

fn clamp_char_boundary(text: &str, mut index: usize) -> usize {
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn evict_old_ops(state: &mut ManagerState) {
    while state.op_order.len() > MAX_RETAINED_OPS {
        let Some(front) = state.op_order.front() else {
            break;
        };
        if state
            .ops
            .get(front)
            .is_some_and(|e| e.status.state == BackgroundOpState::Running)
        {
            break;
        }
        if let Some(oldest) = state.op_order.pop_front() {
            state.ops.remove(&oldest);
        }
    }
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}
