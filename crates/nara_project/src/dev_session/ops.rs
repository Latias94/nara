//! Non-blocking background operation manager and revision-pinned bounded report pagination.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const MAX_RETAINED_OPS: usize = 64;
const MAX_RETAINED_REPORTS: usize = 64;
const MAX_SINGLE_REPORT_BYTES: usize = 8 * 1024 * 1024;
const MAX_REPORT_PAGE_BYTES: usize = 12 * 1024;

static INSTANCE_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundOpState {
    Running,
    CancelRequested,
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
    /// Cancellation is visible immediately. Only worker completion sets this timestamp.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_unavailable_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<Value>,
}

struct OpEntry {
    status: BackgroundOpStatus,
    cancel: Arc<AtomicBool>,
}

impl OpEntry {
    fn request_cancel(&mut self) -> bool {
        if self.status.state != BackgroundOpState::Running {
            return false;
        }
        self.cancel.store(true, Ordering::Release);
        self.status.state = BackgroundOpState::CancelRequested;
        true
    }

    fn worker_completed(&self) -> bool {
        self.status.finished_ms.is_some()
    }
}

struct StoredReport {
    revision: String,
    total_bytes: usize,
    payload: Arc<[u8]>,
    from_op: bool,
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

#[derive(Default)]
struct ManagerState {
    faulted: bool,
    ops: BTreeMap<String, OpEntry>,
    op_order: VecDeque<String>,
    reports: BTreeMap<String, StoredReport>,
    report_order: VecDeque<String>,
    active_workers: usize,
    pending_spawns: usize,
    handles: Vec<thread::JoinHandle<()>>,
}

impl ManagerState {
    fn insert_report(&mut self, id: String, report: StoredReport) -> String {
        self.reports.insert(id.clone(), report);
        self.report_order.push_back(id.clone());
        id
    }
}

/// Coordinates non-blocking slow operations (`build`, `sync`, `capture`, `verify`) and
/// bounded revision-pinned report slices for `nara_read` so session controls never stall.
#[derive(Clone)]
pub struct BackgroundOpManager {
    session_tag: Arc<str>,
    seq: Arc<AtomicU64>,
    state: Arc<Mutex<ManagerState>>,
    worker_done: Arc<Condvar>,
}

const MANAGER_FAULT: &str = "background operation state poisoned";

struct WorkerDoneGuard<'a>(&'a BackgroundOpManager);

impl Drop for WorkerDoneGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.0.lock_state() {
            state.active_workers = state.active_workers.saturating_sub(1);
        }
        self.0.worker_done.notify_all();
    }
}

impl Default for BackgroundOpManager {
    fn default() -> Self {
        Self::new()
    }
}

impl BackgroundOpManager {
    pub fn new() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64);
        let inst = INSTANCE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tag = format!(
            "{:x}-{:x}-{}",
            std::process::id(),
            nanos & 0xffff_ffff,
            inst
        );
        Self {
            session_tag: Arc::from(tag),
            seq: Arc::new(AtomicU64::new(1)),
            state: Arc::default(),
            worker_done: Arc::new(Condvar::new()),
        }
    }

    fn lock_state(&self) -> Result<MutexGuard<'_, ManagerState>, &'static str> {
        let state = self.lock_for_cleanup();
        if state.faulted {
            Err(MANAGER_FAULT)
        } else {
            Ok(state)
        }
    }

    // Only teardown may access a faulted manager. A torn publication can split
    // the receipt and report indexes, but cancellation flags and owned thread
    // handles are independent of those indexes and still need to be retired.
    fn lock_for_cleanup(&self) -> MutexGuard<'_, ManagerState> {
        loop {
            let mut state = match self.state.lock() {
                Ok(state) => return state,
                Err(poison) => poison.into_inner(),
            };
            for entry in state.ops.values() {
                entry.cancel.store(true, Ordering::Release);
            }
            let fault = ManagerState {
                faulted: true,
                handles: std::mem::take(&mut state.handles),
                ..Default::default()
            };
            let retired = std::mem::replace(&mut *state, fault);
            self.state.clear_poison();
            drop(state);
            self.worker_done.notify_all();
            drop(retired);
        }
    }

    /// Returns a session-unique report revision token so restarted servers never collide.
    pub fn next_revision(&self) -> String {
        let n = self.seq.fetch_add(1, Ordering::Relaxed);
        format!("rev-{}-{n:06}", self.session_tag)
    }

    /// Spawns a cancellable background task and returns its handle immediately without blocking.
    pub fn spawn<F>(&self, kind: impl Into<String>, work: F) -> BackgroundOpStatus
    where
        F: FnOnce(Arc<AtomicBool>) -> Result<Value, Value> + Send + 'static,
    {
        self.spawn_with_execution(kind, move |cancel| (work(cancel), None))
    }

    pub(crate) fn spawn_with_execution<F>(
        &self,
        kind: impl Into<String>,
        work: F,
    ) -> BackgroundOpStatus
    where
        F: FnOnce(
                Arc<AtomicBool>,
            ) -> (
                Result<Value, Value>,
                Option<crate::workflow::operation::Execution>,
            ) + Send
            + 'static,
    {
        let id_num = self.seq.fetch_add(1, Ordering::Relaxed);
        let op_id = format!("op-{}-{id_num:06}", self.session_tag);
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
            report_revision: None,
            report_unavailable_reason: None,
            summary: None,
            receipt: None,
        };
        let failed = || BackgroundOpStatus {
            state: BackgroundOpState::Failed,
            finished_ms: Some(now_epoch_ms()),
            summary: Some(MANAGER_FAULT.into()),
            report_unavailable_reason: Some(MANAGER_FAULT.into()),
            ..status.clone()
        };
        let finished_handles = {
            let Ok(mut state) = self.lock_state() else {
                return failed();
            };
            let finished = take_finished_handles(&mut state.handles);
            state.ops.insert(
                op_id.clone(),
                OpEntry {
                    status: status.clone(),
                    cancel: Arc::clone(&cancel),
                },
            );
            state.op_order.push_back(op_id.clone());
            state.active_workers = state.active_workers.saturating_add(1);
            state.pending_spawns = state.pending_spawns.saturating_add(1);
            let retired = evict_old_ops(&mut state);
            drop(state);
            drop(retired);
            finished
        };
        for handle in finished_handles {
            let _ = handle.join();
        }
        let manager = self.clone();
        let worker_op_id = op_id.clone();
        let spawn_result = thread::Builder::new()
            .name(format!("nara-bg-{id_num}"))
            .spawn(move || {
                let _done_guard = WorkerDoneGuard(&manager);
                let (outcome, execution) =
                    match catch_unwind(AssertUnwindSafe(|| work(Arc::clone(&cancel)))) {
                        Ok(result) => result,
                        Err(_) => (
                            Err(json!({
                                "ok": false,
                                "summary": "background operation panicked",
                            })),
                            None,
                        ),
                    };
                let (succeeded, mut payload) = match outcome {
                    Ok(val) => (true, val),
                    Err(val) => (false, val),
                };
                let committed = execution
                    .as_ref()
                    .is_some_and(|e| e.applied == Some(true) || e.needs_recovery);
                let receipt = execution.map(|e| {
                    e.attach(&mut payload, !succeeded, None);
                    payload["receipt"].clone()
                });
                let revision = manager.next_revision();
                let report = manager.prepare_report(&payload, revision.clone(), true);
                let summary = payload
                    .get("summary")
                    .and_then(Value::as_str)
                    .map(str::to_owned);

                // A confirmed publish remains visible even when the report exceeds storage limits.
                let Ok(mut state) = manager.lock_state() else {
                    return;
                };
                let report_id = report.map(|(id, report)| state.insert_report(id, report));
                if let Some(entry) = state.ops.get_mut(&worker_op_id) {
                    let already_cancelled = entry.status.state
                        == BackgroundOpState::CancelRequested
                        || entry.cancel.load(Ordering::Acquire);
                    if !entry.worker_completed() {
                        entry.status.receipt = receipt;
                        entry.status.state = if already_cancelled && !committed {
                            BackgroundOpState::Cancelled
                        } else if succeeded {
                            BackgroundOpState::Completed
                        } else {
                            BackgroundOpState::Failed
                        };
                    }
                    entry.status.finished_ms = Some(now_epoch_ms());
                    entry.status.report_id = report_id.clone();
                    entry.status.report_revision = report_id.as_ref().map(|_| revision);
                    entry.status.report_unavailable_reason = report_id
                        .is_none()
                        .then(|| "report exceeded 8 MiB storage limit".to_owned());
                    if entry.status.summary.is_none() {
                        entry.status.summary = summary;
                    }
                }
                let retired = (evict_old_ops(&mut state), evict_old_reports(&mut state));
                drop(state);
                drop(retired);
            });

        match spawn_result {
            Ok(handle) => {
                let mut state = self.lock_for_cleanup();
                state.handles.push(handle);
                if state.faulted {
                    return failed();
                }
                state.pending_spawns = state.pending_spawns.saturating_sub(1);
                drop(state);
                self.worker_done.notify_all();
            }
            Err(error) => {
                let Ok(mut state) = self.lock_state() else {
                    return failed();
                };
                state.active_workers = state.active_workers.saturating_sub(1);
                state.pending_spawns = state.pending_spawns.saturating_sub(1);
                if let Some(entry) = state.ops.get_mut(&op_id) {
                    entry.status.state = BackgroundOpState::Failed;
                    entry.status.finished_ms = Some(now_epoch_ms());
                    entry.status.summary =
                        Some(format!("failed to spawn background worker: {error}"));
                    entry.status.report_unavailable_reason =
                        Some("worker thread creation failed".to_owned());
                    let failed = entry.status.clone();
                    drop(state);
                    self.worker_done.notify_all();
                    return failed;
                }
                drop(state);
                self.worker_done.notify_all();
            }
        }
        status
    }

    /// Waits up to `timeout` for all spawned background workers to exit and joins finished handles.
    /// Returns `true` when every worker exited cleanly before the deadline.
    pub fn wait_all(&self, timeout: Duration) -> bool {
        let deadline = Instant::now().checked_add(timeout);
        let (all_exited, handles) = {
            let mut state = self.lock_for_cleanup();
            while state.active_workers > 0 || state.pending_spawns > 0 {
                let Some(deadline) = deadline else {
                    state = match self.worker_done.wait(state) {
                        Ok(guard) => guard,
                        Err(poison) => {
                            drop(poison);
                            self.lock_for_cleanup()
                        }
                    };
                    continue;
                };
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                let (guard, result) = match self.worker_done.wait_timeout(state, remaining) {
                    Ok(pair) => pair,
                    Err(poison) => {
                        drop(poison);
                        state = self.lock_for_cleanup();
                        break;
                    }
                };
                state = guard;
                if result.timed_out() {
                    break;
                }
            }
            if state.active_workers == 0 && state.pending_spawns == 0 {
                (!state.faulted, std::mem::take(&mut state.handles))
            } else {
                (false, take_finished_handles(&mut state.handles))
            }
        };
        let mut clean = all_exited;
        let mut remaining_handles = handles.into_iter();
        while let Some(handle) = remaining_handles.next() {
            while let Some(end) = deadline
                && !handle.is_finished()
            {
                let remaining = end.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    let mut state = self.lock_for_cleanup();
                    state.handles.push(handle);
                    state.handles.extend(remaining_handles);
                    return false;
                }
                thread::sleep(remaining.min(Duration::from_millis(1)));
            }
            clean &= handle.join().is_ok();
        }
        clean
    }

    /// Returns the status and whether this caller requested the cancellation.
    /// The flag and status are sampled under the same lock as worker completion.
    pub fn cancel(&self, op_id: &str) -> Option<(BackgroundOpStatus, bool)> {
        let mut state = self.lock_state().ok()?;
        let entry = state.ops.get_mut(op_id)?;
        let changed = entry.request_cancel();
        Some((entry.status.clone(), changed))
    }

    pub fn cancel_all(&self) -> Vec<BackgroundOpStatus> {
        let Ok(mut state) = self.lock_state() else {
            return Vec::new();
        };
        let mut cancelled = Vec::new();
        for entry in state.ops.values_mut() {
            if entry.request_cancel() {
                cancelled.push(entry.status.clone());
            }
        }
        cancelled
    }

    pub fn status(&self, op_id: &str) -> Option<BackgroundOpStatus> {
        let state = self.lock_state().ok()?;
        state.ops.get(op_id).map(|entry| entry.status.clone())
    }

    pub fn result(&self, op_id: &str) -> Option<Value> {
        let state = self.lock_state().ok()?;
        let entry = state.ops.get(op_id)?;
        let report_id = entry.status.report_id.as_deref()?;
        let payload = state.reports.get(report_id)?.payload.clone();
        drop(state);
        serde_json::from_slice(&payload).ok()
    }

    pub fn list_ops(&self) -> Vec<BackgroundOpStatus> {
        let Ok(state) = self.lock_state() else {
            return Vec::new();
        };
        state.ops.values().map(|e| e.status.clone()).collect()
    }

    /// Persists an immutable JSON report snapshot for revision-pinned paginated reads.
    pub fn store_report(&self, value: &Value, revision: impl Into<String>) -> Option<String> {
        let (id, report) = self.prepare_report(value, revision.into(), false)?;
        let mut state = self.lock_state().ok()?;
        let id = state.insert_report(id, report);
        let retired = evict_old_reports(&mut state);
        drop(state);
        drop(retired);
        Some(id)
    }

    fn prepare_report(
        &self,
        value: &Value,
        revision: String,
        from_op: bool,
    ) -> Option<(String, StoredReport)> {
        let encoded =
            crate::bounded_json::BoundedJson::encode(value, MAX_SINGLE_REPORT_BYTES).ok()?;
        if !encoded.fits() {
            return None;
        }
        let id_num = self.seq.fetch_add(1, Ordering::Relaxed);
        let report_id = format!("rpt-{}-{id_num:06}", self.session_tag);
        Some((
            report_id,
            StoredReport {
                revision,
                total_bytes: encoded.total_bytes,
                payload: encoded.bytes.into(),
                from_op,
            },
        ))
    }

    /// Reads a UTF-8 safe byte slice of a stored immutable report pinned to `expected_revision`.
    pub fn read_report_page(
        &self,
        report_id: &str,
        expected_revision: Option<&str>,
        cursor: usize,
        max_bytes: usize,
    ) -> Result<ReportPage, String> {
        if max_bytes == 0 {
            return Err("max_bytes must be at least 1".to_owned());
        }
        let state = self.lock_state()?;
        let report = state
            .reports
            .get(report_id)
            .ok_or_else(|| format!("unknown or evicted report_id '{report_id}'"))?;
        if let Some(expected) = expected_revision
            && report.revision != expected
        {
            return Err(format!(
                "report '{report_id}' revision mismatch: expected '{expected}', found '{}'",
                report.revision
            ));
        }
        let revision = report.revision.clone();
        let payload = report.payload.clone();
        let total_bytes = report.total_bytes;
        drop(state);
        let cap = max_bytes.min(MAX_REPORT_PAGE_BYTES);
        let text = std::str::from_utf8(&payload).map_err(|error| error.to_string())?;
        if cursor > text.len() {
            return Err(format!(
                "cursor {cursor} exceeds report length {} bytes",
                text.len()
            ));
        }
        if !text.is_char_boundary(cursor) {
            return Err(format!(
                "cursor {cursor} is not on a valid UTF-8 character boundary"
            ));
        }
        let start = cursor;
        let end = clamp_char_boundary(text, start.saturating_add(cap).min(text.len()));
        if start < text.len() && end == start {
            return Err(format!(
                "max_bytes ({cap}) is smaller than the next UTF-8 character at cursor {start}"
            ));
        }
        let has_more = end < text.len();
        Ok(ReportPage {
            report_id: report_id.to_owned(),
            revision,
            cursor: start,
            next_cursor: has_more.then_some(end),
            total_bytes,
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

fn evict_old_ops(state: &mut ManagerState) -> Vec<OpEntry> {
    let mut retired = Vec::new();
    while state.op_order.len() > MAX_RETAINED_OPS {
        let Some(pos) = state
            .op_order
            .iter()
            .position(|id| state.ops.get(id).is_none_or(OpEntry::worker_completed))
        else {
            break;
        };
        if let Some(oldest) = state.op_order.remove(pos) {
            retired.extend(state.ops.remove(&oldest));
        }
    }
    retired
}

fn evict_old_reports(state: &mut ManagerState) -> Vec<StoredReport> {
    let mut retired = Vec::new();
    while state.report_order.len() > MAX_RETAINED_REPORTS {
        let pinned: BTreeSet<&str> = state
            .ops
            .values()
            .filter_map(|entry| entry.status.report_id.as_deref())
            .collect();
        // Evict orphaned reports from already-evicted ops first; otherwise fall back to FIFO
        // so fresh standalone reports are never starved by retained op history.
        let candidates = state.report_order.len().saturating_sub(1);
        let victim_pos = state
            .report_order
            .iter()
            .take(candidates)
            .position(|id| {
                !pinned.contains(id.as_str())
                    && state.reports.get(id).is_some_and(|report| report.from_op)
            })
            .unwrap_or(0);
        if let Some(oldest) = state.report_order.remove(victim_pos) {
            retired.extend(state.reports.remove(&oldest));
            for entry in state.ops.values_mut() {
                if entry.status.report_id.as_deref() == Some(oldest.as_str()) {
                    entry.status.report_unavailable_reason =
                        Some("report evicted by retention limit".to_owned());
                }
            }
        }
    }
    retired
}

fn take_finished_handles(handles: &mut Vec<thread::JoinHandle<()>>) -> Vec<thread::JoinHandle<()>> {
    let mut finished = Vec::new();
    let mut index = 0;
    while index < handles.len() {
        if handles[index].is_finished() {
            finished.push(handles.swap_remove(index));
        } else {
            index += 1;
        }
    }
    finished
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn poison_cancels_workers_and_fences_all_reports_and_spawns() {
        let ops = BackgroundOpManager::new();
        let id = ops.store_report(&json!(true), "rev").unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let op = ops.spawn("test", move |cancel| {
            tx.send(cancel).unwrap();
            let _ = wait.recv();
            Ok(json!(true))
        });
        let cancel = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let _ = catch_unwind(|| {
            let _guard = ops.state.lock().unwrap();
            panic!("torn publish");
        });
        assert_eq!(
            ops.read_report_page(&id, None, 0, 8).unwrap_err(),
            MANAGER_FAULT
        );
        assert!(cancel.load(Ordering::Acquire));
        assert!(!ops.wait_all(Duration::ZERO));
        assert_eq!(ops.lock_for_cleanup().handles.len(), 1);
        release.send(()).unwrap();
        assert!(!ops.wait_all(Duration::from_secs(2)));
        assert!(ops.lock_for_cleanup().handles.is_empty());
        assert!(ops.status(&op.op_id).is_none());
        assert!(ops.result(&op.op_id).is_none());
        assert!(ops.store_report(&json!(true), "rev").is_none());
        assert_eq!(
            ops.spawn("test", |_| unreachable!()).state,
            BackgroundOpState::Failed
        );
        assert!(!ops.wait_all(Duration::ZERO));
    }

    #[test]
    fn maximum_timeout_joins_workers_without_overflow() {
        let ops = BackgroundOpManager::new();
        ops.spawn("short", |_| Ok(Value::Null));
        assert!(ops.wait_all(Duration::MAX));
    }

    #[test]
    fn cancelled_worker_survives_history_pressure_and_publishes_a_consistent_report() {
        let ops = BackgroundOpManager::new();
        let (release, held) = std::sync::mpsc::channel();
        let id = ops
            .spawn("hold", move |_| {
                held.recv_timeout(Duration::from_secs(10)).unwrap();
                Ok(json!({"done":true}))
            })
            .op_id;
        let (status, changed) = ops.cancel(&id).unwrap();
        assert!(changed);
        assert_eq!(status.state, BackgroundOpState::CancelRequested);
        assert!(status.finished_ms.is_none());
        for _ in 0..MAX_RETAINED_OPS {
            ops.spawn("short", |_| Ok(Value::Null));
        }
        let deadline = Instant::now() + Duration::from_secs(8);
        while ops
            .list_ops()
            .iter()
            .any(|op| op.state == BackgroundOpState::Running)
        {
            assert!(Instant::now() < deadline);
            thread::yield_now();
        }
        assert!(ops.status(&id).is_some());
        release.send(()).unwrap();
        for _ in 0..=MAX_RETAINED_REPORTS {
            ops.store_report(&Value::Null, ops.next_revision()).unwrap();
        }
        assert!(ops.wait_all(Duration::from_secs(5)));
        let status = ops.status(&id).unwrap();
        assert!(status.finished_ms.is_some());
        assert_eq!(status.state, BackgroundOpState::Cancelled);
        assert!(status.report_id.is_some());
        assert_eq!(
            ops.result(&id).is_none(),
            status.report_unavailable_reason.is_some()
        );
    }
}

#[test]
fn cancellation_after_publication_preserves_the_terminal_receipt() {
    let ops = BackgroundOpManager::new();
    let handle = ops.spawn_with_execution("apply", |cancel| {
        cancel.store(true, Ordering::Release);
        (
            Ok(json!({})),
            Some(crate::workflow::operation::Execution::known(true)),
        )
    });
    assert!(ops.wait_all(Duration::from_secs(5)));
    let status = ops.status(&handle.op_id).unwrap();
    assert_eq!(status.state, BackgroundOpState::Completed);
    assert_eq!(status.receipt.unwrap()["applied"], true);
}
