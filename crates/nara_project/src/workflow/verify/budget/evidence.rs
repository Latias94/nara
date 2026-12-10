use std::{
    io::{self, BufWriter, Write as _},
    path::{self, Path},
    time::Duration,
};

use serde::{Deserialize, Deserializer, Serialize, de::IgnoredAny};
use serde_json::{Map, Value};

use super::{BudgetError, BudgetReport};

const SCHEMA_VERSION: u32 = 1;
const BUDGET_CATEGORY: &str = "budget";
const SAMPLE_NAME: &str = "nara.runtime_budget";
const SUMMARY_NAME: &str = "nara.verify.budget";
const FRAME_CATEGORY: &str = "nara_app::profiling";

/// JSON wire form of a Wave 11A `RuntimeBudgetSnapshot`, extended with measured `vram_bytes`
/// (total VRAM) and `resident_asset_count` (live asset count). An absent or null metric means
/// that the producer did not measure it. Zero is a measurement. The probe should sample only
/// the steady-state window it intends to gate. Durations are in milliseconds.
///
/// Supply one snapshot, or `{"schema_version":1,"snapshots":[...]}` for multiple frames.
/// Versions may be omitted and default to 1. A Chrome Trace from `ChromeTraceRecorder` can
/// supply these same snapshots in the `args` of `C` events named `nara.runtime_budget` in
/// category `budget`. If every snapshot omits `cpu_frame_ms`, complete `frame` spans in
/// category `nara_app::profiling` supply the frame durations. Each enabled residency and
/// allocation check needs the corresponding measurements in every snapshot.
#[derive(Debug, Default, Clone, Copy, PartialEq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct BudgetSnapshot {
    pub schema_version: Option<u32>,
    pub frame_index: Option<u64>,
    pub cpu_frame_ms: Option<f64>,
    pub gpu_frame_ms: Option<f64>,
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

impl BudgetSnapshot {
    fn validate(&self) -> Result<(), String> {
        check_version(self.schema_version)?;
        for (name, value) in [
            ("cpu_frame_ms", self.cpu_frame_ms),
            ("gpu_frame_ms", self.gpu_frame_ms),
        ] {
            if value.is_some_and(|value| !value.is_finite() || value < 0.0) {
                return Err(format!("{name} must be finite and nonnegative"));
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
    #[serde(default, deserialize_with = "present")]
    snapshots: bool,
}

fn present<'de, D: Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    IgnoredAny::deserialize(deserializer).map(|_| true)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SnapshotSeries {
    schema_version: Option<u32>,
    snapshots: Vec<BudgetSnapshot>,
}

pub(super) struct BudgetEvidence {
    pub(super) snapshots: Vec<BudgetSnapshot>,
    trace: Option<ChromeTrace>,
}

impl BudgetEvidence {
    pub(super) fn parse(bytes: &[u8]) -> Result<Self, BudgetError> {
        let invalid = BudgetError::ReportInvalid;
        if bytes.iter().find(|byte| !byte.is_ascii_whitespace()) != Some(&b'{') {
            return Err(invalid("expected a JSON object".into()));
        }
        let keys: ReportKeys =
            serde_json::from_slice(bytes).map_err(|error| invalid(error.to_string()))?;
        if keys.trace {
            let trace: ChromeTrace = serde_json::from_slice(bytes)
                .map_err(|error| BudgetError::TraceInvalid(error.to_string()))?;
            let snapshots = trace.snapshots().map_err(BudgetError::TraceInvalid)?;
            return Ok(Self {
                snapshots,
                trace: Some(trace),
            });
        }
        let snapshots = if keys.snapshots {
            let series: SnapshotSeries =
                serde_json::from_slice(bytes).map_err(|error| invalid(error.to_string()))?;
            check_version(series.schema_version).map_err(invalid)?;
            series.snapshots
        } else {
            vec![serde_json::from_slice(bytes).map_err(|error| invalid(error.to_string()))?]
        };
        for (index, snapshot) in snapshots.iter().enumerate() {
            snapshot
                .validate()
                .map_err(|error| invalid(format!("snapshot {index}: {error}")))?;
        }
        Ok(Self {
            snapshots,
            trace: None,
        })
    }

    pub(super) fn frame_times(&self) -> Vec<f64> {
        if self
            .snapshots
            .iter()
            .any(|sample| sample.cpu_frame_ms.is_some())
        {
            return self
                .snapshots
                .iter()
                .map(|sample| sample.cpu_frame_ms)
                .collect::<Option<Vec<_>>>()
                .unwrap_or_default();
        }
        self.trace
            .iter()
            .flat_map(|trace| &trace.events)
            .filter(|event| event.name == "frame" && event.cat == FRAME_CATEGORY)
            .filter_map(|event| event.dur.map(|duration| duration as f64 / 1_000.0))
            .collect()
    }

    pub(super) fn peak(&self, measured: impl Fn(&BudgetSnapshot) -> Option<u64>) -> Option<u64> {
        self.snapshots
            .iter()
            .map(measured)
            .try_fold(0, |maximum, sample| Some(maximum.max(sample?)))
            .filter(|_| !self.snapshots.is_empty())
    }

    pub(super) fn write_trace(self, path: &Path, report: &BudgetReport) -> io::Result<()> {
        let mut trace = match self.trace {
            Some(trace) => trace,
            None => ChromeTrace::from_snapshots(&self.snapshots)?,
        };
        trace.append_summary(report).map_err(io::Error::other)?;

        let path = path::absolute(path)?;
        let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        let mut writer = BufWriter::new(file.as_file_mut());
        serde_json::to_writer(&mut writer, &trace).map_err(io::Error::other)?;
        writer.flush()?;
        drop(writer);
        file.persist(path).map_err(|error| error.error)?;
        Ok(())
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

#[derive(Deserialize, Serialize)]
struct ChromeTrace {
    #[serde(rename = "traceEvents")]
    events: Vec<TraceEvent>,
    #[serde(flatten)]
    metadata: Map<String, Value>,
}

#[derive(Deserialize, Serialize)]
struct TraceEvent {
    name: String,
    cat: String,
    ph: Phase,
    ts: u64,
    pid: u32,
    tid: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    dur: Option<u64>,
    args: Map<String, Value>,
    #[serde(flatten)]
    metadata: Map<String, Value>,
}

#[derive(PartialEq, Eq, Deserialize, Serialize)]
enum Phase {
    X,
    C,
}

impl TraceEvent {
    fn counter(name: &str, ts: u64, args: Map<String, Value>) -> Self {
        Self {
            name: name.into(),
            cat: BUDGET_CATEGORY.into(),
            ph: Phase::C,
            ts,
            pid: 1,
            tid: 1,
            dur: None,
            args,
            metadata: Map::new(),
        }
    }
}

impl ChromeTrace {
    fn snapshots(&self) -> Result<Vec<BudgetSnapshot>, String> {
        let mut snapshots = Vec::new();
        for (index, event) in self.events.iter().enumerate() {
            if (event.ph == Phase::X) != event.dur.is_some() {
                return Err(format!("event {index}: only phase X requires a duration"));
            }
            if event.ts.checked_add(event.dur.unwrap_or(0)).is_none() {
                return Err(format!(
                    "event {index}: timestamp plus duration exceeds u64"
                ));
            }
            if event.ph == Phase::C && event.cat == BUDGET_CATEGORY && event.name == SAMPLE_NAME {
                let snapshot: BudgetSnapshot =
                    serde_json::from_value(Value::Object(event.args.clone()))
                        .map_err(|error| format!("event {index}: {error}"))?;
                snapshot
                    .validate()
                    .map_err(|error| format!("event {index}: {error}"))?;
                snapshots.push(snapshot);
            }
        }
        Ok(snapshots)
    }

    fn from_snapshots(snapshots: &[BudgetSnapshot]) -> io::Result<Self> {
        let invalid_clock = || {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "frame data exceeds the trace clock range",
            )
        };
        let mut events = Vec::with_capacity(snapshots.len() + 1);
        let mut timestamp = 0_u64;
        for (index, snapshot) in snapshots.iter().enumerate() {
            // Standalone samples lack absolute timestamps. Lay out measured frames in order.
            if let Some(ms) = snapshot.cpu_frame_ms {
                let duration =
                    Duration::try_from_secs_f64(ms / 1_000.0).map_err(|_| invalid_clock())?;
                let micros = u64::try_from(duration.as_micros()).map_err(|_| invalid_clock())?;
                events.push(TraceEvent {
                    name: "frame".into(),
                    cat: FRAME_CATEGORY.into(),
                    ph: Phase::X,
                    ts: timestamp,
                    dur: Some(micros),
                    pid: 1,
                    tid: 1,
                    args: Map::from_iter([(
                        "frame".into(),
                        Value::from(snapshot.frame_index.unwrap_or(index as u64)),
                    )]),
                    metadata: Map::new(),
                });
                timestamp = timestamp.checked_add(micros).ok_or_else(invalid_clock)?;
            }
            let mut args: Map<String, Value> =
                serde_json::from_value(serde_json::to_value(snapshot)?)?;
            args.retain(|_, value| value.is_number());
            events.push(TraceEvent::counter(SAMPLE_NAME, timestamp, args));
            timestamp = timestamp.checked_add(1).ok_or_else(invalid_clock)?;
        }
        Ok(Self {
            events,
            metadata: Map::from_iter([("displayTimeUnit".into(), Value::from("ms"))]),
        })
    }

    fn append_summary(&mut self, report: &BudgetReport) -> serde_json::Result<()> {
        let timestamp = self
            .events
            .iter()
            .map(|event| event.ts + event.dur.unwrap_or(0))
            .max()
            .unwrap_or_default();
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
        for check in &report.checks {
            args.insert(
                format!("{}_limit", check.metric),
                serde_json::to_value(check.limit)?,
            );
            if let Some(observed) = check.observed {
                args.insert(check.metric.into(), serde_json::to_value(observed)?);
            }
        }
        self.events
            .push(TraceEvent::counter(SUMMARY_NAME, timestamp, args));
        Ok(())
    }
}
