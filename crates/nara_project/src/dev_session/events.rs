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
mod storage;
pub use nara_dev_protocol::events::{
    DEFAULT_EVENT_SPOOL_CAPACITY, EventChannel, EventLevel, EventRecord, EventSpoolPage,
    MAX_EVENT_ENTRY_BYTES,
};

/// Maximum on-disk spool size before rotation (`8 MiB`) to prevent runaway log growth.
pub(crate) const MAX_SPOOL_FILE_BYTES: u64 = 8 * 1024 * 1024;
/// Bounded timeout for cross-process event spool OS file locks so stalled peers cannot hang calls.
const SPOOL_LOCK_TIMEOUT: Duration = Duration::from_secs(2);

// At most 128 MiB of serialized data per ring even with an oversized caller hint.
const MAX_RING_ENTRIES: usize = 128 * 1024 * 1024 / MAX_EVENT_ENTRY_BYTES;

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
    // These are local losses, never reconstructed from the durable high-water mark.
    persistence_drops: u64,
    durability_warnings: u64,
    pending_snapshot: Option<PathBuf>,
    #[cfg(test)]
    fail_directory_sync: bool,
    #[cfg(test)]
    after_admission: Option<Box<dyn FnOnce() + Send>>,
    fallback: VecDeque<EventRecord>,
    history: VecDeque<EventRecord>,
    ring: VecDeque<EventRecord>,
    file_path: Option<PathBuf>,
    read_only: bool,
    needs_high_water: bool,
    file_bytes: u64,
    header: Vec<u8>,
    lock_timeout: Duration,
}

/// Thread-safe, bounded event spool supporting live cursor reads and post-crash disk recovery.
#[derive(Clone)]
pub struct EventSpool {
    // Always acquire before inner. Local readers also share the OS lease with writers.
    write_gate: Arc<Mutex<()>>,
    inner: Arc<Mutex<SpoolState>>,
    supervisor: Arc<Mutex<std::sync::Weak<Mutex<DevSession>>>>,
}

impl EventSpool {
    /// Share the live source with workers that only have this session's event stream.
    /// The foreground owner remains responsible for process lifetime.
    pub fn bind_session(&self, host: &Arc<Mutex<DevSession>>) {
        // A rebind fully replaces the weak reference. Never upgrade a torn binding.
        let mut binding = match self.supervisor.lock() {
            Ok(guard) => guard,
            Err(poison) => poison.into_inner(),
        };
        let previous = std::mem::replace(&mut *binding, Arc::downgrade(host));
        self.supervisor.clear_poison();
        drop(binding);
        drop(previous);
    }

    pub fn session(&self) -> Option<Arc<Mutex<DevSession>>> {
        self.supervisor.lock().ok()?.upgrade()
    }

    pub fn in_memory(capacity: usize) -> Self {
        Self {
            write_gate: Default::default(),
            supervisor: Default::default(),
            inner: Arc::new(Mutex::new(SpoolState::new(capacity))),
        }
    }

    /// Recover history into an independent in-memory spool without writing to the source.
    pub fn snapshot(path: &Path, capacity: usize) -> io::Result<Self> {
        Self::snapshot_with_timeout(path, capacity, SPOOL_LOCK_TIMEOUT)
    }

    pub(crate) fn snapshot_with_timeout(
        path: &Path,
        capacity: usize,
        timeout: Duration,
    ) -> io::Result<Self> {
        let mut state = SpoolState::new(capacity);
        match reader_lock(path, timeout) {
            Ok(_lock) => {
                reload_from_disk(&mut state, path)?;
                state.history = std::mem::take(&mut state.ring);
            }
            Err(e) if timeout.is_zero() && e.kind() == io::ErrorKind::TimedOut => {
                state.pending_snapshot = Some(path.to_owned())
            }
            Err(e) => return Err(e),
        }
        Ok(Self {
            write_gate: Default::default(),
            supervisor: Default::default(),
            inner: Arc::new(Mutex::new(state)),
        })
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
            write_gate: Default::default(),
            supervisor: Default::default(),
            inner: Arc::new(Mutex::new(state)),
        })
    }

    /// Opens or creates a durable newline-delimited JSON spool file so events remain readable
    /// even after a hard session crash and stay coordinated across multiple writers.
    pub fn with_file(path: impl Into<PathBuf>, capacity: usize) -> io::Result<Self> {
        Self::with_file_timeout(path, capacity, SPOOL_LOCK_TIMEOUT)
    }

    #[cfg(feature = "replay")]
    pub(crate) fn for_control(path: &Path, capacity: usize) -> io::Result<Self> {
        match Self::with_file_timeout(path, capacity, Duration::ZERO) {
            Err(e) if e.kind() == io::ErrorKind::TimedOut => {
                // Defer initial reconciliation to the first successful reader/writer lease.
                let mut state = SpoolState::new(capacity);
                state.file_path = Some(path.to_owned());
                state.lock_timeout = Duration::ZERO;
                Ok(Self {
                    inner: Arc::new(Mutex::new(state)),
                    write_gate: Default::default(),
                    supervisor: Default::default(),
                })
            }
            other => other,
        }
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
            write_gate: Default::default(),
            supervisor: Default::default(),
            inner: Arc::new(Mutex::new(state)),
        })
    }

    /// Returns a positive committed cursor (local for memory-only spools), or zero
    /// when persistence failed. Uncommitted diagnostics are never part of query pages.
    pub fn push(
        &self,
        channel: EventChannel,
        level: EventLevel,
        stamp: &EventStamp,
        code: Option<String>,
        message: impl Into<String>,
        data_json: Option<String>,
    ) -> EventRecord {
        let mut record = EventRecord {
            seq: 0,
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
        self.append_batch(std::slice::from_mut(&mut record), 0);
        record
    }

    /// Drain the bounded local diagnostic tail, without acknowledging any durable event.
    /// Each failed persistence is counted once even when this tail later overflows.
    pub fn take_uncommitted(&self) -> Vec<EventRecord> {
        let fallback = std::mem::take(&mut self.state().fallback);
        fallback.into()
    }

    pub fn record_external_drops(&self, count: u64) {
        self.append_batch(&mut [], count);
    }

    pub(super) fn append_batch(&self, records: &mut [EventRecord], drops: u64) {
        if records.is_empty() && drops == 0 {
            return;
        }
        let started = std::time::Instant::now();
        if self.history_pending() {
            self.refresh_reader();
        }
        let mut state = self.state();
        if state.read_only {
            drop(state);
            self.fallback_batch(records, drops);
            return;
        }
        if let Some(path) = state.file_path.clone() {
            drop(state);
            self.append_file(&path, records, drops, started);
            return;
        }
        if state.next_seq == u64::MAX {
            drop(state);
            self.fallback_batch(records, drops);
            return;
        }
        state.dropped_count = state.dropped_count.saturating_add(drops);
        #[cfg(test)]
        let after_admission = state.after_admission.take();
        drop(state);
        #[cfg(test)]
        if let Some(hook) = after_admission {
            hook();
        }
        // Batch losses have already been charged. Recheck admission after budgeting.
        for i in 0..records.len() {
            let record = &mut records[i];
            // Budget the widest possible cursor before taking the cache mutex.
            // Pending snapshot cursors can grow when history is reconciled.
            record.seq = u64::MAX;
            let valid = enforce_serialized_budget(record).is_ok();
            let mut state = self.state();
            if state.read_only {
                drop(state);
                self.fallback_batch(&mut records[i..], 0);
                return;
            }
            if !valid || state.next_seq == u64::MAX {
                record.seq = 0;
                state.persistence_drops = state.persistence_drops.saturating_add(1);
                continue;
            }
            record.seq = if state.pending_snapshot.is_some() {
                0
            } else {
                state.next_seq
            };
            let evicted = state.commit(record);
            drop(state);
            drop(evicted);
        }
    }

    fn fallback_batch(&self, records: &mut [EventRecord], drops: u64) {
        let mut state = self.state();
        state.persistence_drops = state
            .persistence_drops
            .saturating_add(drops)
            .saturating_add(records.len() as u64);
        drop(state);
        for record in records {
            record.seq = 0;
            if enforce_serialized_budget(record).is_err() {
                continue;
            }
            let mut state = self.state();
            let evicted = if state.fallback.len() == state.capacity.min(256) {
                state.fallback.pop_front()
            } else {
                None
            };
            state.fallback.push_back(record.clone());
            drop(state);
            drop(evicted);
        }
    }

    /// Reads a cursor-paginated slice strictly greater than `since_cursor`.
    pub fn query(
        &self,
        since_cursor: u64,
        limit: usize,
        channels: Option<&[EventChannel]>,
        min_level: Option<EventLevel>,
    ) -> EventSpoolPage {
        self.refresh_reader();
        let state = self.state();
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
            dropped_count: state.losses(),
            has_more,
        }
    }

    pub fn history_pending(&self) -> bool {
        self.state().pending_snapshot.is_some()
    }

    /// Visible commits whose durability could not be confirmed.
    pub fn durability_warnings(&self) -> u64 {
        self.state().durability_warnings
    }

    pub fn dropped_count(&self) -> u64 {
        self.refresh_reader();
        let state = self.state();
        state.losses()
    }

    #[cfg(feature = "replay")]
    pub(crate) fn cached_losses(&self) -> Option<u64> {
        self.inner.try_lock().ok().map(|state| state.losses())
    }

    pub fn file_path(&self) -> Option<PathBuf> {
        let state = self.state();
        state
            .file_path
            .clone()
            .or_else(|| state.pending_snapshot.clone())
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
    ensure_spool_size(file.metadata()?.len())?;
    let mut reader = BufReader::new(file.take(MAX_SPOOL_FILE_BYTES + 1));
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
    if reader.get_ref().limit() == 0 {
        return Err(io::ErrorKind::FileTooLarge.into());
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
            return Ok(read_any.then_some(false));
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
        .write(true)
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
    let mut file = file;
    file.seek(SeekFrom::End(0))?;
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
            capacity: capacity.clamp(1, MAX_RING_ENTRIES),
            next_seq: 1,
            dropped_count: 0,
            external_drops: 0,
            persistence_drops: 0,
            durability_warnings: 0,
            pending_snapshot: None,
            #[cfg(test)]
            fail_directory_sync: false,
            #[cfg(test)]
            after_admission: None,
            fallback: VecDeque::new(),
            history: VecDeque::new(),
            ring: VecDeque::with_capacity(capacity.clamp(1, 256)),
            file_path: None,
            read_only: false,
            needs_high_water: false,
            file_bytes: 0,
            header: Vec::new(),
            lock_timeout: SPOOL_LOCK_TIMEOUT,
        }
    }
    fn losses(&self) -> u64 {
        self.dropped_count.saturating_add(self.persistence_drops)
    }

    fn commit(&mut self, record: &EventRecord) -> Option<EventRecord> {
        let evicted = if self.ring.len() == self.capacity {
            self.dropped_count = self.dropped_count.saturating_add(1);
            self.ring.pop_front()
        } else {
            None
        };
        if record.seq != 0 {
            self.next_seq = record.seq.saturating_add(1);
        }
        self.ring.push_back(record.clone());
        evicted
    }
    fn warn(&mut self) {
        self.durability_warnings = self.durability_warnings.saturating_add(1);
    }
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

fn ensure_spool_size(len: u64) -> io::Result<()> {
    if len > MAX_SPOOL_FILE_BYTES {
        Err(io::ErrorKind::FileTooLarge.into())
    } else {
        Ok(())
    }
}

fn finish_torn_tail(path: &Path) -> io::Result<bool> {
    let mut file = open_spool_append(path, false)?;
    let len = file.metadata()?.len();
    ensure_spool_size(len)?;
    if len == 0 {
        return Ok(false);
    }
    file.seek(SeekFrom::End(-1))?;
    let mut last = [0];
    file.read_exact(&mut last)?;
    if last[0] == b'\n' {
        return Ok(false);
    }
    let mut end = len - 1;
    let mut block = [0; 4096];
    while end > 0 {
        let start = end.saturating_sub(block.len() as u64);
        let bytes = &mut block[..(end - start) as usize];
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(bytes)?;
        if let Some(index) = bytes.iter().rposition(|b| *b == b'\n') {
            end = start + index as u64 + 1;
            break;
        }
        end = start;
    }
    file.set_len(end)?;
    Ok(true)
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
    (state.file_bytes, state.header) = spool_metadata_and_header(path)?;
    state.dropped_count = rotated_drops
        .saturating_add(overflow_drops)
        .saturating_add(state.external_drops);
    Ok(())
}

fn enforce_serialized_budget(record: &mut EventRecord) -> io::Result<Vec<u8>> {
    record.clamp_to_budget();
    let max_json_bytes = MAX_EVENT_ENTRY_BYTES.saturating_sub(1);
    let mut encoded = serde_json::to_vec(record)?;
    if encoded.len() <= max_json_bytes {
        return Ok(encoded);
    }
    record.truncated = true;
    if record.data_json.take().is_some() {
        encoded = serde_json::to_vec(record)?;
        if encoded.len() <= max_json_bytes {
            return Ok(encoded);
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
        let bytes = serde_json::to_vec(record)?;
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
        encoded = serde_json::to_vec(record)?;
    }
    Ok(encoded)
}

fn trim_ring_to_byte_budget(ring: &mut VecDeque<EventRecord>, max_bytes: u64) -> io::Result<()> {
    let mut remaining = max_bytes;
    let mut retained = 0;
    for entry in ring.iter().rev() {
        let size = crate::bounded_json::BoundedJson::line(entry, 0)?.total_bytes as u64;
        let Some(rest) = remaining.checked_sub(size) else {
            break;
        };
        remaining = rest;
        retained += 1;
    }
    ring.drain(..ring.len() - retained);
    Ok(())
}

fn rewrite_ring_file_atomic(
    path: &Path,
    ring: &VecDeque<EventRecord>,
    drops: u64,
) -> io::Result<SafeDir> {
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
        serde_json::to_writer(&mut bytes, entry)?;
        bytes.push(b'\n');
    }
    let mut staged = dir.stage_file(false)?;
    staged.file().write_all(&bytes)?;
    staged.file().sync_all()?;
    staged.publish(name, true)?;
    drop(staged);
    Ok(dir)
}

pub(super) fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

#[cfg(test)]
mod tests;
