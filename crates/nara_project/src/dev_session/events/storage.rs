//! File leases serialize durable mutations. The cache mutex only protects
//! snapshots and commits, never lock acquisition, file I/O or directory sync.
use super::*;

impl EventSpool {
    pub(super) fn state(&self) -> std::sync::MutexGuard<'_, SpoolState> {
        loop {
            let mut state = match self.inner.lock() {
                Ok(guard) => return guard,
                Err(poison) => poison.into_inner(),
            };
            // Preserve only configuration and local loss counters. A file-backed
            // spool can rebuild cursors under its next lease. Memory-only cursors
            // have no independent source of truth, so fence further commits.
            let mut fresh = SpoolState::new(state.capacity);
            fresh.file_path = state.file_path.take();
            fresh.read_only = state.read_only || fresh.file_path.is_none();
            fresh.needs_high_water = fresh.file_path.is_some();
            fresh.lock_timeout = state.lock_timeout;
            fresh.persistence_drops = state.persistence_drops;
            fresh.durability_warnings = state.durability_warnings.saturating_add(1);
            if fresh.file_path.is_none() {
                fresh.dropped_count = state
                    .dropped_count
                    .saturating_add(state.ring.len() as u64)
                    .saturating_add(state.history.len() as u64);
            }
            let retired = std::mem::replace(&mut *state, fresh);
            self.inner.clear_poison();
            drop(state);
            drop(retired);
        }
    }

    // A writer may have committed bytes before updating the cache. Invalidate
    // the metadata fast path even when the replacement has exactly the same size.
    fn recover_gate<'a>(
        &self,
        gate: std::sync::MutexGuard<'a, ()>,
    ) -> std::sync::MutexGuard<'a, ()> {
        let mut state = self.state();
        state.file_bytes = u64::MAX;
        state.warn();
        self.write_gate.clear_poison();
        gate
    }

    pub(super) fn refresh_reader(&self) {
        let (pending, path, timeout) = {
            let state = self.state();
            (
                state.pending_snapshot.clone(),
                state.file_path.clone(),
                state.lock_timeout,
            )
        };
        // Never contend with a local writer's zero-timeout OS lock. Queries can
        // use the last committed cache while another thread refreshes or writes.
        let _gate = match self.write_gate.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::Poisoned(e)) => self.recover_gate(e.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => return,
        };
        let result = if let Some(path) = pending {
            reader_lock(&path, Duration::ZERO).and_then(|_guard| self.resolve_snapshot(&path))
        } else if let Some(path) = path {
            reader_lock(&path, timeout).and_then(|_guard| self.reconcile_or_reset(&path, false))
        } else {
            return;
        };
        if let Err(e) = result
            && !matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::NotFound)
        {
            self.state().warn();
        }
    }

    fn resolve_snapshot(&self, path: &Path) -> io::Result<()> {
        let capacity = self.state().capacity;
        let mut recovered = SpoolState::new(capacity);
        // A retired session may have removed the history while we waited for
        // the lease. The live tail must still become visible in that case.
        match reload_from_disk(&mut recovered, path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => recovered = SpoolState::new(capacity),
            Err(e) => return Err(e),
        }
        let mut state = self.state();
        let Some(pending) = state.pending_snapshot.take() else {
            return Ok(());
        };
        std::mem::swap(&mut state.history, &mut recovered.ring);
        let mut next = recovered.next_seq;
        let available = usize::try_from(u64::MAX - next).unwrap_or(usize::MAX);
        let count = available.min(state.ring.len());
        let overflow = state.ring.split_off(count);
        for event in &mut state.ring {
            event.seq = next;
            next += 1;
        }
        state.dropped_count = state
            .dropped_count
            .saturating_add(recovered.dropped_count)
            .saturating_add(overflow.len() as u64);
        state.next_seq = next;
        drop(state);
        drop((pending, overflow));
        Ok(())
    }

    fn reset_disk_cache(&self) {
        let mut state = self.state();
        state.file_bytes = 0;
        state.header.clear();
        // Keep the sequence high-water mark so existing cursors remain usable.
        let retired = std::mem::take(&mut state.ring);
        drop(state);
        drop(retired);
    }

    fn reconcile_or_reset(&self, path: &Path, force: bool) -> io::Result<()> {
        match self.reconcile(path, force) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.reset_disk_cache();
                Ok(())
            }
            result => result,
        }
    }

    fn reconcile(&self, path: &Path, force: bool) -> io::Result<()> {
        let (bytes, header) = spool_metadata_and_header(path)?;
        let mut recovered = {
            let state = self.state();
            if !force
                && !state.needs_high_water
                && bytes == state.file_bytes
                && header == state.header
            {
                return Ok(());
            }
            let mut recovered = SpoolState::new(state.capacity);
            recovered.next_seq = state.next_seq;
            recovered.external_drops = state.external_drops;
            recovered
        };
        reload_from_disk(&mut recovered, path)?;
        let mut state = self.state();
        // Fallback and local loss counters may change during a disk read.
        std::mem::swap(&mut state.ring, &mut recovered.ring);
        state.dropped_count = recovered.dropped_count;
        // Empty, header-only and missing files cannot prove cursor continuity.
        if recovered.next_seq > 1 {
            state.needs_high_water = false;
        }
        state.next_seq = recovered.next_seq;
        state.external_drops = recovered.external_drops;
        state.file_bytes = recovered.file_bytes;
        std::mem::swap(&mut state.header, &mut recovered.header);
        Ok(())
    }

    fn writer(&self, path: &Path, started: std::time::Instant) -> io::Result<File> {
        let timeout = self.state().lock_timeout;
        let lock = open_lock_file(path)?;
        lock_file_exclusive_with_timeout(&lock, timeout.saturating_sub(started.elapsed()), || {
            false
        })?;
        match finish_torn_tail(path) {
            Ok(repaired) => self.reconcile_or_reset(path, repaired)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => self.reset_disk_cache(),
            Err(e) => return Err(e),
        }
        Ok(lock)
    }

    pub(super) fn append_file(
        &self,
        path: &Path,
        records: &mut [EventRecord],
        drops: u64,
        started: std::time::Instant,
    ) {
        let _gate = match self.write_gate.lock() {
            Ok(guard) => guard,
            Err(poison) => self.recover_gate(poison.into_inner()),
        };
        let Ok(_lease) = self.writer(path, started) else {
            self.fallback_batch(records, drops);
            return;
        };
        let state = self.state();
        if state.needs_high_water || state.read_only {
            drop(state);
            self.fallback_batch(records, drops);
            return;
        }
        let external = state.external_drops.saturating_add(drops);
        drop(state);
        if drops != 0 {
            let line = serde_json::json!({"external_drops":external}).to_string();
            if self.persist(path, line.as_bytes(), None, external).is_err() {
                self.fallback_batch(records, drops);
                return;
            }
            let mut state = self.state();
            state.external_drops = external;
            state.dropped_count = state.dropped_count.saturating_add(drops);
        }
        for i in 0..records.len() {
            let record = &mut records[i];
            let state = self.state();
            if state.needs_high_water || state.read_only {
                drop(state);
                self.fallback_batch(&mut records[i..], 0);
                return;
            }
            record.seq = state.next_seq;
            drop(state);
            let bytes = enforce_serialized_budget(record);
            if record.seq == u64::MAX
                || bytes
                    .and_then(|bytes| self.persist(path, &bytes, Some(record), external))
                    .is_err()
            {
                // A failed append can leave a torn line. Repair it under the next lease.
                self.fallback_batch(&mut records[i..], 0);
                return;
            }
        }
    }

    fn persist(
        &self,
        path: &Path,
        bytes: &[u8],
        record: Option<&EventRecord>,
        external: u64,
    ) -> io::Result<()> {
        let len = bytes.len() as u64 + 1;
        if self.state().file_bytes.saturating_add(len) > MAX_SPOOL_FILE_BYTES {
            return self.rotate(path, record, external);
        }
        let mut file = open_spool_append(path, true)?;
        file.write_all(bytes)?;
        file.write_all(b"\n")?;
        let warning = file.flush().is_err();
        let mut state = self.state();
        if warning {
            state.warn();
        }
        state.file_bytes += len;
        if let Some(record) = record {
            let evicted = state.commit(record);
            drop(state);
            drop(evicted);
        }
        Ok(())
    }

    fn rotate(&self, path: &Path, record: Option<&EventRecord>, external: u64) -> io::Result<()> {
        let (mut ring, capacity) = {
            let state = self.state();
            (state.ring.clone(), state.capacity)
        };
        if let Some(record) = record {
            ring.push_back(record.clone());
        }
        let before = ring.len();
        while ring.len() > capacity {
            ring.pop_front();
        }
        trim_ring_to_byte_budget(&mut ring, MAX_SPOOL_FILE_BYTES - HEADER_BYTES)?;
        let dir = rewrite_ring_file_atomic(path, &ring, external)?;
        #[cfg(test)]
        let synced = if self.state().fail_directory_sync {
            Err(io::Error::other("injected sync failure"))
        } else {
            dir.sync_entries()
        };
        #[cfg(not(test))]
        let synced = dir.sync_entries();
        let metadata = spool_metadata_and_header(path);
        let mut state = self.state();
        if synced.is_err() || metadata.is_err() {
            state.warn();
        }
        state.dropped_count = state
            .dropped_count
            .saturating_add((before - ring.len()) as u64);
        std::mem::swap(&mut state.ring, &mut ring);
        if record.is_some() {
            state.next_seq += 1;
        }
        (state.file_bytes, state.header) = metadata.unwrap_or((MAX_SPOOL_FILE_BYTES, Vec::new()));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotation_trims_all_excess_records_after_capacity_shrinks() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("events.jsonl");
        let spool = EventSpool::with_file(&path, 4).unwrap();
        for message in ["one", "two", "three", "four"] {
            spool.push(
                EventChannel::Runtime,
                EventLevel::Info,
                &EventStamp::default(),
                None,
                message,
                None,
            );
        }
        spool.state().capacity = 1;
        spool.rotate(&path, None, 0).unwrap();
        let records = read_spool_file(&path).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].message, "four");
        assert_eq!(spool.state().dropped_count, 3);
    }

    #[test]
    fn retired_history_does_not_hide_the_live_tail() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("events.jsonl");
        File::create(&path).unwrap();
        let lock = open_lock_file(&path).unwrap();
        lock.lock().unwrap();
        let spool = EventSpool::snapshot_with_timeout(&path, 8, Duration::ZERO).unwrap();
        let record = spool.push(
            EventChannel::Runtime,
            EventLevel::Info,
            &EventStamp::default(),
            None,
            "live",
            None,
        );
        assert_eq!(record.seq, 0);
        fs::remove_file(&path).unwrap();
        drop(lock);
        let page = spool.query(0, 8, None, None);
        assert_eq!(page.next_cursor, 1);
        assert_eq!(page.events[0].message, "live");
        assert!(!spool.history_pending());
        assert!(!path.exists());
    }

    #[test]
    fn oversized_history_is_rejected_without_repairing_or_truncating() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("events.jsonl");
        File::create(&path)
            .unwrap()
            .set_len(MAX_SPOOL_FILE_BYTES + 1)
            .unwrap();
        assert_eq!(
            read_spool_file(&path).unwrap_err().kind(),
            io::ErrorKind::FileTooLarge
        );
        assert!(
            matches!(EventSpool::with_file(&path,8),Err(e) if e.kind()==io::ErrorKind::FileTooLarge)
        );
        assert_eq!(path.metadata().unwrap().len(), MAX_SPOOL_FILE_BYTES + 1);
    }

    #[cfg(feature = "replay")]
    #[test]
    fn control_clones_do_not_lose_events_to_local_readers_or_writers() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("events.jsonl");
        let spool = EventSpool::for_control(&path, 128).unwrap();
        let start = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                let clone = spool.clone();
                let start = &start;
                scope.spawn(move || {
                    start.wait();
                    for _ in 0..24 {
                        let record = clone.push(
                            EventChannel::Runtime,
                            EventLevel::Info,
                            &EventStamp::default(),
                            None,
                            "message",
                            None,
                        );
                        assert_ne!(record.seq, 0);
                        assert!(clone.query(0, 128, None, None).next_cursor >= record.seq);
                    }
                });
            }
        });
        assert!(spool.take_uncommitted().is_empty());
        let page = spool.query(0, 128, None, None);
        assert_eq!(page.events.len(), 96);
        assert_eq!(page.next_cursor, 96);
        assert_eq!(read_spool_file(&path).unwrap(), page.events);
    }

    #[test]
    fn concurrent_writers_commit_unique_cursors_and_bounded_history() {
        let root = tempfile::tempdir().unwrap();
        let spool = EventSpool::with_file(root.path().join("events.jsonl"), 16).unwrap();
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..16 {
                        let record = spool.push(
                            EventChannel::Runtime,
                            EventLevel::Info,
                            &EventStamp::default(),
                            None,
                            "message",
                            None,
                        );
                        assert_ne!(record.seq, 0);
                    }
                });
            }
        });
        let page = spool.query(0, 256, None, None);
        assert_eq!(
            page.events
                .iter()
                .map(|event| event.seq)
                .collect::<Vec<_>>(),
            (49..=64).collect::<Vec<_>>()
        );
        assert_eq!(page.dropped_count, 48);
    }
}
