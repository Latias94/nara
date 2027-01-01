use super::project_causal;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PerfQuery {
    pub frame_sequence: Option<u64>,
    pub limit: Option<usize>,
    pub budget: Option<nara_telemetry::PerfBudgetSpec>,
    pub mode: Option<PerfMode>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PerfMode {
    Summary,
    Hitch,
    Frame,
    Cpu,
    Gpu,
    Budget,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PerfGpuScope {
    pub ticket: nara_telemetry::SubmissionTicket,
    pub index: u16,
    pub parent: Option<u16>,
    pub start_ns: u64,
    pub duration_ns: u64,
    pub exclusive_ns: Option<u64>,
    pub has_missing_children: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PerfGpuTree {
    pub ticket: nara_telemetry::SubmissionTicket,
    pub complete: bool,
    pub dropped_scopes: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PerfObservation {
    pub sample: nara_telemetry::FrameSample,
    pub report: nara_telemetry::PerfBudgetReport,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub spans: Vec<nara_telemetry::SpanRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gpu_scopes: Vec<PerfGpuScope>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gpu_trees: Vec<PerfGpuTree>,
}
impl PerfObservation {
    pub fn from_capture(c: &nara_telemetry::PerfCapture, q: &PerfQuery) -> Option<Self> {
        let sample = *c
            .frames
            .iter()
            .rev()
            .find(|f| q.frame_sequence.is_none_or(|n| n == f.key.sequence))?;
        let report = nara_telemetry::evaluate_budget(
            c,
            &q.budget
                .clone()
                .unwrap_or_else(nara_telemetry::PerfBudgetSpec::realtime),
        );
        Some(Self {
            sample,
            report,
            spans: vec![],
            gpu_scopes: vec![],
            gpu_trees: vec![],
        })
    }
}
pub use nara_telemetry::EngineHealthSnapshot;

/// Preserve only typed, label-free profiler and health evidence through both trust boundaries.
pub fn project_perf(value: &mut Value) {
    let perf = value
        .as_object_mut()
        .and_then(|o| o.remove("profiler"))
        .and_then(|v| serde_json::from_value::<PerfObservation>(v).ok());
    let health = value
        .as_object_mut()
        .and_then(|o| o.remove("health"))
        .and_then(|v| {
            serde_json::from_value::<EngineHealthSnapshot>(v)
                .ok()
                .filter(|h| h.validate().is_ok())
        });
    project_causal(value);
    if let Some(p) = perf {
        value["profiler"] = serde_json::json!(p);
    }
    if let Some(h) = health {
        value["health"] = serde_json::json!(h);
    }
}
/// Drop optional detail before either required health or network summary.
pub fn shrink_perf_summary(data: &mut Value) -> bool {
    let Some(o) = data.as_object_mut() else {
        return false;
    };
    if let Some(key) = o
        .iter()
        .find(|(k, v)| !matches!(k.as_str(), "network" | "health" | "profiler") || v.is_null())
        .map(|(k, _)| k.clone())
    {
        o.remove(&key);
        return true;
    }
    if let Some(p) = o.get_mut("profiler").and_then(Value::as_object_mut)
        && p.remove("sample").is_some()
    {
        return true;
    }
    o.get("health")
        .is_some_and(|h| h.as_object().is_some_and(|fields| !fields.is_empty()))
        && o.remove("profiler").is_some()
}

pub fn shrink_perf(data: &mut Value) -> bool {
    for path in [
        "/profiler/spans",
        "/profiler/gpu_scopes",
        "/profiler/gpu_trees",
        "/profiler/report/hitches",
        "/profiler/report/checks",
    ] {
        if let Some(v) = data.pointer_mut(path).and_then(Value::as_array_mut)
            && !v.is_empty()
        {
            v.truncate(v.len() / 2);
            return true;
        }
    }
    false
}
