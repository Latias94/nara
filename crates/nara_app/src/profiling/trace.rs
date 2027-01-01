use std::{
    collections::VecDeque,
    io::{self, Write as IoWrite},
    mem::size_of_val,
    sync::{Arc, Mutex, MutexGuard},
};

use bevy_platform::time::Instant;
#[cfg(not(feature = "telemetry"))]
use std::fmt::Write;

use super::GpuTraceSpan;

#[cfg(not(target_family = "wasm"))]
mod publication;
#[cfg(feature = "profiling")]
mod subscriber;

/// An argument in a span or a sample in a counter event.
#[derive(Debug, Clone, Copy)]
pub enum TraceValue<'a> {
    Null,
    Text(&'a str),
    Bool(bool),
    Signed(i64),
    Unsigned(u64),
    Number(f64),
}

/// Thread-safe recorder with one shared clock and a ring of recent trace events.
/// CPU events use stable per-thread track IDs and GPU events use the reserved track zero.
#[derive(Clone)]
pub struct ChromeTraceRecorder(Arc<Recorder>);

struct Recorder {
    origin: Instant,
    max_events: usize,
    max_export_bytes: usize,
    max_resident_bytes: usize,
    events: Mutex<EventRing>,
    #[cfg(feature = "profiling")]
    spans: Mutex<subscriber::SpanState>,
}

#[cfg(not(feature = "telemetry"))]
type Record = str;
#[cfg(feature = "telemetry")]
type Record = nara_telemetry::TraceEvent;

#[derive(Clone)]
struct RecordedEvent {
    record: Arc<Record>,
    bytes: usize,
}

impl RecordedEvent {
    fn new(record: Arc<Record>) -> Self {
        // Charge Arc counters, payload and owned heap capacities. The ring owns the slots.
        let bytes = 2 * size_of::<usize>() + size_of_val(&*record);
        #[cfg(feature = "telemetry")]
        let bytes = bytes
            + record.name.capacity()
            + record.cat.capacity()
            + record.args.capacity() * size_of::<(String, nara_telemetry::Argument)>()
            + record
                .args
                .iter()
                .map(|(key, value)| {
                    key.capacity()
                        + match value {
                            nara_telemetry::Argument::Text(text) => text.capacity(),
                            _ => 0,
                        }
                })
                .sum::<usize>();
        Self { record, bytes }
    }
}

#[derive(Default, Clone)]
struct EventRing {
    events: VecDeque<RecordedEvent>,
    resident_bytes: usize,
    dropped: u64,
}

impl Default for ChromeTraceRecorder {
    fn default() -> Self {
        Self::new(100_000)
    }
}

impl ChromeTraceRecorder {
    /// Keeps the latest `max_events` completed records. A capacity of zero discards every record.
    pub fn new(max_events: usize) -> Self {
        Self::with_limits(max_events, 64 * 1024 * 1024)
    }

    /// Limits completed records and the complete serialized document (including JSON framing).
    pub fn with_limits(max_events: usize, max_export_bytes: usize) -> Self {
        Self::with_budgets(max_events, max_export_bytes, 64 * 1024 * 1024)
    }

    /// Sets independent limits for record count, serialized output and resident event storage.
    /// The resident budget defaults to 64 MiB. An oversized event is dropped without eviction.
    pub fn with_budgets(
        max_events: usize,
        max_export_bytes: usize,
        max_resident_bytes: usize,
    ) -> Self {
        Self(Arc::new(Recorder {
            max_export_bytes,
            max_resident_bytes,
            origin: Instant::now(),
            max_events,
            events: Mutex::default(),
            #[cfg(feature = "profiling")]
            spans: Mutex::default(),
        }))
    }

    /// Current timestamp on this recorder's CPU timeline.
    pub fn now_us(&self) -> u64 {
        self.timestamp_us(Instant::now())
    }

    /// Projects a monotonic CPU instant to this recorder's timeline. Earlier instants clamp to zero.
    pub fn timestamp_us(&self, instant: Instant) -> u64 {
        instant
            .saturating_duration_since(self.0.origin)
            .as_micros()
            .min(u128::from(u64::MAX)) as u64
    }

    pub fn record_cpu_span(
        &self,
        name: &str,
        category: &str,
        start_us: u64,
        duration_us: u64,
        args: &[(&str, TraceValue<'_>)],
    ) {
        self.record(TraceEvent {
            name,
            category,
            start_us,
            duration_us: Some(duration_us),
            gpu: false,
            args,
        });
    }

    pub fn record_gpu_span(&self, span: GpuTraceSpan) {
        self.record(TraceEvent {
            name: &span.label,
            category: "gpu",
            start_us: span.start_us,
            duration_us: Some(span.duration_us),
            gpu: true,
            args: &[
                ("target", TraceValue::Text(&span.target)),
                ("frame_index", TraceValue::Unsigned(span.frame_index)),
                ("scope_index", TraceValue::Unsigned(span.scope_index.into())),
                (
                    "parent",
                    span.parent
                        .map_or(TraceValue::Null, |index| TraceValue::Unsigned(index.into())),
                ),
                ("depth", TraceValue::Unsigned(span.depth.into())),
                ("cpu_start_us", TraceValue::Unsigned(span.cpu_start_us)),
                (
                    "cpu_duration_us",
                    TraceValue::Unsigned(span.cpu_duration_us),
                ),
            ],
        });
    }

    /// Records numeric series for `name`. Use a distinct argument name for each series.
    pub fn record_counter(
        &self,
        name: &str,
        category: &str,
        timestamp_us: u64,
        values: &[(&str, TraceValue<'_>)],
    ) {
        self.record(TraceEvent {
            name,
            category,
            start_us: timestamp_us,
            duration_us: None,
            gpu: false,
            args: values,
        });
    }

    pub fn dropped_events(&self) -> u64 {
        lock(&self.0.events).dropped
    }

    fn export(&self, write: impl FnOnce(&EventRing, usize) -> io::Result<()>) -> io::Result<()> {
        // Copy only Arc handles. Even opening the staging file happens after unlock.
        let snapshot = lock(&self.0.events).clone();
        write(&snapshot, self.0.max_export_bytes)
    }

    /// Returns `ErrorKind::FileTooLarge` if the serialized trace would exceed the export budget.
    pub fn to_chrome_trace_json(&self) -> io::Result<String> {
        let mut output = Vec::new();
        self.export(|snapshot, limit| snapshot.write_json(&mut output, limit))?;
        Ok(String::from_utf8(output).expect("trace is UTF-8"))
    }

    /// Publishes only complete, synced traces. The default export limit is 64 MiB.
    #[cfg(not(target_family = "wasm"))]
    pub fn write_chrome_trace_json(&self, path: impl AsRef<std::path::Path>) -> io::Result<()> {
        self.export(|snapshot, limit| {
            publication::publish(
                path.as_ref(),
                |file| snapshot.write_json(io::BufWriter::new(file), limit),
                std::fs::File::sync_all,
                |from, to| std::fs::rename(from, to),
            )
        })
    }
    fn record(&self, event: TraceEvent<'_>) {
        let cap = self.0.max_events;
        if cap == 0 {
            let mut ring = lock(&self.0.events);
            ring.dropped = ring.dropped.saturating_add(1);
            return;
        }
        let tid = if event.gpu { 0 } else { cpu_tid() };
        #[cfg(not(feature = "telemetry"))]
        let record = Arc::from(event.to_json(tid));
        #[cfg(feature = "telemetry")]
        let record = {
            use nara_telemetry::Argument as A;
            Arc::new(nara_telemetry::TraceEvent {
                name: event.name.to_owned(),
                cat: event.category.to_owned(),
                ph: if event.duration_us.is_some() {
                    'X'
                } else {
                    'C'
                },
                pid: 1,
                tid,
                ts: event.start_us,
                dur: event.duration_us,
                args: event
                    .args
                    .iter()
                    .map(|&(name, v)| {
                        (
                            name.to_owned(),
                            match v {
                                TraceValue::Null => A::Null,
                                TraceValue::Bool(x) => A::Bool(x),
                                TraceValue::Text(x) => A::Text(x.into()),
                                TraceValue::Number(x) => A::Number(x),
                                TraceValue::Unsigned(x) => A::Unsigned(x),
                                TraceValue::Signed(x) => A::Signed(x),
                            },
                        )
                    })
                    .collect(),
            })
        };
        let event = RecordedEvent::new(record);
        let slot = size_of::<RecordedEvent>();
        let Some(remaining) = self.0.max_resident_bytes.checked_sub(event.bytes + slot) else {
            let mut ring = lock(&self.0.events);
            ring.dropped = ring.dropped.saturating_add(1);
            return;
        };
        let mut evicted = Vec::new();
        let mut ring = lock(&self.0.events);
        let mut payload = ring.resident_bytes - ring.events.capacity() * slot;
        while ring.events.len() >= cap || payload + ring.events.len() * slot > remaining {
            let oldest = ring
                .events
                .pop_front()
                .expect("new event fits an empty ring");
            payload -= oldest.bytes;
            ring.dropped = ring.dropped.saturating_add(1);
            evicted.push(oldest);
        }
        payload += event.bytes;
        let max_slots = (self.0.max_resident_bytes - payload) / slot;
        let capacity = ring.events.capacity();
        if capacity > max_slots || ring.events.len() == capacity {
            // Construct an exact backing allocation. Never let push_back choose
            // a minimum allocation or round up a non-power-of-two budget.
            let target = if capacity > max_slots {
                ring.events.len() + 1
            } else {
                capacity.saturating_mul(2).max(4).min(max_slots).min(cap)
            };
            let mut resized = VecDeque::from(Vec::with_capacity(target));
            resized.append(&mut ring.events);
            ring.events = resized;
        }
        debug_assert!(ring.events.len() < ring.events.capacity());
        ring.events.push_back(event);
        ring.resident_bytes = payload + ring.events.capacity() * slot;
        drop(ring);
        drop(evicted);
    }
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn export_releases_ring_before_writing_and_flushing() {
    struct Writer(ChromeTraceRecorder, bool);
    impl std::io::Write for Writer {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            assert!(self.0.0.events.try_lock().is_ok());
            if !std::mem::replace(&mut self.1, true) {
                let recorder = self.0.clone();
                let (sent, received) = std::sync::mpsc::channel();
                let concurrent = std::thread::spawn(move || {
                    recorder.record_counter("during", "test", 2, &[]);
                    sent.send(()).unwrap();
                });
                received
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap();
                concurrent.join().unwrap();
            }
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            assert!(self.0.0.events.try_lock().is_ok());
            Ok(())
        }
    }
    let recorder = ChromeTraceRecorder::new(1);
    recorder.record_counter("before", "test", 1, &[]);
    recorder
        .export(|snapshot, limit| snapshot.write_json(Writer(recorder.clone(), false), limit))
        .unwrap();
    assert!(recorder.to_chrome_trace_json().unwrap().contains("during"));
}

struct TraceEvent<'a> {
    name: &'a str,
    category: &'a str,
    start_us: u64,
    duration_us: Option<u64>,
    gpu: bool,
    args: &'a [(&'a str, TraceValue<'a>)],
}

#[cfg(not(feature = "telemetry"))]
impl TraceEvent<'_> {
    fn to_json(&self, tid: u32) -> String {
        let mut output = String::from(r#"{"name":"#);
        write_string(&mut output, self.name);
        output.push_str(r#","cat":"#);
        write_string(&mut output, self.category);
        let phase = if self.duration_us.is_some() { 'X' } else { 'C' };
        let _ = write!(
            output,
            ",\"ph\":\"{phase}\",\"pid\":1,\"tid\":{tid},\"ts\":{}",
            self.start_us
        );
        if let Some(duration) = self.duration_us {
            let _ = write!(output, ",\"dur\":{duration}");
        }
        output.push_str(r#","args":{"#);
        for (index, &(key, value)) in self.args.iter().enumerate() {
            if index != 0 {
                output.push(',');
            }
            write_string(&mut output, key);
            output.push(':');
            match value {
                TraceValue::Null => output.push_str("null"),
                TraceValue::Text(value) => write_string(&mut output, value),
                TraceValue::Bool(value) => {
                    let _ = write!(output, "{value}");
                }
                TraceValue::Signed(value) => {
                    let _ = write!(output, "{value}");
                }
                TraceValue::Unsigned(value) => {
                    let _ = write!(output, "{value}");
                }
                TraceValue::Number(value) if value.is_finite() => {
                    let _ = write!(output, "{value}");
                }
                TraceValue::Number(_) => output.push_str("null"),
            }
        }
        output.push_str("}}");
        output
    }
}

#[cfg(not(feature = "telemetry"))]
fn write_string(output: &mut String, value: &str) {
    output.push('"');
    for character in value.chars() {
        match character {
            '"' => output.push_str("\\\""),
            '\\' => output.push_str("\\\\"),
            '\n' => output.push_str("\\n"),
            '\r' => output.push_str("\\r"),
            '\t' => output.push_str("\\t"),
            '\u{8}' => output.push_str("\\b"),
            '\u{c}' => output.push_str("\\f"),
            '\0'..='\u{1f}' => {
                let _ = write!(output, "\\u{:04x}", u32::from(character));
            }
            _ => output.push(character),
        }
    }
    output.push('"');
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn cpu_tid() -> u32 {
    use std::sync::atomic::{AtomicU32, Ordering};
    static NEXT: AtomicU32 = AtomicU32::new(1);
    thread_local! {
        static TID: u32 = NEXT.fetch_add(1, Ordering::Relaxed);
    }
    TID.with(|&tid| tid)
}

struct LimitedWriter<W> {
    inner: W,
    remaining: usize,
}

impl<W: IoWrite> IoWrite for LimitedWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.remaining {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                "trace export byte budget exceeded",
            ));
        }
        let written = self.inner.write(bytes)?;
        self.remaining -= written;
        Ok(written)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl EventRing {
    fn write_json(&self, inner: impl IoWrite, remaining: usize) -> io::Result<()> {
        let mut out = LimitedWriter { inner, remaining };
        let events = &self.events;
        #[cfg(feature = "telemetry")]
        {
            use nara_telemetry::TelemetrySink;
            let mut sink = nara_telemetry::ChromeTrace::new(&mut out)?;
            for event in events {
                sink.consume(&event.record)?;
            }
            sink.finish()
        }
        #[cfg(not(feature = "telemetry"))]
        {
            out.write_all(br#"{"traceEvents":["#)?;
            for (i, event) in events.iter().enumerate() {
                if i != 0 {
                    out.write_all(b",")?;
                }
                out.write_all(event.record.as_bytes())?;
            }
            out.write_all(br#"],"displayTimeUnit":"ms"}"#)?;
            out.flush()
        }
    }
}

#[test]
fn resident_trace_bytes_bound_large_arguments_before_event_capacity() {
    let recorder = ChromeTraceRecorder::default();
    let text = "x".repeat(64 * 1024);
    for i in 0..1025 {
        recorder.record_counter("large", "test", i, &[("text", TraceValue::Text(&text))]);
    }
    assert!(recorder.dropped_events() > 0);
}

#[test]
fn resident_budget_evicts_multiple_records_and_rejects_oversized_events() {
    let recorder = ChromeTraceRecorder::with_budgets(100, usize::MAX, 4096);
    for i in 0..6 {
        recorder.record_counter(
            "old",
            "test",
            i,
            &[("arg", TraceValue::Text(&"a".repeat(256)))],
        );
    }
    assert_eq!(recorder.dropped_events(), 0);
    recorder.record_counter(
        "latest",
        "test",
        7,
        &[("arg", TraceValue::Text(&"b".repeat(3500)))],
    );
    let evicted = recorder.dropped_events();
    assert!(evicted > 1);
    assert!(lock(&recorder.0.events).resident_bytes <= 4096);
    let retained = recorder.to_chrome_trace_json().unwrap();
    assert!(retained.contains("latest"));
    recorder.record_counter(
        "too large",
        "test",
        8,
        &[("arg", TraceValue::Text(&"c".repeat(4096)))],
    );
    assert_eq!(recorder.dropped_events(), evicted + 1);
    assert_eq!(recorder.to_chrome_trace_json().unwrap(), retained);
}

#[test]
fn resident_budget_includes_retained_ring_capacity() {
    const BUDGET: usize = 32 * 1024;
    let recorder = ChromeTraceRecorder::with_budgets(256, usize::MAX, BUDGET);
    for i in 0..128 {
        recorder.record_counter("x", "test", i, &[]);
    }
    let capacity = lock(&recorder.0.events).events.capacity();
    assert!(capacity >= 128);
    recorder.record_counter(
        "latest",
        "test",
        129,
        &[("arg", TraceValue::Text(&"x".repeat(BUDGET - 512)))],
    );
    let ring = lock(&recorder.0.events);
    assert!(ring.events.capacity() < capacity);
    assert!(ring.resident_bytes <= BUDGET);
    assert!(
        ring.resident_bytes >= (BUDGET - 512) + ring.events.capacity() * size_of::<RecordedEvent>()
    );
    drop(ring);
    assert!(recorder.to_chrome_trace_json().unwrap().contains("latest"));
}

#[test]
fn small_and_non_power_of_two_slot_budgets_charge_actual_capacity() {
    let probe = ChromeTraceRecorder::new(1);
    probe.record_counter("x", "test", 0, &[]);
    let bytes = lock(&probe.0.events).events[0].bytes;
    let slot = size_of::<RecordedEvent>();
    for slots in [1, 2, 3, 5, 7, 9] {
        let limit = slots * (bytes + slot);
        let recorder = ChromeTraceRecorder::with_budgets(32, usize::MAX, limit);
        for _ in 0..slots * 3 {
            recorder.record_counter("x", "test", 0, &[]);
            let ring = lock(&recorder.0.events);
            assert_eq!(
                ring.resident_bytes,
                ring.events.capacity() * slot + ring.events.len() * bytes
            );
            assert!(ring.resident_bytes <= limit);
        }
        let ring = lock(&recorder.0.events);
        assert_eq!(ring.events.len(), slots);
        assert_eq!(ring.events.capacity(), slots);
    }
}
