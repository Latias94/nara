use std::{
    borrow::Cow,
    fmt,
    io::{self, BufWriter, Write},
    marker::PhantomData,
    time::Duration,
};

use serde::{
    Deserialize, Deserializer, Serialize,
    de::{IgnoredAny, MapAccess, Visitor, value::MapAccessDeserializer},
};
use serde_json::{Map, Value};

use super::{
    AssetId, BudgetError, BudgetProvenance, BudgetReport, CaptureAdapter, Diagnostic, FailureKind,
    MAX_REPORT_BYTES, diagnostics_ok,
};

const SCHEMA_VERSION: u32 = 1;
const TRACE_CAPTURE_VERSION: u32 = 1;
const TRACE_CAPTURE_KEY: &str = "naraBudgetCapture";
const BUDGET_CATEGORY: &str = "budget";
const SAMPLE_NAME: &str = "nara.runtime_budget";
const SUMMARY_NAME: &str = "nara.verify.budget";
const FRAME_CATEGORY: &str = "nara_app::profiling";
const MAX_SNAPSHOTS: usize = 100_000;
const MAX_TRACE_EVENTS: usize = 2 * MAX_SNAPSHOTS + 1;

/// JSON wire form of a Wave 11A `RuntimeBudgetSnapshot`, extended with measured `vram_bytes`
/// (VRAM reserved by the allocator) and `resident_asset_count` (live asset count). An absent or null metric means
/// that the producer did not measure it. Zero is a measurement. The probe should sample only
/// the steady-state window it intends to gate. Durations are in milliseconds.
///
/// Supply one snapshot, or `{"schema_version":1,"snapshots":[...]}` for multiple frames.
/// Versions may be omitted and default to 1. A Chrome Trace from `ChromeTraceRecorder` can
/// supply these same snapshots in the `args` of `C` events named `nara.runtime_budget` in
/// category `budget`. Exported traces carry capture provenance and diagnostics in the versioned
/// `naraBudgetCapture` object. If every snapshot omits `cpu_frame_ms`, complete `frame` spans in
/// category `nara_app::profiling` supply the frame durations. Each enabled residency and
/// allocation check needs the corresponding measurements in every snapshot.
#[derive(Debug, Default, Clone, Copy, PartialEq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct BudgetSnapshot {
    pub schema_version: Option<u32>,
    pub frame_index: Option<u64>,
    pub cpu_frame_ms: Option<f64>,
    pub gpu_frame_ms: Option<f64>,
    pub fixed_sim_ms: Option<f64>,
    pub present_wait_ms: Option<f64>,
    pub entity_count: Option<u64>,
    pub archetype_count: Option<u64>,
    pub gpu_created_buffers: Option<u64>,
    pub gpu_created_textures: Option<u64>,
    pub gpu_idle_texture_bytes: Option<u64>,
    pub gpu_active_textures: Option<u64>,
    pub resident_asset_bytes: Option<u64>,
    pub vram_bytes: Option<u64>,
    pub resident_asset_count: Option<u64>,
}

/// The health payload travels alongside the original numeric snapshot in reports and traces.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RuntimeSample {
    #[serde(flatten)]
    metrics: BudgetSnapshot,
    #[serde(skip_serializing_if = "Option::is_none")]
    health: Option<nara_telemetry::EngineHealthSnapshot>,
}

impl RuntimeSample {
    fn validate(&self) -> Result<(), String> {
        self.metrics.validate()?;
        if let Some(h) = &self.health {
            h.validate()?;
        }
        Ok(())
    }
}

impl BudgetSnapshot {
    fn validate(&self) -> Result<(), String> {
        check_version(self.schema_version)?;
        for (name, value) in [
            ("cpu_frame_ms", self.cpu_frame_ms),
            ("gpu_frame_ms", self.gpu_frame_ms),
            ("fixed_sim_ms", self.fixed_sim_ms),
            ("present_wait_ms", self.present_wait_ms),
        ] {
            if value.is_some_and(|value| !(0.0..u64::MAX as f64).contains(&(value * 1e6))) {
                return Err(format!(
                    "{name} must fit a finite nonnegative u64 in nanoseconds"
                ));
            }
        }
        if let Some((buffers, textures)) = self.gpu_created_buffers.zip(self.gpu_created_textures)
            && buffers.checked_add(textures).is_none()
        {
            return Err("per-frame GPU allocation count exceeds u64".into());
        }
        Ok(())
    }
}

#[derive(Deserialize)]
struct ReportKeys {
    #[serde(default, rename = "traceEvents", deserialize_with = "present")]
    trace: bool,
    #[serde(default, rename = "naraBudgetCapture", deserialize_with = "present")]
    trace_capture: bool,
    #[serde(default, deserialize_with = "present")]
    snapshots: bool,
}

fn present<'de, D: Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    IgnoredAny::deserialize(deserializer).map(|_| true)
}

pub(super) struct JsonObject<T>(pub(super) T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for JsonObject<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ObjectVisitor<T>(PhantomData<T>);

        impl<'de, T: Deserialize<'de>> Visitor<'de> for ObjectVisitor<T> {
            type Value = JsonObject<T>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object")
            }

            fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
                T::deserialize(MapAccessDeserializer::new(map)).map(JsonObject)
            }
        }

        deserializer.deserialize_map(ObjectVisitor(PhantomData))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SnapshotSeries {
    schema_version: Option<u32>,
    ok: Option<bool>,
    exit_code: Option<u8>,
    #[serde(default)]
    suppressed_count: usize,
    failure_kind: Option<FailureKind>,
    #[serde(default)]
    diagnostics: Vec<Diagnostic>,
    #[serde(rename = "vram_bytes_source")]
    _vram_bytes_source: Option<String>,
    scene_id: Option<AssetId>,
    archive_blake3: Option<String>,
    adapter: Option<CaptureAdapter>,
    skipped_component_count: Option<usize>,
    skipped_dependency_count: Option<usize>,
    #[serde(rename = "snapshots")]
    _snapshots: IgnoredAny,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TraceCapture<P, D> {
    schema_version: u32,
    provenance: P,
    diagnostics: D,
}

pub(super) struct BudgetEvidence {
    pub(super) samples: Samples,
    pub(super) diagnostics: Vec<Diagnostic>,
    pub(super) capture: Option<BudgetProvenance>,
    capture_diagnostic_count: usize,
    bytes: Vec<u8>,
    format: EvidenceFormat,
}

enum EvidenceFormat {
    Snapshots(Option<usize>),
    Trace {
        end: usize,
        timestamp: u64,
        events: usize,
    },
}

#[derive(Default)]
pub(super) struct Samples {
    pub(super) count: usize,
    pub(super) frame_times_ns: Vec<u64>,
    pub(super) frames: Vec<nara_telemetry::FrameSample>,
    pub(super) health: Vec<nara_telemetry::EngineHealthSnapshot>,
    pub(super) health_count: usize,
}

impl Samples {
    fn push(&mut self, sample: RuntimeSample) -> io::Result<()> {
        if self.count == MAX_SNAPSHOTS {
            return Err(invalid(format!(
                "too many snapshots (limit {MAX_SNAPSHOTS})"
            )));
        }
        // Preserve gaps so a cumulative delta never spans an unobserved interval.
        self.health_count += usize::from(sample.health.is_some());
        if self.health_count > 0 {
            self.health.resize(self.count, Default::default());
            self.health.push(sample.health.unwrap_or_default());
        }
        let sample = sample.metrics;
        let allocs = sample
            .gpu_created_buffers
            .zip(sample.gpu_created_textures)
            .and_then(|(buffers, textures)| buffers.checked_add(textures));
        use nara_telemetry::{FrameKey, FrameSample, Measurement, VramLedgerSnapshot};
        let measured = |x: Option<u64>| x.map(Measurement::Measured).unwrap_or_default();
        let cpu = sample.cpu_frame_ms.map(|ms| (ms * 1e6).round() as u64);
        self.frames.push(FrameSample {
            key: FrameKey {
                sequence: self.count as u64 + 1,
                ..Default::default()
            },
            runtime_frame: sample.frame_index.unwrap_or_default(),
            cpu_work_ns: measured(cpu),
            fixed_sim_ns: measured(sample.fixed_sim_ms.map(|x| (x * 1e6).round() as u64)),
            present_wait_ns: measured(sample.present_wait_ms.map(|x| (x * 1e6).round() as u64)),
            gpu_ns: measured(sample.gpu_frame_ms.map(|x| (x * 1e6).round() as u64)),
            vram: VramLedgerSnapshot {
                allocator_reserved: measured(sample.vram_bytes),
                ..Default::default()
            },
            allocations: measured(allocs),
            entity_count: measured(sample.entity_count),
            resident_assets: measured(sample.resident_asset_count),
            ..Default::default()
        });
        self.count += 1;
        self.frame_times_ns.extend(cpu);
        Ok(())
    }
}

impl BudgetEvidence {
    pub(super) fn check_scene(&mut self, expected: AssetId) {
        let (code, message) = match self.capture.as_ref().and_then(|capture| capture.scene_id) {
            Some(actual) if actual == expected => return,
            Some(actual) => (
                "nara.verify.budget_scene_mismatch",
                format!("Runtime budget evidence is for scene {actual}, expected {expected}"),
            ),
            None => (
                "nara.verify.budget_scene_missing",
                format!("Runtime budget evidence must identify scene {expected} in scene_id"),
            ),
        };
        self.diagnostics
            .push(Diagnostic::error(code, "verify", message));
    }

    pub(super) fn parse(bytes: Vec<u8>) -> Result<Self, BudgetError> {
        let report_invalid = BudgetError::ReportInvalid;
        let JsonObject(keys) = serde_json::from_slice::<JsonObject<ReportKeys>>(&bytes)
            .map_err(|error| report_invalid(error.to_string()))?;
        let mut samples = Samples::default();
        let mut diagnostics = Vec::new();
        let mut capture = None;
        let format = if keys.trace {
            if keys.snapshots {
                return Err(report_invalid(
                    "expected either traceEvents or snapshots, not both".into(),
                ));
            }
            if keys.trace_capture {
                let metadata = read_trace_capture(&bytes).map_err(BudgetError::TraceInvalid)?;
                capture = metadata.provenance;
                diagnostics = metadata.diagnostics;
            }
            parse_trace(&bytes, &mut samples)
                .map_err(|error| BudgetError::TraceInvalid(error.to_string()))?
        } else {
            let start = if keys.snapshots {
                let JsonObject(series) =
                    serde_json::from_slice::<JsonObject<SnapshotSeries>>(&bytes)
                        .map_err(|error| report_invalid(error.to_string()))?;
                check_version(series.schema_version).map_err(report_invalid)?;
                let ok = diagnostics_ok(&series.diagnostics);
                if series.ok.unwrap_or(true) != ok
                    || series.failure_kind != (!ok).then_some(FailureKind::Domain)
                    || series
                        .exit_code
                        .is_some_and(|code| code != u8::from(!ok) || series.ok.is_none())
                    || series.suppressed_count != 0
                {
                    return Err(report_invalid("the probe reported a failed capture".into()));
                }
                if series.scene_id.is_some()
                    || series.archive_blake3.is_some()
                    || series.adapter.is_some()
                    || series.skipped_component_count.is_some()
                    || series.skipped_dependency_count.is_some()
                {
                    capture = Some(BudgetProvenance {
                        scene_id: series.scene_id,
                        archive_blake3: series.archive_blake3,
                        adapter: series.adapter,
                        skipped_component_count: series.skipped_component_count,
                        skipped_dependency_count: series.skipped_dependency_count,
                    });
                }
                diagnostics = series.diagnostics;
                Some(bytes.len() - field(&bytes, "snapshots").map_err(report_invalid)?.len())
            } else {
                None
            };
            for_snapshots(&bytes, start, |_, sample| samples.push(sample))
                .map_err(|error| report_invalid(error.to_string()))?;
            if samples.frame_times_ns.len() != samples.count {
                samples.frame_times_ns.clear();
            }
            EvidenceFormat::Snapshots(start)
        };
        Ok(Self {
            samples,
            capture_diagnostic_count: diagnostics.len(),
            diagnostics,
            capture,
            bytes,
            format,
        })
    }

    pub(super) fn write_trace(&self, file: impl Write, report: &BudgetReport) -> io::Result<()> {
        let mut writer = BoundedTrace {
            output: BufWriter::new(file),
            remaining: MAX_REPORT_BYTES,
        };
        let (timestamp, nonempty) = match self.format {
            EvidenceFormat::Trace {
                end,
                timestamp,
                events,
            } => {
                if events == MAX_TRACE_EVENTS {
                    return Err(invalid(format!(
                        "no room for the summary in the {MAX_TRACE_EVENTS} event trace limit"
                    )));
                }
                writer.write_all(&self.bytes[..end])?;
                (timestamp, events != 0)
            }
            EvidenceFormat::Snapshots(start) => {
                writer.write_all(br#"{"traceEvents":["#)?;
                let timestamp = write_snapshots(&mut writer, &self.bytes, start)?;
                (timestamp, self.samples.count != 0)
            }
        };
        if nonempty {
            writer.write_all(b",")?;
        }
        serde_json::to_writer(&mut writer, &summary(timestamp, report)?)?;
        match self.format {
            EvidenceFormat::Trace { end, .. } => writer.write_all(&self.bytes[end..])?,
            EvidenceFormat::Snapshots(_) => {
                writer.write_all(br#"],"displayTimeUnit":"ms""#)?;
                let diagnostics = &self.diagnostics[..self.capture_diagnostic_count];
                if report.capture.is_some() || !diagnostics.is_empty() {
                    write!(writer, ",\"{TRACE_CAPTURE_KEY}\":")?;
                    serde_json::to_writer(
                        &mut writer,
                        &TraceCapture {
                            schema_version: TRACE_CAPTURE_VERSION,
                            provenance: report.capture.as_ref(),
                            diagnostics,
                        },
                    )?;
                }
                writer.write_all(b"}")?;
            }
        }
        writer.flush()
    }
}

type DecodedTraceCapture = TraceCapture<Option<BudgetProvenance>, Vec<Diagnostic>>;

fn read_trace_capture(bytes: &[u8]) -> Result<DecodedTraceCapture, String> {
    let mut cursor = JsonCursor(field(bytes, TRACE_CAPTURE_KEY)?);
    let JsonObject(metadata): JsonObject<DecodedTraceCapture> = cursor.next()?;
    if metadata.schema_version != TRACE_CAPTURE_VERSION {
        return Err(format!(
            "unsupported trace capture schema version {}",
            metadata.schema_version
        ));
    }
    Ok(metadata)
}

struct BoundedTrace<W> {
    output: W,
    remaining: usize,
}

impl<W: Write> Write for BoundedTrace<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.remaining {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                format!("trace exceeds {MAX_REPORT_BYTES} bytes"),
            ));
        }
        let written = self.output.write(bytes)?;
        self.remaining -= written;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.output.flush()
    }
}

fn check_version(version: Option<u32>) -> Result<(), String> {
    if let Some(version) = version
        && version != SCHEMA_VERSION
    {
        return Err(format!("unsupported snapshot schema version {version}"));
    }
    Ok(())
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

#[derive(Deserialize, Serialize)]
struct TraceEvent<'a, Args> {
    #[serde(borrow)]
    name: Cow<'a, str>,
    #[serde(borrow)]
    cat: Cow<'a, str>,
    ph: Phase,
    ts: u64,
    pid: u32,
    tid: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    dur: Option<u64>,
    args: Args,
}

#[derive(PartialEq, Eq, Deserialize, Serialize)]
enum Phase {
    X,
    C,
}

impl TraceEvent<'static, Map<String, Value>> {
    fn counter(name: &'static str, ts: u64, args: Map<String, Value>) -> Self {
        Self {
            name: name.into(),
            cat: BUDGET_CATEGORY.into(),
            ph: Phase::C,
            ts,
            pid: 1,
            tid: 1,
            dur: None,
            args,
        }
    }
}

fn parse_trace(bytes: &[u8], samples: &mut Samples) -> io::Result<EvidenceFormat> {
    type Event<'a> = JsonObject<TraceEvent<'a, JsonObject<IgnoredAny>>>;
    std::str::from_utf8(bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let mut events = Entries::new(
        field(bytes, "traceEvents").map_err(invalid)?,
        MAX_TRACE_EVENTS,
    )
    .map_err(invalid)?;
    let mut timestamp = 0;
    let mut spans = Vec::new();
    while let Some((JsonObject(event), source)) = events.next::<Event<'_>>().map_err(invalid)? {
        let index = events.index - 1;
        let event_error = |message| invalid(format!("event {index}: {message}"));
        if (event.ph == Phase::X) != event.dur.is_some() {
            return Err(event_error("only phase X requires a duration".to_owned()));
        }
        timestamp = timestamp.max(
            event
                .ts
                .checked_add(event.dur.unwrap_or_default())
                .ok_or_else(|| event_error("timestamp plus duration exceeds u64".to_owned()))?,
        );
        if event.ph == Phase::C && event.cat == BUDGET_CATEGORY && event.name == SAMPLE_NAME {
            let mut args = JsonCursor(field(source, "args").map_err(event_error)?);
            let JsonObject(snapshot): JsonObject<RuntimeSample> =
                args.next().map_err(event_error)?;
            snapshot.validate().map_err(event_error)?;
            samples
                .push(snapshot)
                .map_err(|error| event_error(error.to_string()))?;
        } else if event.name == "frame"
            && event.cat == FRAME_CATEGORY
            && let Some(duration) = event.dur
        {
            let ns = duration
                .checked_mul(1000)
                .ok_or_else(|| event_error("frame duration exceeds u64 nanoseconds".into()))?;
            spans.push(ns);
        }
    }
    if samples.frame_times_ns.is_empty() {
        samples.frame_times_ns = spans;
    } else if samples.frame_times_ns.len() != samples.count {
        samples.frame_times_ns.clear();
    }
    Ok(EvidenceFormat::Trace {
        end: bytes.len() - events.cursor.0.len(),
        timestamp,
        events: events.index,
    })
}

fn for_snapshots(
    bytes: &[u8],
    start: Option<usize>,
    mut visit: impl FnMut(usize, RuntimeSample) -> io::Result<()>,
) -> io::Result<()> {
    let mut accept = |index, snapshot: RuntimeSample| {
        snapshot
            .validate()
            .map_err(|error| invalid(format!("snapshot {index}: {error}")))?;
        visit(index, snapshot)
    };
    if let Some(start) = start {
        let mut entries = Entries::new(&bytes[start..], MAX_SNAPSHOTS).map_err(invalid)?;
        while let Some((JsonObject(snapshot), _)) = entries
            .next::<JsonObject<RuntimeSample>>()
            .map_err(invalid)?
        {
            accept(entries.index - 1, snapshot)?;
        }
    } else {
        let JsonObject(snapshot) = serde_json::from_slice(bytes)?;
        accept(0, snapshot)?;
    }
    Ok(())
}

fn write_snapshots(writer: &mut impl Write, bytes: &[u8], start: Option<usize>) -> io::Result<u64> {
    let invalid_clock = || invalid("frame data exceeds the trace clock range");
    let mut timestamp = 0_u64;
    for_snapshots(bytes, start, |index, snapshot| {
        if index != 0 {
            writer.write_all(b",")?;
        }
        if let Some(ms) = snapshot.metrics.cpu_frame_ms {
            let duration =
                Duration::try_from_secs_f64(ms / 1_000.0).map_err(|_| invalid_clock())?;
            let micros = u64::try_from(duration.as_micros()).map_err(|_| invalid_clock())?;
            serde_json::to_writer(
                &mut *writer,
                &TraceEvent {
                    name: "frame".into(),
                    cat: FRAME_CATEGORY.into(),
                    ph: Phase::X,
                    ts: timestamp,
                    dur: Some(micros),
                    pid: 1,
                    tid: 1,
                    args: Map::from_iter([(
                        "frame".into(),
                        Value::from(snapshot.metrics.frame_index.unwrap_or(index as u64)),
                    )]),
                },
            )?;
            writer.write_all(b",")?;
            timestamp = timestamp.checked_add(micros).ok_or_else(invalid_clock)?;
        }
        let mut args: Map<String, Value> = serde_json::from_value(serde_json::to_value(snapshot)?)?;
        args.retain(|key, value| value.is_number() || key == "health");
        serde_json::to_writer(
            &mut *writer,
            &TraceEvent::counter(SAMPLE_NAME, timestamp, args),
        )?;
        timestamp = timestamp.checked_add(1).ok_or_else(invalid_clock)?;
        Ok(())
    })?;
    Ok(timestamp.saturating_sub(1))
}

fn summary(
    timestamp: u64,
    report: &BudgetReport,
) -> serde_json::Result<TraceEvent<'static, Map<String, Value>>> {
    let passed = report.checks.iter().filter(|check| check.ok).count();
    let mut args = Map::from_iter([
        ("schema_version".into(), Value::from(SCHEMA_VERSION)),
        ("ok".into(), Value::from(u8::from(report.ok))),
        ("snapshot_count".into(), Value::from(report.snapshot_count)),
        (
            "frame_sample_count".into(),
            Value::from(report.frame_sample_count),
        ),
        ("passed".into(), Value::from(passed)),
        ("failed".into(), Value::from(report.checks.len() - passed)),
    ]);
    if let Some(count) = report.health_sample_count {
        args.insert("health_sample_count".into(), Value::from(count));
    }
    for check in &report.checks {
        if let Some(count) = check.valid_samples {
            args.insert(
                format!("{}_valid_samples", check.metric),
                Value::from(count),
            );
            args.insert(
                format!("{}_ok", check.metric),
                Value::from(u8::from(check.ok)),
            );
        }
        args.insert(
            format!("{}_limit", check.metric),
            serde_json::to_value(check.limit)?,
        );
        if let Some(observed) = check.observed {
            args.insert(check.metric.into(), serde_json::to_value(observed)?);
        }
    }
    Ok(TraceEvent::counter(SUMMARY_NAME, timestamp, args))
}

struct JsonCursor<'a>(&'a [u8]);

impl<'a> JsonCursor<'a> {
    fn expect(&mut self, token: u8) -> Result<(), String> {
        self.0 = self.0.trim_ascii_start();
        self.0 = self
            .0
            .strip_prefix(&[token])
            .ok_or_else(|| format!("expected '{}'", char::from(token)))?;
        Ok(())
    }

    fn next<T: Deserialize<'a>>(&mut self) -> Result<T, String> {
        let mut values = serde_json::Deserializer::from_slice(self.0).into_iter::<T>();
        let value = values
            .next()
            .ok_or("expected a JSON value")?
            .map_err(|error| error.to_string())?;
        self.0 = &self.0[values.byte_offset()..];
        Ok(value)
    }
}

fn field<'a>(bytes: &'a [u8], name: &str) -> Result<&'a [u8], String> {
    let mut cursor = JsonCursor(bytes);
    cursor.expect(b'{')?;
    loop {
        let key: String = cursor.next()?;
        cursor.expect(b':')?;
        if key == name {
            return Ok(cursor.0.trim_ascii_start());
        }
        cursor.next::<IgnoredAny>()?;
        cursor.expect(b',')?;
    }
}

struct Entries<'a> {
    cursor: JsonCursor<'a>,
    index: usize,
    limit: usize,
}

impl<'a> Entries<'a> {
    fn new(bytes: &'a [u8], limit: usize) -> Result<Self, String> {
        let mut cursor = JsonCursor(bytes);
        cursor.expect(b'[')?;
        Ok(Self {
            cursor,
            index: 0,
            limit,
        })
    }

    fn next<T: Deserialize<'a>>(&mut self) -> Result<Option<(T, &'a [u8])>, String> {
        self.cursor.0 = self.cursor.0.trim_ascii_start();
        if self.cursor.0.first() == Some(&b']') {
            return Ok(None);
        }
        if self.index == self.limit {
            return Err(format!("too many entries (limit {})", self.limit));
        }
        if self.index != 0 {
            self.cursor.expect(b',')?;
        }
        let start = self.cursor.0.trim_ascii_start();
        let value = self
            .cursor
            .next()
            .map_err(|error| format!("entry {}: {error}", self.index))?;
        self.index += 1;
        Ok(Some((value, &start[..start.len() - self.cursor.0.len()])))
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path};

    use nara_manifest::BudgetLimits;
    use serde_json::json;

    use crate::workflow::verify::{BudgetOptions, VerifyOptions, VerifySuite, verify_project};

    use super::*;

    #[test]
    fn snapshots_round_trip_through_trace_and_strict_verify() {
        const SCENE: &str = "0193f300-657f-7000-8000-000000000101";
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let snapshots = root.join("snapshots.json");
        let trace = root.join("capture.trace.json");
        let verify = |source: &Path, strict, trace_out| {
            verify_project(
                root,
                &VerifyOptions {
                    suite: VerifySuite::Budget,
                    scene: Some(SCENE.into()),
                    budget: Some(BudgetOptions {
                        limits: BudgetLimits {
                            max_entities: Some(8),
                            max_frame_p95_ms: Some(5.0),
                            ..Default::default()
                        },
                        report_file: Some(source.to_path_buf()),
                        strict,
                        trace_out,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                || false,
                |_| {},
                |_| {},
            )
        };
        let adapter = json!({"name":"Fixture","backend":"vulkan","device_type":"integrated_gpu",
            "vendor_id":0,"device_id":0,"driver":"","driver_info":""});
        for skips in [0, 2] {
            let capture_warning = json!({"code":"nara.shot.fixture", "severity":"warning",
                "stage":"shot", "message":"Captured on the fixture adapter"});
            let source = json!({
                "schema_version":1, "ok":true, "scene_id":SCENE, "archive_blake3":"a".repeat(64),
                "adapter":adapter, "skipped_component_count":skips, "skipped_dependency_count":0,
                "diagnostics":[capture_warning],
                "snapshots":[{"entity_count":4,"cpu_frame_ms":1.25},
                    {"entity_count":5,"cpu_frame_ms":2.5}],
            });
            fs::write(&snapshots, serde_json::to_vec(&source).unwrap()).unwrap();
            let direct = verify(&snapshots, true, Some(trace.clone()));
            let captured: Value = serde_json::from_slice(&fs::read(&trace).unwrap()).unwrap();
            let metadata = &captured[TRACE_CAPTURE_KEY];
            assert_eq!(metadata["schema_version"], TRACE_CAPTURE_VERSION);
            assert_eq!(metadata["diagnostics"], source["diagnostics"]);
            for field in [
                "scene_id",
                "archive_blake3",
                "adapter",
                "skipped_component_count",
                "skipped_dependency_count",
            ] {
                assert_eq!(metadata["provenance"][field], source[field]);
            }

            let replayed = verify(&trace, true, None);
            assert_eq!(direct.ok, skips == 0, "{:?}", direct.diagnostics);
            assert_eq!(direct.diagnostics, replayed.diagnostics);
            assert_eq!(
                serde_json::to_value(direct.budget.unwrap()).unwrap(),
                serde_json::to_value(replayed.budget.unwrap()).unwrap()
            );
            let relaxed = verify(&trace, false, None);
            assert!(relaxed.ok, "{:?}", relaxed.diagnostics);
            assert_eq!(relaxed.diagnostics.len(), 1);
        }
    }

    #[test]
    fn trace_capture_requires_a_supported_metadata_version() {
        let bytes = br#"{"traceEvents":[],"naraBudgetCapture":{"schema_version":2,"provenance":null,"diagnostics":[]}}"#;
        assert!(matches!(BudgetEvidence::parse(bytes.to_vec()),
            Err(BudgetError::TraceInvalid(message)) if message.contains("unsupported trace capture schema version 2")));
    }
}
