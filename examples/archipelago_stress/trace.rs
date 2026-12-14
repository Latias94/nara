//! Capture the rebase window as Perfetto events and verify the serialized evidence.

use std::{fs, path::Path, time::Duration};

use nara::{
    app::profiling::{ChromeTraceRecorder, RuntimeBudgetLimits, RuntimeBudgetSnapshot, TraceValue},
    asset::import_settings_serde as serde,
    prelude::WorldOriginOffset3d,
    reflect::runtime_wire::decode_json,
    render_wgpu::{OffscreenDurationSummary, OffscreenRunner, RenderReport, wgpu::DeviceType},
    render3d::Render3dShared,
};

use crate::{
    DemoResult,
    runner::{VERIFY_FRAMES, WARMUP_FRAMES},
};

const ALLOC_LIMITS: RuntimeBudgetLimits = RuntimeBudgetLimits {
    gpu_created_buffers: Some(0),
    gpu_created_textures: Some(0),
    entity_count: Some(700),
    cpu_frame_ms: None,
    gpu_frame_ms: None,
    archetype_count: None,
    gpu_idle_texture_bytes: None,
    gpu_active_textures: None,
    resident_asset_bytes: None,
};
const CPU_P95_BUDGET_MS: f64 = 250.0;
// The trace's wall-clock CPU spans include waiting for GPU work to finish.
const SOFTWARE_P95_BUDGET_MS: f64 = 10_000.0;
const GPU_TIMING_TOLERANCE_MS: f64 = 0.05;
const BUDGET_EVENT: &str = "nara.runtime_budget";
const CPU_FRAME: &str = "archipelago.frame";
const REBASE_FRAME: &str = "archipelago.rebase_frame";
const REQUIRED_PASSES: [&str; 4] = [
    Render3dShared::VELOCITY_LABEL,
    "nara.3d.taa",
    "3d.before_transparent",
    "3d.after_transparent",
];

pub struct PerfettoProbe(ChromeTraceRecorder);

impl PerfettoProbe {
    pub fn new() -> Self {
        Self(ChromeTraceRecorder::new(1024))
    }

    pub fn now_us(&self) -> u64 {
        self.0.now_us()
    }

    pub fn record(
        &mut self,
        runner: &OffscreenRunner,
        report: &RenderReport,
        start_us: u64,
        rebased: bool,
    ) -> DemoResult {
        use TraceValue::{Number, Unsigned};

        let end_us = self.now_us();
        let duration = end_us - start_us;
        let world = runner.runtime().world();
        let frame = runner.frame_index();
        let mut budget = RuntimeBudgetSnapshot::from_world(world, frame, duration as f64 / 1000.0);
        runner.renderer().populate_gpu_budget(&mut budget, report);
        let gpu_ms = budget
            .gpu_frame_ms
            .ok_or("missing measured GPU frame duration")?;
        let (_, timings) = runner
            .renderer()
            .gpu_timings_for_submission(report.ticket.ticket())
            .ok_or("GPU timestamp query did not complete for the measured submission")?;
        let spans = timings
            .ok_or("missing GPU pass timings")?
            .to_trace_spans(&self.0);
        self.0.record_cpu_span(
            if rebased { REBASE_FRAME } else { CPU_FRAME },
            "cpu",
            start_us,
            duration,
            &[
                ("frame_index", Unsigned(frame)),
                (
                    "origin_generation",
                    Unsigned(world.resource::<WorldOriginOffset3d>().generation),
                ),
            ],
        );
        for span in spans {
            self.0.record_gpu_span(span);
        }
        self.0.record_counter(
            BUDGET_EVENT,
            "budget",
            end_us,
            &[
                ("frame_index", Unsigned(frame)),
                ("cpu_frame_ms", Number(budget.cpu_frame_ms)),
                ("gpu_frame_ms", Number(gpu_ms)),
                ("entity_count", Unsigned(budget.entity_count)),
                ("archetype_count", Unsigned(budget.archetype_count)),
                ("gpu_created_buffers", Unsigned(budget.gpu_created_buffers)),
                (
                    "gpu_created_textures",
                    Unsigned(budget.gpu_created_textures),
                ),
                (
                    "gpu_idle_texture_bytes",
                    Unsigned(budget.gpu_idle_texture_bytes),
                ),
                ("gpu_active_textures", Unsigned(budget.gpu_active_textures)),
            ],
        );
        Ok(())
    }

    pub fn finish(self, out_dir: Option<&Path>, device_type: DeviceType) -> DemoResult {
        let temporary = if out_dir.is_none() {
            Some(
                tempfile::Builder::new()
                    .prefix("nara-archipelago-")
                    .tempdir()?,
            )
        } else {
            None
        };
        let directory = out_dir
            .or_else(|| temporary.as_ref().map(tempfile::TempDir::path))
            .ok_or("missing trace destination")?;
        let path = directory.join("archipelago_trace.json");
        if self.0.dropped_events() != 0 {
            return Err("the Perfetto recorder dropped events".into());
        }
        self.0.write_chrome_trace_json(&path)?;
        let budget = if device_type == DeviceType::Cpu {
            SOFTWARE_P95_BUDGET_MS
        } else {
            CPU_P95_BUDGET_MS
        };
        verify_trace(&fs::read(&path)?, budget)?;
        if out_dir.is_some() {
            println!("Saved {}", path.display());
        } else {
            println!("Temporary Perfetto trace validated; pass --output-dir to retain it");
        }
        Ok(())
    }
}

#[derive(serde::Deserialize)]
#[serde(crate = "serde", rename_all = "camelCase")]
struct Trace {
    trace_events: Vec<Event>,
    display_time_unit: String,
}

#[derive(serde::Deserialize)]
#[serde(crate = "serde")]
struct Event {
    name: String,
    cat: String,
    ph: char,
    pid: u32,
    tid: u32,
    ts: u64,
    dur: Option<u64>,
    args: EventArgs,
}

#[derive(serde::Deserialize)]
#[serde(crate = "serde", untagged)]
enum EventArgs {
    Budget(BudgetArgs),
    Gpu {
        frame_index: u64,
        target: String,
    },
    Cpu {
        frame_index: u64,
        origin_generation: u64,
    },
}

#[derive(serde::Deserialize)]
#[serde(crate = "serde", deny_unknown_fields)]
struct BudgetArgs {
    frame_index: u64,
    cpu_frame_ms: f64,
    gpu_frame_ms: f64,
    entity_count: u64,
    archetype_count: u64,
    gpu_created_buffers: u64,
    gpu_created_textures: u64,
    gpu_idle_texture_bytes: u64,
    gpu_active_textures: u64,
}

impl From<BudgetArgs> for RuntimeBudgetSnapshot {
    fn from(args: BudgetArgs) -> Self {
        Self {
            frame_index: args.frame_index,
            cpu_frame_ms: args.cpu_frame_ms,
            gpu_frame_ms: Some(args.gpu_frame_ms),
            entity_count: args.entity_count,
            archetype_count: args.archetype_count,
            gpu_created_buffers: args.gpu_created_buffers,
            gpu_created_textures: args.gpu_created_textures,
            gpu_idle_texture_bytes: args.gpu_idle_texture_bytes,
            gpu_active_textures: args.gpu_active_textures,
            resident_asset_bytes: None,
        }
    }
}

fn verify_trace(bytes: &[u8], cpu_p95_budget_ms: f64) -> DemoResult {
    let trace: Trace = decode_json(bytes)?;
    if trace.display_time_unit != "ms" {
        return Err("Perfetto trace is missing millisecond display units".into());
    }
    let mut events = trace.trace_events.into_iter().peekable();
    let mut cpu_samples = Vec::new();
    let (mut gpu_spans, mut peak_gpu_ms, mut peak_entities, mut previous_end) = (0, 0.0_f64, 0, 0);
    for sample in 0..VERIFY_FRAMES {
        let frame = WARMUP_FRAMES + sample + 1;
        let rebased = sample >= VERIFY_FRAMES / 2;
        let name = if sample == VERIFY_FRAMES / 2 {
            REBASE_FRAME
        } else {
            CPU_FRAME
        };
        let cpu = events.next().ok_or("missing CPU span")?;
        let end = cpu
            .ts
            .checked_add(
                cpu.dur
                    .filter(|&duration| duration > 0)
                    .ok_or("invalid CPU duration")?,
            )
            .ok_or("CPU span end overflow")?;
        if cpu.pid != 1
            || cpu.tid == 0
            || cpu.cat != "cpu"
            || cpu.ph != 'X'
            || cpu.name != name
            || cpu.ts < previous_end
            || !matches!(cpu.args, EventArgs::Cpu { frame_index, origin_generation }
                if frame_index == frame && origin_generation == u64::from(rebased))
        {
            return Err(format!("invalid CPU span in trace frame {frame}").into());
        }
        previous_end = end;
        cpu_samples.push(Duration::from_micros(end - cpu.ts));

        let mut seen = [false; REQUIRED_PASSES.len()];
        let mut max_pass_us = 0;
        while events.peek().is_some_and(|event| event.cat == "gpu") {
            let gpu = events.next().ok_or("missing GPU span")?;
            let duration = gpu.dur.ok_or("missing GPU span duration")?;
            let required_pass = REQUIRED_PASSES.contains(&gpu.name.as_str());
            let valid_args = matches!(&gpu.args, EventArgs::Gpu { frame_index, target }
                if *frame_index == frame
                    && (target.starts_with("Image(") || (!required_pass && target.is_empty())));
            if gpu.pid != 1
                || gpu.tid != 0
                || gpu.ph != 'X'
                || !(cpu.ts..=end).contains(&gpu.ts)
                || gpu
                    .ts
                    .checked_add(duration)
                    .is_none_or(|gpu_end| gpu_end > end)
                || !valid_args
            {
                return Err(format!(
                    "invalid GPU span '{}' in trace frame {frame} (ts={}, dur={duration}, cpu={}..={end})",
                    gpu.name, gpu.ts, cpu.ts
                )
                .into());
            }
            for (label, seen) in REQUIRED_PASSES.into_iter().zip(&mut seen) {
                *seen |= label == gpu.name && duration > 0;
            }
            max_pass_us = max_pass_us.max(duration);
            gpu_spans += 1;
        }
        if !seen.into_iter().all(|present| present) {
            return Err(format!(
                "trace frame {frame} did not time all temporal and world passes: {seen:?}"
            )
            .into());
        }
        let counter = events.next().ok_or("missing runtime budget counter")?;
        let EventArgs::Budget(args) = counter.args else {
            return Err("invalid runtime budget counter arguments".into());
        };
        let budget = RuntimeBudgetSnapshot::from(args);
        let gpu_ms = budget
            .gpu_frame_ms
            .filter(|ms| ms.is_finite() && *ms > 0.0 && *ms <= budget.cpu_frame_ms)
            .ok_or("invalid GPU frame duration in budget counter")?;
        let max_pass_ms = max_pass_us as f64 / 1000.0;
        if gpu_ms + GPU_TIMING_TOLERANCE_MS < max_pass_ms {
            return Err(format!(
                "trace frame {frame}: GPU total {gpu_ms:.3} ms is shorter than its longest pass {max_pass_ms:.3} ms"
            )
            .into());
        }
        if counter.pid != cpu.pid
            || counter.tid != cpu.tid
            || counter.ts != end
            || counter.dur.is_some()
            || counter.name != BUDGET_EVENT
            || counter.cat != "budget"
            || counter.ph != 'C'
            || budget.frame_index != frame
            || (budget.cpu_frame_ms - (end - cpu.ts) as f64 / 1000.0).abs() > 1e-6
            || budget.entity_count == 0
            || budget.archetype_count == 0
            || budget.gpu_active_textures < 2
        {
            return Err(format!("invalid runtime budget counter in trace frame {frame}").into());
        }
        budget
            .check_limits(&ALLOC_LIMITS)
            .map_err(|errors| format!("trace frame {frame} exceeded budget: {errors:?}"))?;
        peak_gpu_ms = peak_gpu_ms.max(gpu_ms);
        peak_entities = peak_entities.max(budget.entity_count);
    }
    let p95 = OffscreenDurationSummary::from_samples(&cpu_samples)
        .ok_or("empty CPU timing window")?
        .p95
        .as_secs_f64()
        * 1000.0;
    if events.next().is_some() || p95 > cpu_p95_budget_ms {
        return Err(format!(
            "unexpected trace tail or CPU p95 {p95:.3} ms above {cpu_p95_budget_ms} ms"
        )
        .into());
    }
    println!(
        "Perfetto: {VERIFY_FRAMES} CPU spans, {gpu_spans} GPU pass spans, {VERIFY_FRAMES} budget counters, 0 dropped events | CPU p95 {p95:.3} ms, peak GPU {peak_gpu_ms:.3} ms, peak entities {peak_entities} | 0 buffers / 0 textures"
    );
    Ok(())
}
