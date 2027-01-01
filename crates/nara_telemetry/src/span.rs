use std::{
    cell::RefCell,
    marker::PhantomData,
    rc::Rc,
    sync::{
        Mutex, RwLock,
        atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::*},
    },
};
const CHUNK: usize = 128;
const SLAB_COUNT: usize = 3;
const CAPACITY: usize = 65_536;
static NEXT: AtomicU64 = AtomicU64::new(1);
static NEXT_THREAD: AtomicU32 = AtomicU32::new(1);
fn next_thread_id() -> u32 {
    loop {
        let id = NEXT_THREAD.fetch_add(1, Relaxed);
        if id != 0 {
            return id;
        }
    }
}
#[derive(Clone, Copy, Default)]
struct Chunk {
    recorder: u64,
    generation: u64,
    next: usize,
    end: usize,
}
thread_local! {
    static WRITERS: RefCell<[Chunk; 4]> = Default::default();
    static THREAD: u32 = next_thread_id();
    static PARENTS: RefCell<Vec<(u64, u32)>> = const { RefCell::new(Vec::new()) };
}
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "snake_case")
)]
#[derive(Debug, Clone, PartialEq, Eq, Copy, Default)]
#[repr(C)]
pub struct SpanRecord {
    pub start_ns: u64,
    pub duration_ns: u64,
    pub frame_sequence: u64,
    pub span_id: u32,
    pub parent_id: u32,
    pub name_id: u32,
    pub context_id: u32,
    pub thread_id: u32,
    pub flags: u32,
}
const _: () = assert!(size_of::<SpanRecord>() <= 48);
// One producer per chunk. A slot is published only on guard drop. Atomic words
// allow a scan to overlap publication without taking a lock per slot.
#[derive(Default, Debug)]
struct Slot {
    words: [AtomicU64; 6],
    ready: AtomicBool,
}
#[derive(Debug)]
struct Slab {
    // Separate counters distinguish an idle slab from one that gained and
    // finished another writer while its published records were being read.
    started: AtomicUsize,
    finished: AtomicUsize,
    slots: Box<[Slot]>,
    generation: AtomicU64,
    next: AtomicUsize,
}
impl Default for Slab {
    fn default() -> Self {
        Self {
            slots: std::iter::repeat_with(Slot::default)
                .take(CAPACITY)
                .collect(),
            generation: AtomicU64::new(NEXT.fetch_add(1, Relaxed)),
            next: AtomicUsize::new(0),
            started: AtomicUsize::new(0),
            finished: AtomicUsize::new(0),
        }
    }
}
impl Slab {
    fn reserve(&self, recorder: u64, generation: u64) -> Option<usize> {
        WRITERS.with_borrow_mut(|entries| {
            let index = entries
                .iter()
                .position(|c| c.recorder == recorder)
                .unwrap_or(entries.len() - 1);
            entries[..=index].rotate_right(1);
            let chunk = &mut entries[0];
            if chunk.generation != generation || chunk.next == chunk.end {
                let i = self
                    .next
                    .try_update(Relaxed, Relaxed, |i| {
                        (i < CAPACITY).then_some(i.saturating_add(CHUNK).min(CAPACITY))
                    })
                    .ok()?;
                *chunk = Chunk {
                    recorder,
                    generation,
                    next: i,
                    end: i.saturating_add(CHUNK).min(CAPACITY),
                };
            }
            let i = chunk.next;
            chunk.next += 1;
            Some(i)
        })
    }
    fn collect(&self, end: usize, consume: &mut impl FnMut(SpanRecord)) {
        for slot in &self.slots[..end] {
            if !slot.ready.swap(false, Acquire) {
                continue;
            }
            let [start_ns, duration_ns, frame_sequence, ids, names, tags] =
                slot.words.each_ref().map(|v| v.load(Relaxed));
            consume(SpanRecord {
                start_ns,
                duration_ns,
                frame_sequence,
                span_id: ids as u32,
                parent_id: (ids >> 32) as u32,
                name_id: names as u32,
                context_id: (names >> 32) as u32,
                thread_id: tags as u32,
                flags: (tags >> 32) as u32,
            });
        }
    }
}
#[derive(Debug)]
pub struct SpanRecorder {
    slabs: [Slab; SLAB_COUNT],
    active: RwLock<usize>,
    draining: Mutex<()>,
    id: u64,
    dropped: AtomicU64,
}
impl Default for SpanRecorder {
    fn default() -> Self {
        Self {
            id: NEXT.fetch_add(1, Relaxed),
            slabs: Default::default(),
            active: RwLock::new(0),
            draining: Mutex::new(()),
            dropped: AtomicU64::new(0),
        }
    }
}
impl SpanRecorder {
    pub const fn slab_capacity(&self) -> usize {
        CAPACITY
    }
    pub fn pool_bytes(&self) -> usize {
        self.slabs
            .iter()
            .map(|s| size_of_val(&*s.slots))
            .sum::<usize>()
            + size_of::<Self>()
    }
    pub fn overflow_count(&self) -> u64 {
        self.dropped.load(Relaxed)
    }
    pub fn begin(&self, record: SpanRecord, clock: fn() -> u64) -> Option<SpanGuard<'_>> {
        Self::start(RecorderRef::Borrowed(self), record, clock)
    }
    pub fn begin_owned(
        self: std::sync::Arc<Self>,
        record: SpanRecord,
        clock: fn() -> u64,
    ) -> Option<SpanGuard<'static>> {
        Self::start(RecorderRef::Owned(self), record, clock)
    }
    fn start(
        pool: RecorderRef<'_>,
        mut record: SpanRecord,
        clock: fn() -> u64,
    ) -> Option<SpanGuard<'_>> {
        // Pin the selected slab before releasing the rotation lock. Neither the
        // clock nor the rest of the guard lifetime needs to hold that lock.
        let active = pool.active.read().unwrap();
        let index = *active;
        let slab = &pool.slabs[index];
        let generation = slab.generation.load(Relaxed);
        let Some(i) = slab.reserve(pool.id, generation) else {
            pool.dropped.fetch_add(1, Relaxed);
            return None;
        };
        slab.started.fetch_add(1, Relaxed);
        drop(active);
        let pin = WriterPin { pool, index };
        record.thread_id = THREAD.with(|t| *t);
        record.span_id = i as u32 + 1;
        record.start_ns = clock();
        PARENTS.with_borrow_mut(|stack| {
            if let Some(&(_, parent)) = stack.iter().rev().find(|&&(id, _)| id == generation) {
                record.parent_id = parent;
            }
            stack.push((generation, record.span_id));
        });
        Some(SpanGuard {
            pin,
            generation,
            clock,
            record,
            _thread: PhantomData,
        })
    }
    /// Emit completed spans once. A guard that finishes during a drain may be
    /// observed on the next call. Overlapping drains coalesce into one pass.
    pub fn drain(&self, mut consume: impl FnMut(SpanRecord)) {
        let _drain = match self.draining.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::WouldBlock) => return,
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        };
        // Snapshot reservations under the same lock that pins writers. Prefer
        // an empty slab for new work while prior slabs are being consumed.
        let snapshots = {
            let mut active = self.active.write().unwrap();
            let snapshots = self.slabs.each_ref().map(|slab| {
                let end = slab.next.load(Relaxed);
                let started = slab.started.load(Relaxed);
                let idle = started == slab.finished.load(Acquire);
                (end, idle.then_some(started))
            });
            if let Some(empty) = (1..SLAB_COUNT)
                .map(|offset| (*active + offset) % SLAB_COUNT)
                .find(|&i| snapshots[i].0 == 0)
            {
                *active = empty;
            }
            snapshots
        };
        for (slab, (end, _)) in self.slabs.iter().zip(snapshots) {
            slab.collect(end, &mut consume);
        }
        // A pinned slab may span many frames. Reclaim every idle neighbor and
        // immediately rotate away from a non-empty active slab if an empty slab
        // became available. Never call user code under this lock.
        let mut active = self.active.write().unwrap();
        for (slab, (end, idle_at)) in self.slabs.iter().zip(snapshots) {
            if end != 0 && idle_at == Some(slab.started.load(Relaxed)) {
                slab.generation.store(NEXT.fetch_add(1, Relaxed), Release);
                slab.next.store(0, Relaxed);
                slab.started.store(0, Relaxed);
                slab.finished.store(0, Relaxed);
            }
        }
        if self.slabs[*active].next.load(Relaxed) != 0
            && let Some(empty) = (1..SLAB_COUNT)
                .map(|offset| (*active + offset) % SLAB_COUNT)
                .find(|&i| self.slabs[i].next.load(Relaxed) == 0)
        {
            *active = empty;
        }
    }
}
struct WriterPin<'a> {
    pool: RecorderRef<'a>,
    index: usize,
}
impl Drop for WriterPin<'_> {
    fn drop(&mut self) {
        self.pool.slabs[self.index].finished.fetch_add(1, Release);
    }
}
enum RecorderRef<'a> {
    Borrowed(&'a SpanRecorder),
    Owned(std::sync::Arc<SpanRecorder>),
}
impl std::ops::Deref for RecorderRef<'_> {
    type Target = SpanRecorder;
    fn deref(&self) -> &SpanRecorder {
        match self {
            Self::Borrowed(r) => r,
            Self::Owned(r) => r,
        }
    }
}
#[must_use]
pub struct SpanGuard<'a> {
    pin: WriterPin<'a>,
    generation: u64,
    clock: fn() -> u64,
    record: SpanRecord,
    _thread: PhantomData<Rc<()>>,
}
impl SpanGuard<'_> {
    pub fn span_id(&self) -> u32 {
        self.record.span_id
    }
}
impl Drop for SpanGuard<'_> {
    fn drop(&mut self) {
        let r = self.record;
        let _ = PARENTS.try_with(|stack| {
            let mut stack = stack.borrow_mut();
            if let Some(i) = stack
                .iter()
                .rposition(|&entry| entry == (self.generation, r.span_id))
            {
                stack.remove(i);
            }
        });
        let elapsed = (self.clock)().saturating_sub(r.start_ns);
        let slot = &self.pin.pool.slabs[self.pin.index].slots[r.span_id as usize - 1];
        let pack = |a: u32, b: u32| u64::from(a) | (u64::from(b) << 32);
        for (word, v) in slot.words.iter().zip([
            r.start_ns,
            elapsed,
            r.frame_sequence,
            pack(r.span_id, r.parent_id),
            pack(r.name_id, r.context_id),
            pack(r.thread_id, r.flags),
        ]) {
            word.store(v, Relaxed);
        }
        slot.ready.store(true, Release);
    }
}
