//! Bounded non-blocking session event spool (`nara_events`), readable after crashes
//! and coordinated across CLI and MCP writers via an OS file lock.

use std::{
    collections::VecDeque,
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use nara_core::{
    fs::{CanonicalPath, SafeDir, is_link, is_link_at, open_nofollow_options, same_file},
    vfs::{lock_file_exclusive_with_timeout, lock_file_shared_with_timeout},
};

use super::DevSession;
pub use nara_dev_protocol::events::{
    DEFAULT_EVENT_SPOOL_CAPACITY, EventChannel, EventLevel, EventRecord, EventSpoolPage,
    MAX_EVENT_ENTRY_BYTES,
};

/// Maximum on-disk spool size before rotation (`8 MiB`) to prevent runaway log growth.
const MAX_SPOOL_FILE_BYTES: u64 = 8 * 1024 * 1024;
/// Bounded timeout for cross-process event spool OS file locks so stalled peers cannot hang calls.
const SPOOL_LOCK_TIMEOUT: Duration = Duration::from_secs(2);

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
    lock_timeout: Duration,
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
        let _lock = reader_lock(path, SPOOL_LOCK_TIMEOUT)?;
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
        if let Some(file) = open_spool_read(&path)? {
            drop(file);
            let _lock = reader_lock(&path, state.lock_timeout)?;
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
        Self::with_file_timeout(path, capacity, SPOOL_LOCK_TIMEOUT)
    }

    fn with_file_timeout(
        path: impl Into<PathBuf>,
        capacity: usize,
        lock_timeout: Duration,
    ) -> io::Result<Self> {
        let path = path.into();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let mut state = SpoolState::new(capacity);
        state.file_path = Some(path.clone());
        state.lock_timeout = lock_timeout;
        let lock = open_lock_file(&path)?;
        lock_file_exclusive_with_timeout(&lock, lock_timeout, || false)?;
        if let Some(file) = open_spool_read(&path)? {
            drop(file);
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
            } else if let Ok(mut file) = open_spool_append(&path, true)
                && file.write_all(&encoded).is_ok()
                && file.write_all(b"\n").is_ok()
            {
                let _ = file.flush();
                state.file_bytes = state.file_bytes.saturating_add(line_len);
            } else {
                state.dropped_count = state.dropped_count.saturating_add(1);
            }
        } else if state.file_path.is_some() && !state.read_only && !encoded.is_empty() {
            // Disk persistence timed out or failed; account for the persistence drop so a later
            // `reload_from_disk` never silently loses the event with zero drop accounting.
            state.dropped_count = state.dropped_count.saturating_add(1);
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
            } else if let Ok(mut file) = open_spool_append(&path, true)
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

/// Maximum line buffer size while scanning persisted JSONL spools (`MAX_EVENT_ENTRY_BYTES + 1`).
const MAX_SPOOL_LINE_BYTES: usize = MAX_EVENT_ENTRY_BYTES + 1;

/// Recover records and the cumulative upstream loss counter without creating a writer.
pub fn read_spool_with_drops(path: &Path) -> io::Result<(Vec<EventRecord>, u64)> {
    let (parent, name) = split_parent_and_name(path)?;
    let dir = SafeDir::open_canonical_root(parent)?;
    let file = dir.open_file(name)?;
    let mut reader = BufReader::new(file);
    let mut drops = 0;
    let mut records = Vec::new();
    let mut line_buf = Vec::new();
    while let Some(within_limit) =
        read_bounded_line(&mut reader, &mut line_buf, MAX_SPOOL_LINE_BYTES)?
    {
        if !within_limit {
            continue;
        }
        let Ok(line) = std::str::from_utf8(&line_buf) else {
            continue;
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

/// Reads one newline-terminated line into `buf`, never buffering more than `max_bytes`.
///
/// Returns `Ok(None)` at EOF, `Ok(Some(true))` when the line fit within `max_bytes`, and
/// `Ok(Some(false))` when an oversized line was drained and discarded without unbounded allocation.
fn read_bounded_line(
    reader: &mut impl BufRead,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> io::Result<Option<bool>> {
    buf.clear();
    let mut oversized = false;
    let mut read_any = false;
    loop {
        let available = match reader.fill_buf() {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if available.is_empty() {
            return Ok(read_any.then_some(!oversized));
        }
        read_any = true;
        let newline = available.iter().position(|&b| b == b'\n');
        let take = newline.map_or(available.len(), |pos| pos + 1);
        if !oversized {
            let remaining = max_bytes.saturating_sub(buf.len());
            if take <= remaining {
                buf.extend_from_slice(&available[..take]);
            } else {
                oversized = true;
                buf.clear();
            }
        }
        reader.consume(take);
        if newline.is_some() {
            return Ok(Some(!oversized));
        }
    }
}

fn split_parent_and_name(path: &Path) -> io::Result<(&Path, &str)> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a portable UTF-8 event spool filename",
            )
        })?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    Ok((parent, name))
}

fn lock_file_name(name: &str) -> String {
    format!("{name}.lock")
}

fn open_spool_read(path: &Path) -> io::Result<Option<File>> {
    let (parent, name) = split_parent_and_name(path)?;
    let dir = match SafeDir::open_canonical_root(parent) {
        Ok(dir) => dir,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    match dir.open_file(name) {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn open_spool_append(path: &Path, create: bool) -> io::Result<File> {
    let (parent, name) = split_parent_and_name(path)?;
    let dir = SafeDir::open_canonical_root(parent)?;
    let canonical_parent = CanonicalPath::resolve_existing(parent)?;
    let target = canonical_parent.join_portable(name);
    match is_link_at(&target) {
        Ok(true) => {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "refusing to follow link at event spool path",
            ));
        }
        Ok(false) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let file = open_nofollow_options()
        .read(true)
        .append(true)
        .create(create)
        .open(&target)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || is_link(&metadata) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "event spool path must be a regular file",
        ));
    }
    let verified = dir.open_file(name)?;
    if !same_file(&file, &verified)? {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "event spool path changed during open",
        ));
    }
    Ok(file)
}

fn open_lock_file(path: &Path) -> io::Result<File> {
    let (parent, name) = split_parent_and_name(path)?;
    let dir = SafeDir::open_canonical_root(parent)?;
    dir.lock_file(&lock_file_name(name))
}

// Appends change length. Every atomic rotation also writes a new high-water mark
// and upstream loss count in the first line, even when its byte length is unchanged.
const HEADER_BYTES: u64 = 96;
fn spool_metadata_and_header(path: &Path) -> io::Result<(u64, Vec<u8>)> {
    let (parent, name) = split_parent_and_name(path)?;
    let dir = SafeDir::open_canonical_root(parent)?;
    let entry = dir.file_entry(name)?;
    let mut bytes = Vec::new();
    dir.open_file(name)?
        .take(HEADER_BYTES)
        .read_to_end(&mut bytes)?;
    Ok((entry.bytes, bytes))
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
            lock_timeout: SPOOL_LOCK_TIMEOUT,
        }
    }
    fn changed(&self, path: &Path) -> io::Result<bool> {
        let (bytes, hdr) = spool_metadata_and_header(path)?;
        Ok(bytes != self.file_bytes || hdr != self.header)
    }
    fn refresh_header(&mut self, path: &Path) {
        if let Ok((bytes, hdr)) = spool_metadata_and_header(path) {
            self.file_bytes = bytes;
            self.header = hdr;
        } else {
            self.file_bytes = 0;
            self.header.clear();
        }
    }
}

fn lock_writer(state: &mut SpoolState) -> io::Result<Option<(PathBuf, File)>> {
    let Some(path) = state.file_path.clone().filter(|_| !state.read_only) else {
        return Ok(None);
    };
    let lock = open_lock_file(&path)?;
    lock_file_exclusive_with_timeout(&lock, state.lock_timeout, || false)?;
    match state.changed(&path) {
        Ok(true) => {
            finish_torn_tail(&path)?;
            reload_from_disk(state, &path)?;
        }
        Ok(false) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    Ok(Some((path, lock)))
}

fn reader_lock(path: &Path, timeout: Duration) -> io::Result<Option<File>> {
    let (parent, name) = split_parent_and_name(path)?;
    let dir = match SafeDir::open_canonical_root(parent) {
        Ok(dir) => dir,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    match dir.open_file(&lock_file_name(name)) {
        Ok(file) => {
            lock_file_shared_with_timeout(&file, timeout, || false)?;
            Ok(Some(file))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn refresh_reader(state: &mut SpoolState) {
    if let Some(path) = state.file_path.clone()
        && let Ok(_lock) = reader_lock(&path, state.lock_timeout)
        && state.changed(&path).unwrap_or(false)
    {
        let _ = reload_from_disk(state, &path);
    }
}

fn finish_torn_tail(path: &Path) -> io::Result<()> {
    let mut file = open_spool_append(path, false)?;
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
    let (parent, name) = split_parent_and_name(path)?;
    let dir = SafeDir::open_canonical_root(parent)?;
    let mut bytes = Vec::new();
    let last_seq = ring.back().map_or(0, |e| e.seq);
    writeln!(
        bytes,
        "{}",
        serde_json::json!({"external_drops": drops, "last_seq": last_seq})
    )?;
    for entry in ring {
        if let Ok(line) = serde_json::to_vec(entry) {
            bytes.write_all(&line)?;
            bytes.write_all(b"\n")?;
        }
    }
    dir.write_atomic(name, &bytes, false)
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

    #[test]
    fn read_spool_skips_oversized_lines_and_recovers_neighboring_events() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("events.jsonl");
        let mem = EventSpool::in_memory(8);
        let first = mem.push(
            EventChannel::Lifecycle,
            EventLevel::Info,
            &EventStamp::default(),
            None,
            "before-oversized",
            None,
        );
        let second = mem.push(
            EventChannel::Lifecycle,
            EventLevel::Info,
            &EventStamp::default(),
            None,
            "after-oversized",
            None,
        );

        let mut payload = Vec::new();
        payload.extend_from_slice(&serde_json::to_vec(&first).unwrap());
        payload.push(b'\n');
        // Write a 256 KiB single line (16x larger than MAX_EVENT_ENTRY_BYTES) plus an
        // oversized trailing line without a newline.
        payload.extend(std::iter::repeat_n(b'X', 256 * 1024));
        payload.push(b'\n');
        payload.extend_from_slice(&serde_json::to_vec(&second).unwrap());
        payload.push(b'\n');
        payload.extend(std::iter::repeat_n(b'Y', MAX_EVENT_ENTRY_BYTES * 4));
        fs::write(&path, payload).unwrap();

        let (records, drops) = read_spool_with_drops(&path).unwrap();
        assert_eq!(drops, 0);
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].message, "before-oversized");
        assert_eq!(records[1].message, "after-oversized");
    }

    #[test]
    fn event_spool_rejects_symlink_targets_and_preserves_old_file_when_rotation_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let spool_path = tmp.path().join("events.jsonl");
        let spool = EventSpool::with_file(&spool_path, 4).unwrap();
        let entry = spool.push(
            EventChannel::Runtime,
            EventLevel::Info,
            &EventStamp::default(),
            None,
            "initial",
            None,
        );
        drop(spool);

        // On Windows, holding the existing spool file open with share_mode(0) blocks replacement;
        // atomic rotation must fail WITHOUT deleting the existing spool file.
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt as _;
            let held = fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&spool_path)
                .unwrap();
            let err = rewrite_ring_file_atomic(&spool_path, &VecDeque::from([entry.clone()]), 9)
                .unwrap_err();
            let _ = err;
            drop(held);
            let recovered = read_spool_file(&spool_path).unwrap();
            assert_eq!(recovered.len(), 1);
            assert_eq!(recovered[0].message, "initial");
        }
        #[cfg(not(windows))]
        let _ = entry;

        // Symlinked spool files must be rejected by confined opens.
        // Fail immediately on Unix if symlink creation fails; on Windows only skip on explicit
        // ERROR_PRIVILEGE_NOT_HELD (1314) when unprivileged symlink creation is disabled.
        let outside = tmp.path().join("outside.jsonl");
        fs::write(&outside, b"").unwrap();
        let linked = tmp.path().join("linked.jsonl");
        let created_link = {
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&outside, &linked)
                    .expect("creating symlink fixture must succeed on Unix");
                true
            }
            #[cfg(windows)]
            {
                const ERROR_PRIVILEGE_NOT_HELD: i32 = 1314;
                match std::os::windows::fs::symlink_file(&outside, &linked) {
                    Ok(()) => true,
                    Err(err) if err.raw_os_error() == Some(ERROR_PRIVILEGE_NOT_HELD) => {
                        eprintln!(
                            "skipping Windows file-symlink spool check: ERROR_PRIVILEGE_NOT_HELD (1314): {err}"
                        );
                        false
                    }
                    Err(err) => {
                        panic!("unexpected error creating Windows symlink fixture: {err}")
                    }
                }
            }
        };
        if created_link {
            assert_eq!(
                read_spool_with_drops(&linked).unwrap_err().kind(),
                io::ErrorKind::PermissionDenied
            );
            assert_eq!(
                EventSpool::read_only_file(&linked, 4).err().unwrap().kind(),
                io::ErrorKind::PermissionDenied
            );
            assert_eq!(
                EventSpool::with_file(&linked, 4).err().unwrap().kind(),
                io::ErrorKind::PermissionDenied
            );
        }
    }

    #[test]
    fn event_spool_lock_contention_times_out_and_degrades_gracefully() {
        let tmp = tempfile::tempdir().unwrap();
        let spool_path = tmp.path().join("events.jsonl");
        let spool =
            EventSpool::with_file_timeout(&spool_path, 8, Duration::from_millis(40)).unwrap();
        spool.push(
            EventChannel::Runtime,
            EventLevel::Info,
            &EventStamp::default(),
            None,
            "persisted-before-lock",
            None,
        );

        let held_lock = open_lock_file(&spool_path).unwrap();
        held_lock.try_lock().unwrap();

        let started = std::time::Instant::now();
        let open_err = EventSpool::with_file_timeout(&spool_path, 8, Duration::from_millis(40))
            .err()
            .expect("contended with_file must time out");
        assert_eq!(open_err.kind(), io::ErrorKind::TimedOut);

        let record = spool.push(
            EventChannel::Runtime,
            EventLevel::Warning,
            &EventStamp::default(),
            None,
            "in-memory-under-contention",
            None,
        );
        assert_eq!(record.seq, 2);

        spool.record_external_drops(3);
        let page = spool.query(0, 16, None, None);
        assert_eq!(page.events.len(), 2);
        assert_eq!(page.events[1].message, "in-memory-under-contention");
        // 1 unpersisted push drop under contention + 3 explicit external drops.
        assert_eq!(page.dropped_count, 4);
        assert_eq!(spool.dropped_count(), 4);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "contended EventSpool operations must complete within bounded timeout (took {:?})",
            started.elapsed()
        );
        drop(held_lock);
    }
}
