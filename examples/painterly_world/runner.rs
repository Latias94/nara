//! Offscreen captures, pixel comparisons, and graph-node GPU benchmarks.

use std::{
    collections::BTreeMap,
    fs,
    path::Path,
    time::{Duration, Instant},
};

use nara::{
    prelude::*,
    render_core::{ExtractedViews, RenderFrameBuilder, RenderFrameTarget},
    render_wgpu::{
        GpuContext, RenderDiagnostics, RenderFrameOutput, RenderPassRegistry, Renderer, poll_gpu,
        readback_rgba8, wgpu, write_rgba8_png,
    },
};

use crate::{
    DemoResult,
    pipeline::{PainterlySettings, PainterlyStyle},
    scene::{SceneMotion, TimePreset, setup_world},
};

const WARMUP_FRAMES: u64 = 28;
const VERIFY_FRAMES: u64 = 8;
const GPU_TIMEOUT: Duration = Duration::from_secs(30);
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
    let context = request_gpu()?;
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
        let pixels = capture_frame(&context, capture)?;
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
        &context,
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
    let instance =
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
    let context = GpuContext::request(instance, None)?;
    let info = context.adapter().get_info();
    println!("GPU: {} ({:?})", info.name, info.backend);
    Ok(context)
}

fn capture_frame(context: &GpuContext, capture: &Capture) -> DemoResult<Vec<u8>> {
    println!("\n{} | {} | 1280x720", capture.file, capture.preset.label());
    let mut session = Offscreen::new(
        context,
        VERIFY_EXTENT,
        capture.settings,
        capture.preset,
        SceneMotion::Still,
    )?;
    let (output, _) = session.measure(VERIFY_FRAMES)?;
    let image = output
        .images
        .iter()
        .find(|(packet, _)| packet.image() == session.image.image())
        .and_then(|(_, image)| image.native_texture())
        .ok_or("headless render produced no native image")?;
    let pixels = readback_rgba8(context, image)?;
    drop(output);
    verify_richness(&pixels)?;
    if capture.settings.split_screen {
        session.verify_hot_switches()?;
    }
    session.finish()?;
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
    let mut session = Offscreen::new(&context, extent, settings, preset, SceneMotion::Benchmark)?;
    let (output, mut samples) = session.measure(frames)?;
    println!("CPU update + submit | {}", format_stats(&mut samples.cpu));
    println!("GPU frame           | {}", format_stats(&mut samples.gpu));
    for id in samples.pass_order {
        if let Some(pass_samples) = samples.passes.get_mut(id) {
            println!("  {id:<36} {}", format_stats(pass_samples));
        }
    }
    drop(output);
    session.finish()
}

struct Offscreen<'a> {
    gpu: &'a GpuContext,
    runtime: RuntimeInstance,
    renderer: Renderer,
    image: RenderImagePacket,
    frame: u64,
}

impl<'a> Offscreen<'a> {
    fn new(
        gpu: &'a GpuContext,
        extent: Extent2d,
        settings: PainterlySettings,
        preset: TimePreset,
        motion: SceneMotion,
    ) -> DemoResult<Self> {
        let start = Instant::now();
        let mut renderer = Renderer::new(gpu.clone());
        let mut app = App::new();
        app.add_plugins((DefaultPlugins::headless(), RenderPlugin::default()))?;
        let image = RenderImagePacket::new(RenderImage2d::allocate_handle()?, extent)?;
        app.world_mut()?
            .resource_mut::<RenderImageTargets>()
            .insert(image);
        let mut diagnostics = RenderDiagnostics::default();
        diagnostics.set_enabled(true);
        app.insert_resource(diagnostics)?;
        setup_world(
            &mut app,
            RenderTarget::Image(image.image()),
            settings,
            preset,
            motion,
        )?;
        *renderer.passes_mut() = app
            .world_mut()?
            .remove_non_send::<RenderPassRegistry>()
            .ok_or("missing render passes")?;
        let runtime = RuntimeInstance::start(app)?;
        println!("Scene setup: {:.3}s", start.elapsed().as_secs_f64());
        Ok(Self {
            gpu,
            runtime,
            renderer,
            image,
            frame: 0,
        })
    }

    fn step(&mut self) -> DemoResult<(RenderFrameOutput, Duration)> {
        self.frame += 1;
        let start = Instant::now();
        self.runtime.drive(Duration::from_millis(16))?;
        let world = self.runtime.world();
        let views = world.resource::<ExtractedViews>();
        let mut builder =
            RenderFrameBuilder::new(self.runtime.generation().into(), self.frame, views);
        builder.add_image_targets(views.image_targets());
        let output = self.renderer.render_frame(world, &builder.build()?, &[])?;
        let cpu = start.elapsed();
        poll_gpu(
            self.gpu,
            Some(output.report.submission.clone()),
            GPU_TIMEOUT,
        )?;
        self.renderer.poll_gpu()?;
        self.renderer.check_errors()?;
        Ok((output, cpu))
    }

    fn measure(&mut self, frames: u64) -> DemoResult<(RenderFrameOutput, Samples)> {
        let start = Instant::now();
        for _ in 0..WARMUP_FRAMES {
            self.step()?;
        }
        println!(
            "Warmup ({WARMUP_FRAMES}): {:.3}s",
            start.elapsed().as_secs_f64()
        );
        let start = Instant::now();
        let mut samples = Samples::default();
        let mut last = None;
        for index in 0..frames {
            let (output, cpu) = self.step()?;
            assert_steady(self.frame, &output)?;
            samples.cpu.push(cpu);
            samples.poll(&self.renderer);
            if index + 1 == frames {
                last = Some(output);
            }
        }
        let output = last.ok_or("at least one measured frame is required")?;
        let target = RenderFrameTarget::Image(self.image);
        println!(
            "Steady ({frames}): {:.3}s, GPU allocations 0 buffers / 0 textures, {} draws, {} instances",
            start.elapsed().as_secs_f64(),
            output.report.draw_calls(target),
            output.report.world_instances(target)
        );
        Ok((output, samples))
    }

    fn verify_hot_switches(&mut self) -> DemoResult<()> {
        for (index, style) in PainterlyStyle::ALL.into_iter().enumerate() {
            let settings = PainterlySettings {
                style,
                split_screen: index % 2 == 0,
            };
            self.runtime.apply_command(move |world: &mut World| {
                world.insert_resource(settings);
            })?;
            let (output, _) = self.step()?;
            assert_steady(self.frame, &output)?;
        }
        println!("Five live style/split switches: 0 buffers / 0 textures");
        Ok(())
    }

    fn finish(self) -> DemoResult<()> {
        self.runtime.finish()?;
        Ok(())
    }
}

fn assert_steady(frame: u64, output: &RenderFrameOutput) -> DemoResult<()> {
    let work = output.report.work;
    if work.created_buffer_calls != 0 || work.created_texture_calls != 0 {
        return Err(format!("steady frame {frame} allocated GPU resources: {work:?}").into());
    }
    Ok(())
}

#[derive(Default)]
struct Samples {
    cpu: Vec<Duration>,
    gpu: Vec<Duration>,
    passes: BTreeMap<&'static str, Vec<Duration>>,
    pass_order: Vec<&'static str>,
    last_gpu_frame: u64,
}

impl Samples {
    fn poll(&mut self, renderer: &Renderer) {
        let Some(timing) = renderer.latest_gpu_timing() else {
            return;
        };
        if timing.frame_index <= self.last_gpu_frame.max(WARMUP_FRAMES) {
            return;
        }
        self.last_gpu_frame = timing.frame_index;
        self.gpu.push(timing.duration);
        if let Some(timings) = renderer.latest_gpu_pass_timings()
            && timings.frame == timing
        {
            for pass in timings.passes.iter() {
                if let Some(duration) = pass.duration {
                    let samples = self.passes.entry(pass.id.0).or_default();
                    if samples.is_empty() {
                        self.pass_order.push(pass.id.0);
                    }
                    samples.push(duration);
                }
            }
        }
    }
}

fn format_stats(samples: &mut [Duration]) -> String {
    if samples.is_empty() {
        return "unavailable".to_owned();
    }
    samples.sort_unstable();
    let count = samples.len();
    let mean = samples.iter().map(Duration::as_secs_f64).sum::<f64>() * 1000.0 / count as f64;
    let percentile = |pct: usize| samples[((count - 1) * pct).div_ceil(100)].as_secs_f64() * 1000.0;
    format!(
        "mean={mean:.3} ms, p50={:.3} ms, p95={:.3} ms, p99={:.3} ms (n={count})",
        percentile(50),
        percentile(95),
        percentile(99)
    )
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
