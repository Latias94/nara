//! Shared native offscreen measurements for the two fixed-step showcases.

use std::{
    fmt::Write,
    io,
    path::Path,
    time::{Duration, Instant},
};

use nara::{
    prelude::Extent2d,
    render_wgpu::{
        OffscreenDurationSummary, OffscreenRunner, OffscreenRunnerError, OffscreenTimingSummary,
        RenderFrameOutput, wgpu,
    },
};

#[derive(Default)]
pub struct Samples {
    intervals: Vec<Duration>,
    creations: [u64; 3],
}

impl Samples {
    /// Measure update through completion. Leave readbacks, PNG writes and preset changes outside.
    pub fn step(
        &mut self,
        runner: &mut OffscreenRunner,
        dt: Duration,
    ) -> Result<RenderFrameOutput, OffscreenRunnerError> {
        let start = Instant::now();
        let output = runner.step(dt)?;
        self.record(start.elapsed(), &output);
        Ok(output)
    }

    pub fn steps(
        &mut self,
        runner: &mut OffscreenRunner,
        count: u64,
        dt: Duration,
    ) -> Result<RenderFrameOutput, OffscreenRunnerError> {
        if count == 0 {
            return Err(OffscreenRunnerError::ZeroFrames);
        }
        for _ in 1..count {
            self.step(runner, dt)?;
        }
        self.step(runner, dt)
    }

    pub fn record(&mut self, interval: Duration, output: &RenderFrameOutput) {
        self.intervals.push(interval);
        let work = output.report.work;
        self.creations[0] += work.created_buffer_calls;
        self.creations[1] += work.created_texture_calls;
        self.creations[2] += work.created_pipeline_calls;
    }
}

pub struct BenchmarkReport<'a> {
    pub scenario: &'a str,
    pub adapter: &'a wgpu::AdapterInfo,
    pub quality: &'a str,
    pub ablations: &'a [&'a str],
    pub extent: Extent2d,
    pub target_fps: Option<u32>,
    pub warmup_frames: u64,
    pub samples: &'a Samples,
    pub timing: &'a OffscreenTimingSummary,
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

// The example targets have no direct JSON dependency. Escape all JSON control
// characters, including those in adapter names supplied by the driver.
fn quoted(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            '\0'..='\u{1f}' => write!(out, "\\u{:04x}", u32::from(c)).unwrap(),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

impl BenchmarkReport<'_> {
    pub fn json(&self) -> io::Result<String> {
        let intervals = &self.samples.intervals;
        let stats = OffscreenDurationSummary::from_samples(intervals)
            .ok_or_else(|| io::Error::other("no measured offscreen frames"))?;
        let over = |us| {
            intervals
                .iter()
                .filter(|&&dt| dt > Duration::from_micros(us))
                .count()
        };
        let cpu = self
            .timing
            .cpu
            .filter(|t| t.samples == stats.samples)
            .ok_or_else(|| io::Error::other("CPU and interval sample counts differ"))?;
        #[cfg(feature = "gpu-timestamps")]
        let gpu = self.timing.gpu.filter(|t| !t.median.is_zero());
        #[cfg(not(feature = "gpu-timestamps"))]
        let gpu: Option<OffscreenDurationSummary> = None;
        let [buffers, textures, pipelines] = self.samples.creations;
        let flags = self
            .ablations
            .iter()
            .map(|name| quoted(name))
            .collect::<Vec<_>>()
            .join(",");
        let profile = if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        };
        Ok(format!(
            r#"{{
  "schema_version": 1, "scenario": {},
  "adapter": {}, "backend": "{:?}", "device_type": "{:?}", "driver": {}, "driver_info": {},
  "build_profile": "{profile}", "quality_tier": {}, "ablations": [{flags}],
  "extent": {{"width": {}, "height": {}}}, "dynamic_target_fps": {},
  "warmup_frames": {}, "measured_frames": {},
  "interval_source": "offscreen_step_including_gpu_wait", "present_ms": null,
  "p50_ms": {}, "p95_ms": {}, "p99_ms": {}, "max_ms": {},
  "frames_over_16_7ms": {}, "frames_over_33_3ms": {},
  "timing_statistic": "median", "cpu_work_ms": {}, "gpu_ms": {}, "gpu_samples": {},
  "steady_tracked_creation_calls": {{"buffers": {buffers}, "textures": {textures}, "pipelines": {pipelines}}}
}}"#,
            quoted(self.scenario),
            quoted(&self.adapter.name),
            self.adapter.backend,
            self.adapter.device_type,
            quoted(&self.adapter.driver),
            quoted(&self.adapter.driver_info),
            quoted(self.quality),
            self.extent.width,
            self.extent.height,
            self.target_fps
                .map_or_else(|| "null".into(), |fps| fps.to_string()),
            self.warmup_frames,
            stats.samples,
            ms(stats.median),
            ms(stats.p95),
            ms(stats.p99),
            ms(stats.max),
            over(16_700),
            over(33_300),
            ms(cpu.median),
            gpu.map_or_else(|| "null".into(), |t| ms(t.median).to_string()),
            gpu.map_or(0, |t| t.samples)
        ))
    }

    pub fn emit(&self, path: Option<&Path>) -> io::Result<()> {
        let json = self.json()?;
        println!("{json}");
        if let Some(path) = path {
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                std::fs::create_dir_all(parent)?;
            }
            nara::core::vfs::write_atomic(path, json.as_bytes())?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_uses_nearest_rank_tails_and_strict_thresholds() {
        let mut samples = Samples {
            intervals: (1..=100).rev().map(Duration::from_millis).collect(),
            creations: [4, 5, 6],
        };
        samples.intervals[84] = Duration::from_micros(16_700);
        samples.intervals[67] = Duration::from_micros(33_300);
        let timing = OffscreenTimingSummary {
            cpu: OffscreenDurationSummary::from_samples(&samples.intervals),
            ..Default::default()
        };
        let adapter = wgpu::AdapterInfo {
            name: "GPU\"\\\n".into(),
            vendor: 1,
            device: 2,
            device_type: wgpu::DeviceType::DiscreteGpu,
            device_pci_bus_id: String::new(),
            driver: String::new(),
            driver_info: String::new(),
            backend: wgpu::Backend::Vulkan,
            subgroup_min_size: 32,
            subgroup_max_size: 32,
            transient_saves_memory: None,
            limit_bucket: None,
        };
        let json = BenchmarkReport {
            scenario: "test",
            adapter: &adapter,
            quality: "high",
            ablations: &["water", "post"],
            extent: Extent2d {
                width: 1280,
                height: 720,
            },
            target_fps: None,
            warmup_frames: 16,
            samples: &samples,
            timing: &timing,
        }
        .json()
        .unwrap();
        for field in [
            r#""adapter": "GPU\"\\\u000a""#,
            r#""ablations": ["water","post"]"#,
            r#""p50_ms": 50.5"#,
            r#""p95_ms": 95"#,
            r#""p99_ms": 99"#,
            r#""max_ms": 100"#,
            r#""frames_over_16_7ms": 84"#,
            r#""frames_over_33_3ms": 67"#,
            r#""gpu_ms": null"#,
            r#""pipelines": 6"#,
        ] {
            assert!(json.contains(field), "{field} missing from {json}");
        }
    }
}
