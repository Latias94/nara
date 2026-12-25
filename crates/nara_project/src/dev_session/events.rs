//! Bounded non-blocking session event spool (`nara_events`), readable after crashes
//! and coordinated across CLI and MCP writers via an OS file lock.

use std::{
    collections::VecDeque,
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use super::DevSession;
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
    external_drops: u64,
    history: VecDeque<EventRecord>,
    ring: VecDeque<EventRecord>,
    file_path: Option<PathBuf>,
    read_only: bool,
    file_bytes: u64,
    header: Vec<u8>,
}

/// Thread-safe, bounded event spool supporting live cursor reads and post-crash disk recovery.
#[derive(Clone)]
pub struct EventSpool {
    inner: Arc<Mutex<SpoolState>>,
    supervisor: Arc<Mutex<std::sync::Weak<Mutex<DevSession>>>>,
}

impl EventSpool {
    /// Share the live source with workers that only have this session's event stream.
    /// The foreground owner remains responsible for process lifetime.
    pub fn bind_session(&self, host: &Arc<Mutex<DevSession>>) {
        *self.supervisor.lock().unwrap_or_else(|e| e.into_inner()) = Arc::downgrade(host);
    }

    pub fn session(&self) -> Option<Arc<Mutex<DevSession>>> {
        self.supervisor
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .upgrade()
    }

    pub fn in_memory(capacity: usize) -> Self {
        Self {
            supervisor: Default::default(),
            inner: Arc::new(Mutex::new(SpoolState::new(capacity))),
        }
    }

    /// Recover history into an independent in-memory spool without writing to the source.
    pub fn snapshot(path: &Path, capacity: usize) -> io::Result<Self> {
        let spool = Self::in_memory(capacity);
        let _lock = reader_lock(path)?;
        let mut state = spool.inner.lock().unwrap_or_else(|e| e.into_inner());
        reload_from_disk(&mut state, path)?;
        // Retain the immutable crash snapshot independently of the bounded live ring.
        state.history = std::mem::take(&mut state.ring);
        drop(state);
        Ok(spool)
    }

    /// Opens an existing spool file strictly read-only without creating directories,
    /// lock files, or modifying torn crash tails.
    pub fn read_only_file(path: impl Into<PathBuf>, capacity: usize) -> io::Result<Self> {
        let path = path.into();
        let mut state = SpoolState::new(capacity);
        state.file_path = Some(path.clone());
        state.read_only = true;
        if path.is_file() {
            let _lock = reader_lock(&path)?;
            reload_from_disk(&mut state, &path)?;
        }
        Ok(Self {
            supervisor: Default::default(),
            inner: Arc::new(Mutex::new(state)),
        })
    }

    /// Opens or creates a durable newline-delimited JSON spool file so events remain readable
    /// even after a hard session crash and stay coordinated across multiple writers.
    pub fn with_file(path: impl Into<PathBuf>, capacity: usize) -> io::Result<Self> {
        let path = path.into();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let mut state = SpoolState::new(capacity);
        state.file_path = Some(path.clone());
        let lock = open_lock_file(&path)?;
        lock.lock()?;
        if path.is_file() {
            finish_torn_tail(&path)?;
            reload_from_disk(&mut state, &path)?;
        }
        drop(lock);
        Ok(Self {
            supervisor: Default::default(),
            inner: Arc::new(Mutex::new(state)),
        })
    }

    /// Records one event, enforcing serialized `<= 16 KiB` budget BEFORE storing in the ring
    /// and writing to disk under cross-process coordination so sequences never duplicate.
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
        let writer = lock_writer(&mut state).ok().flatten();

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
        let encoded = enforce_serialized_budget(&mut record);
        if state.ring.len() >= state.capacity {
            state.ring.pop_front();
            state.dropped_count = state.dropped_count.saturating_add(1);
        }
        state.ring.push_back(record.clone());

        if let Some((path, _lock)) = writer
            && !encoded.is_empty()
        {
            let line_len = encoded.len() as u64 + 1;
            if state.file_bytes.saturating_add(line_len) > MAX_SPOOL_FILE_BYTES {
                let trimmed =
                    trim_ring_to_byte_budget(&mut state.ring, MAX_SPOOL_FILE_BYTES - HEADER_BYTES);
                state.dropped_count = state.dropped_count.saturating_add(trimmed);
                if rewrite_ring_file_atomic(&path, &state.ring, state.external_drops).is_ok() {
                    state.refresh_header(&path);
                }
            } else if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path)
                && file.write_all(&encoded).is_ok()
                && file.write_all(b"\n").is_ok()
            {
                let _ = file.flush();
                state.file_bytes = state.file_bytes.saturating_add(line_len);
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
        // Keep the cumulative counter with the JSONL stream across independent CLI readers.
        if let Ok(Some((path, _lock))) = lock_writer(&mut state) {
            let total = state.external_drops.saturating_add(count);
            let line = format!("{}\n", serde_json::json!({"external_drops": total}));
            if state.file_bytes.saturating_add(line.len() as u64) > MAX_SPOOL_FILE_BYTES {
                let removed =
                    trim_ring_to_byte_budget(&mut state.ring, MAX_SPOOL_FILE_BYTES - HEADER_BYTES);
                state.dropped_count = state.dropped_count.saturating_add(removed);
                if rewrite_ring_file_atomic(&path, &state.ring, total).is_ok() {
                    state.refresh_header(&path);
                }
            } else if let Ok(mut file) = OpenOptions::new().append(true).create(true).open(&path)
                && file.write_all(line.as_bytes()).is_ok()
            {
                state.file_bytes += line.len() as u64;
            }
        }
        state.external_drops = state.external_drops.saturating_add(count);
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
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        refresh_reader(&mut state);
        let cap = limit.clamp(1, 256);
        let mut matched = state
            .history
            .iter()
            .chain(&state.ring)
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
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        refresh_reader(&mut state);
        state.dropped_count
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
    read_spool_with_drops(path).map(|(records, _)| records)
}

/// Recover records and the cumulative upstream loss counter without creating a writer.
pub fn read_spool_with_drops(path: &Path) -> io::Result<(Vec<EventRecord>, u64)> {
    let mut drops = 0;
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
        } else if let Ok(meta) = serde_json::from_str::<serde_json::Value>(trimmed)
            && let Some(n) = meta["external_drops"].as_u64()
        {
            drops = n;
        }
    }
    Ok((records, drops))
}

fn lock_file_path(path: &Path) -> PathBuf {
    let mut name: OsString = path.as_os_str().to_os_string();
    name.push(".lock");
    PathBuf::from(name)
}

fn open_lock_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_file_path(path))
}

// Appends change length. Every atomic rotation also writes a new high-water mark
// and upstream loss count in the first line, even when its byte length is unchanged.
const HEADER_BYTES: u64 = 96;
fn header(path: &Path) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(path)?
        .take(HEADER_BYTES)
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}
impl SpoolState {
    fn new(capacity: usize) -> Self {
        SpoolState {
            capacity: capacity.max(1),
            next_seq: 1,
            dropped_count: 0,
            external_drops: 0,
            history: VecDeque::new(),
            ring: VecDeque::with_capacity(capacity.clamp(1, 256)),
            file_path: None,
            read_only: false,
            file_bytes: 0,
            header: Vec::new(),
        }
    }
    fn changed(&self, path: &Path) -> io::Result<bool> {
        Ok(path.metadata()?.len() != self.file_bytes || header(path)? != self.header)
    }
    fn refresh_header(&mut self, path: &Path) {
        self.file_bytes = path.metadata().map_or(0, |m| m.len());
        self.header = header(path).unwrap_or_default();
    }
}

fn lock_writer(state: &mut SpoolState) -> io::Result<Option<(PathBuf, File)>> {
    let Some(path) = state.file_path.clone().filter(|_| !state.read_only) else {
        return Ok(None);
    };
    let lock = open_lock_file(&path)?;
    lock.lock()?;
    if path.try_exists()? && state.changed(&path)? {
        finish_torn_tail(&path)?;
        reload_from_disk(state, &path)?;
    }
    Ok(Some((path, lock)))
}

fn reader_lock(path: &Path) -> io::Result<Option<File>> {
    match File::open(lock_file_path(path)) {
        Ok(file) => {
            file.lock_shared()?;
            Ok(Some(file))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn refresh_reader(state: &mut SpoolState) {
    if let Some(path) = state.file_path.clone()
        && let Ok(_lock) = reader_lock(&path)
        && state.changed(&path).unwrap_or(false)
    {
        let _ = reload_from_disk(state, &path);
    }
}

fn finish_torn_tail(path: &Path) -> io::Result<()> {
    let mut file = OpenOptions::new().read(true).append(true).open(path)?;
    if file.metadata()?.len() > 0 {
        file.seek(SeekFrom::End(-1))?;
        let mut last = [0u8; 1];
        file.read_exact(&mut last)?;
        if last[0] != b'\n' {
            file.write_all(b"\n")?;
            file.flush()?;
        }
    }
    Ok(())
}

fn reload_from_disk(state: &mut SpoolState, path: &Path) -> io::Result<()> {
    let (mut loaded, drops) = read_spool_with_drops(path)?;
    state.external_drops = state.external_drops.max(drops);

    loaded.sort_by_key(|entry| entry.seq);
    loaded.dedup_by_key(|entry| entry.seq);
    let mut ring = VecDeque::with_capacity(state.capacity.min(256));
    let mut next_seq = state.next_seq;
    let first_seq = loaded.first().map_or(1, |entry| entry.seq);
    let rotated_drops = first_seq.saturating_sub(1);
    let mut overflow_drops = 0u64;
    for record in loaded {
        next_seq = next_seq.max(record.seq.saturating_add(1));
        if ring.len() >= state.capacity {
            ring.pop_front();
            overflow_drops = overflow_drops.saturating_add(1);
        }
        ring.push_back(record);
    }
    state.ring = ring;
    state.next_seq = next_seq;
    state.refresh_header(path);
    state.dropped_count = rotated_drops
        .saturating_add(overflow_drops)
        .saturating_add(state.external_drops);
    Ok(())
}

fn enforce_serialized_budget(record: &mut EventRecord) -> Vec<u8> {
    record.clamp_to_budget();
    let max_json_bytes = MAX_EVENT_ENTRY_BYTES.saturating_sub(1);
    let mut encoded = serde_json::to_vec(record).unwrap_or_default();
    if encoded.len() <= max_json_bytes {
        return encoded;
    }
    record.truncated = true;
    if record.data_json.take().is_some() {
        encoded = serde_json::to_vec(record).unwrap_or_default();
        if encoded.len() <= max_json_bytes {
            return encoded;
        }
    }
    // Binary-search UTF-8 character boundary on `message` so even 6x escaped control bytes fit.
    let original = record.message.clone();
    let mut low = 0usize;
    let mut high = original.len();
    let mut best = String::new();
    while low <= high {
        let mid = low + (high - low) / 2;
        let mut end = mid;
        while end > 0 && !original.is_char_boundary(end) {
            end -= 1;
        }
        let mut candidate = original[..end].to_owned();
        if end < original.len() {
            candidate.push_str("...");
        }
        record.message = candidate.clone();
        let bytes = serde_json::to_vec(record).unwrap_or_default();
        if bytes.len() <= max_json_bytes {
            best = candidate;
            encoded = bytes;
            if mid == high {
                break;
            }
            low = mid + 1;
        } else {
            if mid == 0 {
                break;
            }
            high = mid - 1;
        }
    }
    record.message = best;
    if encoded.len() > max_json_bytes {
        record.scene_revision = None;
        record.code = None;
        record.message.clear();
        encoded = serde_json::to_vec(record).unwrap_or_default();
    }
    encoded
}

fn trim_ring_to_byte_budget(ring: &mut VecDeque<EventRecord>, max_bytes: u64) -> u64 {
    let mut total: u64 = ring
        .iter()
        .map(|entry| {
            serde_json::to_vec(entry)
                .map(|b| b.len() as u64 + 1)
                .unwrap_or(0)
        })
        .sum();
    let mut dropped = 0u64;
    while total > max_bytes && ring.len() > 1 {
        if let Some(removed) = ring.pop_front() {
            let len = serde_json::to_vec(&removed)
                .map(|b| b.len() as u64 + 1)
                .unwrap_or(0);
            total = total.saturating_sub(len);
            dropped = dropped.saturating_add(1);
        }
    }
    dropped
}

fn rewrite_ring_file_atomic(
    path: &Path,
    ring: &VecDeque<EventRecord>,
    drops: u64,
) -> io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let stem = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("session-events.jsonl");
    let tmp_path = parent.join(format!(
        ".{stem}.tmp.{}.{}",
        std::process::id(),
        now_epoch_ms()
    ));
    {
        let mut file = File::create(&tmp_path)?;
        let last_seq = ring.back().map_or(0, |e| e.seq);
        writeln!(
            file,
            "{}",
            serde_json::json!({"external_drops":drops,"last_seq":last_seq})
        )?;
        for entry in ring {
            if let Ok(line) = serde_json::to_vec(entry) {
                file.write_all(&line)?;
                file.write_all(b"\n")?;
            }
        }
        file.sync_all()?;
    }
    if let Err(error) = fs::rename(&tmp_path, path) {
        #[cfg(windows)]
        {
            if path.exists() {
                let _ = fs::remove_file(path);
                if fs::rename(&tmp_path, path).is_ok() {
                    return Ok(());
                }
            }
        }
        let _ = fs::remove_file(&tmp_path);
        return Err(error);
    }
    Ok(())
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
    fn equal_length_rotations_refresh_writers_readers_and_drop_totals() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("events.jsonl");
        let push = |s: &EventSpool| {
            s.push(
                EventChannel::Runtime,
                EventLevel::Info,
                &EventStamp::default(),
                None,
                "same",
                None,
            )
        };
        let mut entry = push(&EventSpool::in_memory(1));
        let mut rotate = |seq, drops| {
            let lock = open_lock_file(&path).unwrap();
            lock.lock().unwrap();
            entry.seq = seq;
            rewrite_ring_file_atomic(&path, &VecDeque::from([entry.clone()]), drops).unwrap();
            path.metadata().unwrap().len()
        };
        let size = rotate(3, 1);
        let a = EventSpool::with_file(&path, 1).unwrap();
        let b = EventSpool::read_only_file(&path, 1).unwrap();
        let c = EventSpool::with_file(&path, 1).unwrap();
        assert_eq!(rotate(4, 2), size);
        assert_eq!(b.query(3, 1, None, None).next_cursor, 4);
        assert_eq!(b.dropped_count(), 5);
        assert_eq!(rotate(5, 3), size);
        assert_eq!(push(&a).seq, 6);
        assert_eq!(a.dropped_count(), 8);
        assert_eq!(rotate(7, 4), size);
        c.record_external_drops(2);
        assert_eq!(b.dropped_count(), 12);
        assert_eq!(push(&a).seq, 8);
    }
}
