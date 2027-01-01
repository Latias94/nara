//! Offscreen captures, pixel comparisons, and graph-node GPU benchmarks.

use std::{
    fs,
    path::Path,
    time::{Duration, Instant},
};

use nara::{
    prelude::*,
    render_core::RenderFrameTarget,
    render_wgpu::{GpuContext, OffscreenRunnerConfig, RenderFrameOutput, write_rgba8_png},
};

use crate::{
    DemoResult,
    pipeline::{PainterlySettings, PainterlyStyle},
    scene::{SceneMotion, TimePreset, setup_world},
};

pub const WARMUP_FRAMES: u64 = 28;
const VERIFY_FRAMES: u64 = 8;
const STEP: Duration = Duration::from_millis(16);
const VERIFY_EXTENT: Extent2d = Extent2d {
    width: 1280,
    height: 720,
};

struct Capture {
    file: &'static str,
    settings: PainterlySettings,
    preset: TimePreset,
}

impl Capture {
    const fn new(
        file: &'static str,
        style: PainterlyStyle,
        preset: TimePreset,
        split_screen: bool,
    ) -> Self {
        Self {
            file,
            settings: PainterlySettings {
                style,
                split_screen,
            },
            preset,
        }
    }
}

pub fn run_verify(out_dir: Option<&Path>) -> DemoResult<()> {
    use PainterlyStyle::{GhibliToon, ImpastoOil, NightCafe, Pbr, Watercolor};
    use TimePreset::{Afternoon, Night};

    let start = Instant::now();
    let gpu = request_gpu()?;
    if let Some(dir) = out_dir {
        fs::create_dir_all(dir)?;
    }
    let captures = [
        Capture::new("painterly_pbr.png", Pbr, Afternoon, false),
        Capture::new("painterly_ghibli_toon.png", GhibliToon, Afternoon, false),
        Capture::new("painterly_impasto_oil.png", ImpastoOil, Afternoon, false),
        Capture::new("painterly_watercolor.png", Watercolor, Afternoon, false),
        Capture::new("painterly_night_cafe.png", NightCafe, Night, false),
        Capture::new("painterly_split_compare.png", ImpastoOil, Afternoon, true),
    ];
    let mut frames = Vec::with_capacity(captures.len());
    for capture in &captures {
        let pixels = capture_frame(&gpu, capture)?;
        if let Some(dir) = out_dir {
            let path = dir.join(capture.file);
            write_rgba8_png(&path, VERIFY_EXTENT.width, VERIFY_EXTENT.height, &pixels)?;
            println!("Saved {}", path.display());
        }
        frames.push(pixels);
    }
    for index in 1..=3 {
        let diff = PixelDiff::between(&frames[0], &frames[index], 0..VERIFY_EXTENT.width);
        diff.require_distinct("PBR afternoon", captures[index].settings.style.label())?;
    }
    for first in 1..=3 {
        for second in first + 1..=3 {
            PixelDiff::between(&frames[first], &frames[second], 0..VERIFY_EXTENT.width)
                .require_distinct(
                    captures[first].settings.style.label(),
                    captures[second].settings.style.label(),
                )?;
        }
    }
    let night_reference = capture_frame(
        &gpu,
        &Capture::new("PBR night reference (in memory)", Pbr, Night, false),
    )?;
    PixelDiff::between(&night_reference, &frames[4], 0..VERIFY_EXTENT.width)
        .require_distinct("PBR night", "Night Cafe")?;
    PixelDiff::between(&frames[0], &frames[4], 0..VERIFY_EXTENT.width)
        .print("PBR afternoon", "Night Cafe");
    verify_split(&frames[0], &frames[2], &frames[5])?;
    println!(
        "Verified 6 captures in {:.3}s",
        start.elapsed().as_secs_f64()
    );
    Ok(())
}

fn request_gpu() -> DemoResult<GpuContext> {
    let context = OffscreenRunner::request_gpu(None, None)?;
    let info = context.adapter().get_info();
    println!("GPU: {} ({:?})", info.name, info.backend);
    Ok(context)
}

fn capture_frame(context: &GpuContext, capture: &Capture) -> DemoResult<Vec<u8>> {
    println!("\n{} | {} | 1280x720", capture.file, capture.preset.label());
    let (mut runner, image) = build_runner(
        context.clone(),
        VERIFY_EXTENT,
        capture.settings,
        capture.preset,
        SceneMotion::Still,
    )?;
    let output = measure(&mut runner, image, VERIFY_FRAMES)?;
    let pixels = runner.readback_primary(&output)?;
    drop(output);
    verify_richness(&pixels)?;
    if capture.settings.split_screen {
        verify_hot_switches(&mut runner)?;
    }
    runner.finish()?;
    Ok(pixels)
}

pub fn run_bench(
    extent: Extent2d,
    frames: u64,
    settings: PainterlySettings,
    preset: TimePreset,
) -> DemoResult<()> {
    let context = request_gpu()?;
    println!(
        "{} | {} | {}x{} | split={} | {frames} measured frames",
        settings.style.label(),
        preset.label(),
        extent.width,
        extent.height,
        settings.split_screen
    );
    let (mut runner, image) =
        build_runner(context, extent, settings, preset, SceneMotion::Benchmark)?;
    measure(&mut runner, image, frames)?;
    println!("{}", runner.timing_summary());
    Ok(runner.finish()?)
}

fn build_runner(
    gpu: GpuContext,
    extent: Extent2d,
    settings: PainterlySettings,
    preset: TimePreset,
    motion: SceneMotion,
) -> DemoResult<(OffscreenRunner, RenderImagePacket)> {
    let start = Instant::now();
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::offscreen())?;
    let device_type = gpu.adapter().get_info().device_type;
    let config = OffscreenRunnerConfig {
        warmup_frames: WARMUP_FRAMES,
        assert_zero_steady_allocations: true,
        // The verification scene also switches styles live after its timed frames.
        steady_state_budget: if motion == SceneMotion::Benchmark {
            nara::render_wgpu::SteadyStateBudget {
                max_pipeline_creations: 0,
                max_bind_group_creations: 0,
                ..Default::default()
            }
        } else {
            Default::default()
        },
        gpu_timeout: crate::showcase_verify::submission_timeout(
            device_type,
            OffscreenRunnerConfig::default().gpu_timeout,
        ),
        readback_timeout: crate::showcase_verify::submission_timeout(
            device_type,
            OffscreenRunnerConfig::default().readback_timeout,
        ),
        diagnostics: true,
        ..Default::default()
    };
    let mut builder = OffscreenRunner::builder(gpu, app, extent, config)?;
    let image = builder.primary_image();
    setup_world(
        builder.app_mut(),
        RenderTarget::Image(image.image()),
        settings,
        preset,
        motion,
    )?;
    let runner = builder.start()?;
    println!("Scene setup: {:.3}s", start.elapsed().as_secs_f64());
    Ok((runner, image))
}

fn measure(
    runner: &mut OffscreenRunner,
    image: RenderImagePacket,
    frames: u64,
) -> DemoResult<RenderFrameOutput> {
    let start = Instant::now();
    runner.step_frames(WARMUP_FRAMES, STEP)?;
    println!(
        "Warmup ({WARMUP_FRAMES}): {:.3}s",
        start.elapsed().as_secs_f64()
    );
    let start = Instant::now();
    let output = runner.step_frames(frames, STEP)?;
    let target = RenderFrameTarget::Image(image);
    println!(
        "Steady ({frames}): {:.3}s, GPU allocations 0 buffers / 0 textures, {} draws, {} instances",
        start.elapsed().as_secs_f64(),
        output.report.draw_calls(target),
        output.report.world_instances(target)
    );
    Ok(output)
}

fn verify_hot_switches(runner: &mut OffscreenRunner) -> DemoResult<()> {
    for (index, style) in PainterlyStyle::ALL.into_iter().enumerate() {
        let settings = PainterlySettings {
            style,
            split_screen: index % 2 == 0,
        };
        runner
            .runtime_mut()
            .apply_command(move |world: &mut World| {
                world.insert_resource(settings);
            })?;
        runner.step(STEP)?;
    }
    println!("Five live style/split switches: 0 buffers / 0 textures");
    Ok(())
}

fn verify_richness(rgba: &[u8]) -> DemoResult<()> {
    let (pixels, tail) = rgba.as_chunks::<4>();
    if !tail.is_empty() || pixels.len() != (VERIFY_EXTENT.width * VERIFY_EXTENT.height) as usize {
        return Err("incomplete verification readback".into());
    }
    let mut distinct = [false; 4096];
    let mut luma = [0usize; 256];
    let mut opaque = 0;
    for &[red, green, blue, alpha] in pixels {
        let bin =
            (usize::from(red >> 4) << 8) | (usize::from(green >> 4) << 4) | usize::from(blue >> 4);
        distinct[bin] = true;
        luma[(54 * usize::from(red) + 183 * usize::from(green) + 19 * usize::from(blue)) / 256] +=
            1;
        opaque += usize::from(alpha >= 250);
    }
    let percentile = |percent| {
        let mut count = 0;
        luma.iter()
            .position(|amount| {
                count += amount;
                count * 100 >= pixels.len() * percent
            })
            .unwrap_or(255)
    };
    let low = percentile(5);
    let high = percentile(95);
    let colors = distinct.into_iter().filter(|present| *present).count();
    println!(
        "Richness: luma p05={low} p95={high}, palette bins={colors}, opaque={opaque}/{}",
        pixels.len()
    );
    if high <= 30 || high - low < 24 || colors < 80 || opaque * 100 < pixels.len() * 99 {
        return Err("capture lacks expected color, contrast, or opacity".into());
    }
    Ok(())
}

struct PixelDiff {
    mean: f64,
    changed: f64,
    max: u8,
}

impl PixelDiff {
    fn between(reference: &[u8], actual: &[u8], columns: std::ops::Range<u32>) -> Self {
        let width = VERIFY_EXTENT.width as usize;
        let mut sum = 0u64;
        let mut changed = 0u64;
        let mut max = 0u8;
        for (before, after) in reference
            .chunks_exact(width * 4)
            .zip(actual.chunks_exact(width * 4))
        {
            for column in columns.clone() {
                let offset = column as usize * 4;
                let delta = [0, 1, 2]
                    .map(|channel| before[offset + channel].abs_diff(after[offset + channel]));
                let peak = delta.into_iter().max().unwrap_or_default();
                sum += delta.into_iter().map(u64::from).sum::<u64>();
                changed += u64::from(peak >= 8);
                max = max.max(peak);
            }
        }
        let pixels = f64::from((columns.end - columns.start) * VERIFY_EXTENT.height);
        Self {
            mean: sum as f64 / (3.0 * pixels),
            changed: changed as f64 * 100.0 / pixels,
            max,
        }
    }

    fn print(&self, reference: &str, actual: &str) {
        println!(
            "{reference} -> {actual}: mean={:.3} RGB LSB, delta>=8={:.2}%, max={}",
            self.mean, self.changed, self.max
        );
    }

    fn require_distinct(&self, reference: &str, actual: &str) -> DemoResult<()> {
        self.print(reference, actual);
        if self.mean < 2.3 || self.changed < 12.0 {
            return Err(format!("{actual} looks too similar to {reference}").into());
        }
        Ok(())
    }
}

fn verify_split(reference: &[u8], oil: &[u8], split: &[u8]) -> DemoResult<()> {
    let center = VERIFY_EXTENT.width / 2;
    let width = VERIFY_EXTENT.width;
    let left = PixelDiff::between(reference, split, 0..center - 10);
    let right = PixelDiff::between(oil, split, center + 10..width);
    left.print("PBR afternoon", "split left");
    right.print("Impasto Oil", "split right");
    PixelDiff::between(reference, split, center + 10..width)
        .require_distinct("PBR afternoon", "split right")?;
    if left.mean > 1.8 || right.mean > 1.8 {
        return Err("split halves do not track their respective styles".into());
    }
    let mut lines = 0;
    for row in split.chunks_exact(width as usize * 4) {
        let is_off_white = |x| {
            let offset = x as usize * 4;
            row[offset] >= 158 && row[offset].abs_diff(row[offset + 2]) <= 34
        };
        lines += u32::from(is_off_white(center - 1) && is_off_white(center));
    }
    println!(
        "Split divider: {lines}/{} rows contain both off-white pixels",
        VERIFY_EXTENT.height
    );
    if lines != VERIFY_EXTENT.height {
        return Err("split divider is missing or discontinuous".into());
    }
    Ok(())
}
