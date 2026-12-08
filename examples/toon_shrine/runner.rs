//! Headless GPU verification (`--verify`) and per-pass benchmark (`--bench`) harness for
//! `toon_shrine`.

use std::{
    collections::BTreeMap,
    error::Error,
    fs,
    path::PathBuf,
    time::{Duration, Instant},
};

use nara::{
    prelude::*,
    render_core::{
        Extent2d, ExtractedViews, RenderFrameBuilder, RenderFrameTarget, RenderImage2d,
        RenderImagePacket, RenderTarget,
    },
    render_wgpu::{
        GpuContext, RenderDiagnostics, RenderFrameOutput, RenderPassRegistry, Renderer, poll_gpu,
        readback_rgba8, wgpu, write_rgba8_png,
    },
};

use crate::{
    pipeline::{TimeOfDay, ToonStyle},
    scene::setup_shrine,
};

const WARMUP_FRAMES: u64 = 12;

pub fn run_verify(out_dir: Option<PathBuf>) -> Result<(), Box<dyn Error>> {
    let extent = Extent2d::new(1280, 720).expect("valid 720p extent");
    if let Some(dir) = &out_dir {
        fs::create_dir_all(dir)?;
    }

    let cases = [
        (
            "toon_noon.png",
            "Anime Cel + Sunlit Noon",
            ToonStyle::AnimeCel,
            TimeOfDay::Noon,
        ),
        (
            "toon_sunset.png",
            "Soft Ghibli + Golden Sunset",
            ToonStyle::SoftGhibli,
            TimeOfDay::Sunset,
        ),
        (
            "toon_night.png",
            "Anime Cel + Moonlit Shrine",
            ToonStyle::AnimeCel,
            TimeOfDay::Night,
        ),
        (
            "toon_halftone.png",
            "Comic Halftone + Sunlit Noon",
            ToonStyle::ComicHalftone,
            TimeOfDay::Noon,
        ),
    ];

    for (idx, (filename, label, style, time_of_day)) in cases.into_iter().enumerate() {
        println!("\n=== [{}/4] Verifying {label} (1280x720) ===", idx + 1);
        let pixels = run_offscreen_session(extent, WARMUP_FRAMES + 8, style, time_of_day, true)?;
        verify_visual_richness(label, &pixels)?;
        if let Some(dir) = &out_dir {
            let path = dir.join(filename);
            write_rgba8_png(&path, extent.width, extent.height, &pixels)?;
            println!("Saved screenshot: {}", path.display());
        }
    }

    println!(
        "\nALL TOON SHRINE VERIFICATION CHECKS PASSED (steady-state 0 buffer & 0 texture allocations)."
    );
    Ok(())
}

pub fn run_bench(
    extent: Extent2d,
    measured_frames: u64,
    style: ToonStyle,
    time_of_day: TimeOfDay,
) -> Result<(), Box<dyn Error>> {
    println!(
        "=== Benchmarking Toon Shrine ({} / {}) at {}x{} ({measured_frames} steady frames) ===",
        style.label(),
        time_of_day.label(),
        extent.width,
        extent.height,
    );
    let _ = run_offscreen_session(
        extent,
        WARMUP_FRAMES + measured_frames,
        style,
        time_of_day,
        false,
    )?;
    Ok(())
}

fn run_offscreen_session(
    extent: Extent2d,
    total_frames: u64,
    style: ToonStyle,
    time_of_day: TimeOfDay,
    capture_final_pixels: bool,
) -> Result<Vec<u8>, Box<dyn Error>> {
    let instance =
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
    let context = GpuContext::request(instance, None)?;
    let info = context.adapter().get_info();
    let mut renderer = Renderer::new(context.clone());

    let mut app = App::new();
    app.add_plugins((DefaultPlugins::headless(), RenderPlugin::default()))?;

    let main_packet = RenderImagePacket::new(RenderImage2d::allocate_handle()?, extent)?;
    app.world_mut()?
        .resource_mut::<RenderImageTargets>()
        .insert(main_packet);
    let mut diagnostics = RenderDiagnostics::default();
    diagnostics.set_enabled(true);
    app.insert_resource(diagnostics)?;

    setup_shrine(
        &mut app,
        RenderTarget::Image(main_packet.image()),
        style,
        time_of_day,
        false,
    )?;

    *renderer.passes_mut() = app
        .world_mut()?
        .remove_non_send::<RenderPassRegistry>()
        .ok_or("missing RenderPassRegistry")?;

    let mut runtime = RuntimeInstance::start(app)?;
    let mut cpu_samples = Vec::new();
    let mut gpu_samples = Vec::new();
    let mut pass_samples: BTreeMap<String, Vec<Duration>> = BTreeMap::new();
    let mut pass_order: Vec<String> = Vec::new();
    let mut last_draws = 0usize;
    let mut last_instances = 0usize;
    let mut final_pixels = Vec::new();

    for frame_index in 1..=total_frames {
        let start = Instant::now();
        runtime.drive(Duration::from_millis(16))?;
        let output = render_all_targets(&mut renderer, &runtime, frame_index)?;
        let cpu_elapsed = start.elapsed();

        let is_steady = frame_index > WARMUP_FRAMES;
        if is_steady {
            let work = output.report.work;
            if work.created_buffer_calls != 0 || work.created_texture_calls != 0 {
                return Err(format!(
                    "steady frame {frame_index} allocated GPU resources: {work:?}"
                )
                .into());
            }
            cpu_samples.push(cpu_elapsed);
        }
        last_draws = output
            .report
            .draw_calls(RenderFrameTarget::Image(main_packet));
        last_instances = output
            .report
            .world_instances(RenderFrameTarget::Image(main_packet));

        if capture_final_pixels && frame_index == total_frames {
            for (packet, image) in &output.images {
                if packet.image() == main_packet.image() {
                    let texture = image
                        .native_texture()
                        .ok_or("GPU device lost during readback")?;
                    final_pixels = readback_rgba8(&context, texture)?;
                }
            }
        }

        poll_gpu(
            &context,
            Some(output.report.submission),
            Duration::from_secs(10),
        )?;
        renderer.poll_gpu()?;

        if is_steady {
            if let Some(timing) = renderer.latest_gpu_timing() {
                gpu_samples.push(timing.duration);
            }
            if let Some(pass_timings) = renderer.latest_gpu_pass_timings() {
                for p in pass_timings.passes.iter() {
                    if let Some(duration) = p.duration {
                        let key = p.id.0.to_owned();
                        if !pass_samples.contains_key(&key) {
                            pass_order.push(key.clone());
                        }
                        pass_samples.entry(key).or_default().push(duration);
                    }
                }
            }
        }
    }

    renderer.check_errors()?;
    let idle_mb = renderer.estimated_idle_texture_bytes() as f64 / (1024.0 * 1024.0);
    let cache = renderer.texture_cache_stats();
    runtime.finish()?;

    println!(
        "Backend: {:?} ({}) | {}x{} | draws={last_draws} instances={last_instances} | pool(created={}, reused={}, idle={} / {:.1} MiB)",
        info.backend,
        info.name,
        extent.width,
        extent.height,
        cache.created,
        cache.reused,
        cache.idle,
        idle_mb
    );
    println!(
        "CPU frame: {} | GPU total: {}",
        format_stats(&mut cpu_samples),
        format_stats(&mut gpu_samples),
    );
    if !pass_order.is_empty() {
        println!("Per-Pass GPU Timings (compiled RenderGraph order):");
        for key in &pass_order {
            if let Some(samples) = pass_samples.get_mut(key) {
                println!("  {key:<30} {}", format_stats(samples));
            }
        }
    }
    Ok(final_pixels)
}

fn render_all_targets(
    renderer: &mut Renderer,
    runtime: &RuntimeInstance,
    frame_index: u64,
) -> Result<RenderFrameOutput, Box<dyn Error>> {
    let world = runtime.world();
    let views = world.resource::<ExtractedViews>();
    let mut builder = RenderFrameBuilder::new(runtime.generation().into(), frame_index, views);
    builder.add_image_targets(views.image_targets());
    let frame = builder.build()?;
    Ok(renderer.render_frame(world, &frame, &[])?)
}

fn verify_visual_richness(label: &str, rgba: &[u8]) -> Result<(), Box<dyn Error>> {
    let (pixels, []) = rgba.as_chunks::<4>() else {
        return Err(format!("{label}: incomplete RGBA8 pixel").into());
    };
    if pixels.is_empty() {
        return Err(format!("{label}: empty pixel buffer").into());
    }
    let bright = pixels
        .iter()
        .filter(|p| u16::from(p[0]) + u16::from(p[1]) + u16::from(p[2]) > 90)
        .count();
    let non_black = pixels
        .iter()
        .filter(|p| p[0] > 4 || p[1] > 4 || p[2] > 4)
        .count();
    if non_black < pixels.len() / 5 || bright < pixels.len() / 200 {
        return Err(format!(
            "{label}: rendered frame looks unexpectedly blank (non_black={non_black}/{}, bright={bright})",
            pixels.len()
        )
        .into());
    }
    Ok(())
}

fn format_stats(samples: &mut [Duration]) -> String {
    if samples.is_empty() {
        return "unavailable".to_owned();
    }
    samples.sort_unstable();
    let n = samples.len();
    let mean = samples.iter().map(Duration::as_secs_f64).sum::<f64>() * 1000.0 / n as f64;
    let pct = |p: usize| samples[(n * p / 100).min(n - 1)].as_secs_f64() * 1000.0;
    format!(
        "mean={mean:.3} ms, p50={:.3} ms, p95={:.3} ms, p99={:.3} ms (n={n})",
        pct(50),
        pct(95),
        pct(99),
    )
}
