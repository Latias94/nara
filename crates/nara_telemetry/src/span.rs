use std::{
    cell::Cell,
    marker::PhantomData,
    rc::Rc,
    sync::atomic::{AtomicU64, AtomicUsize, Ordering::*},
};
const CHUNK: usize = 128;
const CAPACITY: usize = 131072;
static NEXT: AtomicU64 = AtomicU64::new(1);
thread_local! {
 static WRITER:Cell<(u64,usize,usize)>=const{Cell::new((0,0,0))};
 static THREAD:u32=NEXT.fetch_add(1,Relaxed) as u32;
 static PARENT:Cell<(u64,u32)>=const{Cell::new((0,0))};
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
// keep the safe-Rust pool independent of OS locks and thread count.
#[derive(Default, Debug)]
struct Slot {
    words: [AtomicU64; 6],
    ready: AtomicU64,
}
#[derive(Debug)]
pub struct SpanRecorder {
    slots: Box<[Slot]>,
    generation: AtomicU64,
    next: AtomicUsize,
    dropped: AtomicU64,
}
impl Default for SpanRecorder {
    fn default() -> Self {
        Self {
            slots: std::iter::repeat_with(Slot::default)
                .take(CAPACITY)
                .collect(),
            generation: AtomicU64::new(NEXT.fetch_add(1, Relaxed)),
            next: AtomicUsize::new(0),
            dropped: AtomicU64::new(0),
        }
    }
}
impl SpanRecorder {
    pub fn pool_bytes(&self) -> usize {
        size_of_val(&*self.slots) + size_of::<Self>()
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
        let generation = pool.generation.load(Acquire);
        let i = WRITER.with(|w| {
            let (id, mut i, mut end) = w.get();
            if id != generation || i == end {
                i = pool.next.fetch_add(CHUNK, Relaxed);
                end = i + CHUNK;
            }
            w.set((generation, i + 1, end));
            i
        });
        if i >= pool.slots.len() {
            pool.dropped.fetch_add(1, Relaxed);
            return None;
        }
        record.thread_id = THREAD.with(|t| *t);
        record.span_id = i as u32 + 1;
        record.start_ns = clock();
        let previous = PARENT.with(|p| p.replace((generation, record.span_id)));
        if previous.0 == generation {
            record.parent_id = previous.1;
        }
        Some(SpanGuard {
            pool,
            generation,
            clock,
            record,
            previous,
            _thread: PhantomData,
        })
    }
    /// Called by the frame owner after joining all producers.
    pub fn drain(&self, mut consume: impl FnMut(SpanRecord)) {
        let id = self.generation.load(Relaxed);
        for slot in &self.slots[..self.next.load(Acquire).min(CAPACITY)] {
            if slot.ready.load(Acquire) != id {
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
        self.next.store(0, Relaxed);
        self.generation.store(NEXT.fetch_add(1, Relaxed), Release);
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
    pool: RecorderRef<'a>,
    generation: u64,
    clock: fn() -> u64,
    record: SpanRecord,
    previous: (u64, u32),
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
        PARENT.with(|p| p.set(self.previous));
        let elapsed = (self.clock)().saturating_sub(r.start_ns);
        if self.pool.generation.load(Acquire) != self.generation {
            return;
        }
        let slot = &self.pool.slots[r.span_id as usize - 1];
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
        slot.ready.store(self.generation, Release);
    }
}
