//! Bounded non-blocking session event spool (`nara_events`), readable after crashes.

use std::{
    collections::VecDeque,
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

pub use nara_dev_protocol::events::{
    DEFAULT_EVENT_SPOOL_CAPACITY, EventChannel, EventLevel, EventRecord, EventSpoolPage,
    MAX_EVENT_ENTRY_BYTES,
};

/// Maximum on-disk spool size before rotation (`8 MiB`) to prevent runaway log growth.
const MAX_SPOOL_FILE_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Debug, Clone, Default)]
pub struct EventStamp {
    pub session_epoch: Option<u64>,
    pub fixed_tick: Option<u64>,
    pub frame_index: Option<u64>,
    pub scene_revision: Option<String>,
}

struct SpoolState {
    capacity: usize,
    next_seq: u64,
    dropped_count: u64,
    ring: VecDeque<EventRecord>,
    file_path: Option<PathBuf>,
    file_bytes: u64,
}

/// Thread-safe, bounded event spool supporting live cursor reads and post-crash disk recovery.
#[derive(Clone)]
pub struct EventSpool {
    inner: Arc<Mutex<SpoolState>>,
}

impl EventSpool {
    pub fn in_memory(capacity: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(SpoolState {
                capacity: capacity.max(1),
                next_seq: 1,
                dropped_count: 0,
                ring: VecDeque::with_capacity(capacity.clamp(1, 256)),
                file_path: None,
                file_bytes: 0,
            })),
        }
    }

    /// Opens or creates a durable newline-delimited JSON spool file so events remain readable
    /// even after a hard session crash.
    pub fn with_file(path: impl Into<PathBuf>, capacity: usize) -> io::Result<Self> {
        let path = path.into();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let mut ring = VecDeque::with_capacity(capacity.clamp(1, 256));
        let mut next_seq = 1u64;
        let mut dropped_count = 0u64;
        let mut file_bytes = 0u64;
        if path.is_file() {
            let loaded = read_spool_file(&path)?;
            file_bytes = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            for record in loaded {
                next_seq = next_seq.max(record.seq.saturating_add(1));
                if ring.len() >= capacity.max(1) {
                    ring.pop_front();
                    dropped_count = dropped_count.saturating_add(1);
                }
                ring.push_back(record);
            }
        }
        Ok(Self {
            inner: Arc::new(Mutex::new(SpoolState {
                capacity: capacity.max(1),
                next_seq,
                dropped_count,
                ring,
                file_path: Some(path),
                file_bytes,
            })),
        })
    }

    /// Records one event, clamping it to `<= 16 KiB` and tracking overflow drops explicitly.
    pub fn push(
        &self,
        channel: EventChannel,
        level: EventLevel,
        stamp: &EventStamp,
        code: Option<String>,
        message: impl Into<String>,
        data_json: Option<String>,
    ) -> EventRecord {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let seq = state.next_seq;
        state.next_seq = state.next_seq.saturating_add(1);
        let mut record = EventRecord {
            seq,
            timestamp_ms: now_epoch_ms(),
            channel,
            level,
            session_epoch: stamp.session_epoch,
            fixed_tick: stamp.fixed_tick,
            frame_index: stamp.frame_index,
            scene_revision: stamp.scene_revision.clone(),
            code,
            message: message.into(),
            data_json,
            truncated: false,
        };
        record.clamp_to_budget();
        if state.ring.len() >= state.capacity {
            state.ring.pop_front();
            state.dropped_count = state.dropped_count.saturating_add(1);
        }
        state.ring.push_back(record.clone());
        if let Some(path) = state.file_path.clone()
            && let Ok(mut encoded) = serde_json::to_vec(&record)
        {
            if encoded.len() > MAX_EVENT_ENTRY_BYTES {
                record.data_json = None;
                record.truncated = true;
                encoded = serde_json::to_vec(&record).unwrap_or_default();
            }
            if !encoded.is_empty() {
                encoded.push(b'\n');
                if state.file_bytes.saturating_add(encoded.len() as u64) > MAX_SPOOL_FILE_BYTES {
                    let _ = rewrite_ring_file(&path, &state.ring);
                    state.file_bytes = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                } else if let Ok(mut file) =
                    OpenOptions::new().create(true).append(true).open(&path)
                    && file.write_all(&encoded).is_ok()
                {
                    let _ = file.flush();
                    state.file_bytes = state.file_bytes.saturating_add(encoded.len() as u64);
                }
            }
        }
        record
    }

    /// Explicitly accounts for non-control frames dropped upstream (e.g. NDC1 telemetry ring overflow).
    pub fn record_external_drops(&self, count: u64) {
        if count == 0 {
            return;
        }
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state.dropped_count = state.dropped_count.saturating_add(count);
    }

    /// Reads a cursor-paginated slice strictly greater than `since_cursor`.
    pub fn query(
        &self,
        since_cursor: u64,
        limit: usize,
        channels: Option<&[EventChannel]>,
        min_level: Option<EventLevel>,
    ) -> EventSpoolPage {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let cap = limit.clamp(1, 256);
        let mut matched = state
            .ring
            .iter()
            .filter(|entry| entry.seq > since_cursor)
            .filter(|entry| channels.is_none_or(|allowed| allowed.contains(&entry.channel)))
            .filter(|entry| min_level.is_none_or(|level| entry.level <= level));
        let mut events = Vec::with_capacity(cap.min(64));
        for entry in matched.by_ref().take(cap) {
            events.push(entry.clone());
        }
        let has_more = matched.next().is_some();
        let next_cursor = events.last().map_or(since_cursor, |last| last.seq);
        EventSpoolPage {
            events,
            next_cursor,
            dropped_count: state.dropped_count,
            has_more,
        }
    }

    pub fn dropped_count(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .dropped_count
    }

    pub fn file_path(&self) -> Option<PathBuf> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .file_path
            .clone()
    }
}

/// Reads persisted spool entries from disk (ignoring any trailing partial crash line).
pub fn read_spool_file(path: &Path) -> io::Result<Vec<EventRecord>> {
    let file = File::open(path)?;
    let reader = BufReader::new(file);
    let mut records = Vec::new();
    for line in reader.lines() {
        let Ok(line) = line else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(record) = serde_json::from_str::<EventRecord>(trimmed) {
            records.push(record);
        }
    }
    Ok(records)
}

fn rewrite_ring_file(path: &Path, ring: &VecDeque<EventRecord>) -> io::Result<()> {
    let mut file = File::create(path)?;
    for entry in ring {
        if let Ok(line) = serde_json::to_vec(entry) {
            file.write_all(&line)?;
            file.write_all(b"\n")?;
        }
    }
    file.flush()
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}
