//! Headless GPU verification (`--verify`) and per-pass benchmark (`--bench`) harness for
//! `toon_shrine`.

use std::{error::Error, fs, path::PathBuf, time::Duration};

use nara::{
    prelude::*,
    render_core::RenderFrameTarget,
    render_wgpu::{OffscreenRunner, OffscreenRunnerConfig, write_rgba8_png},
};

use crate::{
    pipeline::{TimeOfDay, ToonStyle},
    scene::setup_shrine,
};

pub const WARMUP_FRAMES: u64 = 12;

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
    measured_frames: u32,
    style: ToonStyle,
    time_of_day: TimeOfDay,
) -> Result<(), Box<dyn Error>> {
    let total_frames = crate::showcase_cli::benchmark_frame_count(WARMUP_FRAMES, measured_frames)?;
    println!(
        "=== Benchmarking Toon Shrine ({} / {}) at {}x{} ({measured_frames} steady frames) ===",
        style.label(),
        time_of_day.label(),
        extent.width,
        extent.height,
    );
    let _ = run_offscreen_session(extent, total_frames, style, time_of_day, false)?;
    Ok(())
}

fn run_offscreen_session(
    extent: Extent2d,
    total_frames: u64,
    style: ToonStyle,
    time_of_day: TimeOfDay,
    capture_final_pixels: bool,
) -> Result<Vec<u8>, Box<dyn Error>> {
    let gpu = OffscreenRunner::request_gpu(None, None)?;
    let info = gpu.adapter().get_info();
    let mut app = App::new();
    app.add_plugins((DefaultPlugins::headless(), RenderPlugin::default()))?;
    let config = OffscreenRunnerConfig {
        warmup_frames: WARMUP_FRAMES,
        assert_zero_steady_allocations: true,
        gpu_timeout: crate::showcase_verify::submission_timeout(
            info.device_type,
            Duration::from_secs(10),
        ),
        readback_timeout: crate::showcase_verify::submission_timeout(
            info.device_type,
            OffscreenRunnerConfig::default().readback_timeout,
        ),
        diagnostics: true,
        ..Default::default()
    };
    let mut builder = OffscreenRunner::builder(gpu, app, extent, config)?;
    let image = builder.primary_image();
    setup_shrine(
        builder.app_mut(),
        RenderTarget::Image(image.image()),
        style,
        time_of_day,
        false,
    )?;

    let mut runner = builder.start()?;
    let output = runner.step_frames(total_frames, Duration::from_millis(16))?;
    let target = RenderFrameTarget::Image(image);
    let last_draws = output.report.draw_calls(target);
    let last_instances = output.report.world_instances(target);
    let final_pixels = if capture_final_pixels {
        runner.readback_primary(&output)?
    } else {
        Vec::new()
    };
    drop(output);
    let idle_mb = runner.renderer().estimated_idle_texture_bytes() as f64 / (1024.0 * 1024.0);
    let cache = runner.renderer().texture_cache_stats();
    let summary = runner.timing_summary();
    runner.finish()?;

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
    println!("{summary}");
    Ok(final_pixels)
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
