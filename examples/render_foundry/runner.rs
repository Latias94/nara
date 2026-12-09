//! Headless GPU verification (`--verify`) and per-pass benchmark (`--bench`) harness using
//! the engine's shared RGBA8 readback and PNG writer.

use std::{error::Error, fs, path::PathBuf, time::Duration};

use nara::{
    prelude::*,
    render_core::{RenderFrameTarget, ViewDimension},
    render_wgpu::{OffscreenRunner, OffscreenRunnerConfig, RenderReport, write_rgba8_png},
    render3d::Gpu3dPass,
};

use crate::scene::{FoundryHudState, setup_foundry};

const WARMUP_FRAMES: u64 = 56;

pub fn run_verify(out_dir: Option<PathBuf>) -> Result<(), Box<dyn Error>> {
    let extent = Extent2d::new(1600, 900).expect("valid 900p extent");
    if let Some(dir) = &out_dir {
        fs::create_dir_all(dir)?;
    }

    println!("=== [1/2] Neon Foundry v2 production PBR and live security feed ===");
    let (pbr, rtt) = run_offscreen_session(extent, WARMUP_FRAMES + 8, false, true)?;
    let pbr = pbr.ok_or("missing production PBR capture")?;
    let rtt = rtt.ok_or("missing same-frame RTT security capture")?;

    println!("\n=== [2/2] L4 custom Toon RenderViewPass ===");
    let (custom, _) = run_offscreen_session(extent, WARMUP_FRAMES + 8, true, true)?;
    let custom = custom.ok_or("missing L4 custom Toon capture")?;
    let captures = [
        ("foundry_pbr.png", pbr),
        ("foundry_rtt.png", rtt),
        ("foundry_custom_toon.png", custom),
    ];
    verify_captures(&captures)?;
    if let Some(dir) = &out_dir {
        for (name, capture) in captures {
            let path = dir.join(name);
            let bytes: Vec<u8> = capture.pixels.iter().flatten().copied().collect();
            write_rgba8_png(&path, capture.extent.width, capture.extent.height, &bytes)?;
            println!("Saved screenshot: {}", path.display());
        }
    }

    println!(
        "\nALL FOUNDRY VERIFICATION CHECKS PASSED (steady-state 0 buffer & 0 texture allocations)."
    );
    Ok(())
}

pub fn run_bench(
    extent: Extent2d,
    measured_frames: u64,
    custom_pipeline: bool,
) -> Result<(), Box<dyn Error>> {
    let mode_name = if custom_pipeline {
        "L4 Custom Toon RenderViewPass"
    } else {
        "Neon Foundry v2 Production PBR"
    };
    println!(
        "=== Benchmarking {mode_name} at {}x{} ({measured_frames} steady frames) ===",
        extent.width, extent.height
    );
    let _ = run_offscreen_session(
        extent,
        WARMUP_FRAMES + measured_frames,
        custom_pipeline,
        false,
    )?;
    Ok(())
}

struct Capture {
    extent: Extent2d,
    pixels: Vec<[u8; 4]>,
}

type Captures = (Option<Capture>, Option<Capture>);

fn run_offscreen_session(
    extent: Extent2d,
    total_frames: u64,
    custom_pipeline: bool,
    capture_final_pixels: bool,
) -> Result<Captures, Box<dyn Error>> {
    let gpu = OffscreenRunner::request_gpu(None, None)?;
    let info = gpu.adapter().get_info();
    let mut app = App::new();
    app.add_plugins((DefaultPlugins::headless(), RenderPlugin::default()))?;
    let config = OffscreenRunnerConfig {
        warmup_frames: WARMUP_FRAMES,
        assert_zero_steady_allocations: true,
        gpu_timeout: Duration::from_secs(10),
        diagnostics: true,
        ..Default::default()
    };
    let mut builder = OffscreenRunner::builder(gpu, app, extent, config)?;
    let main_packet = builder.primary_image();
    let handles = setup_foundry(
        builder.app_mut(),
        RenderTarget::Image(main_packet.image()),
        custom_pipeline,
        false,
    )?;

    let mut runner = builder.start_with(|renderer, app| -> Result<(), Box<dyn Error>> {
        if let Some(inventory) = &handles.prewarm {
            let gpu = renderer.context().clone();
            let pass = renderer
                .passes_mut()
                .view_pass_mut::<Gpu3dPass>(ViewDimension::ThreeD)
                .ok_or("missing stock 3D view pass")?;
            let counts = inventory.prewarm(&gpu, pass)?;
            app.world_mut()?
                .resource_mut::<FoundryHudState>()
                .report_prewarm(counts);
        }
        Ok(())
    })?;
    let output = runner.step_frames(total_frames, Duration::from_millis(16))?;
    let target = RenderFrameTarget::Image(main_packet);
    let last_draws = output.report.draw_calls(target);
    let last_instances = output.report.world_instances(target);
    let mut main = None;
    let mut rtt = None;
    if capture_final_pixels {
        verify_graph(
            &output.report,
            main_packet,
            handles.rtt_packet,
            custom_pipeline,
        )?;
        for (packet, _) in &output.images {
            let slot = if packet.image() == main_packet.image() {
                &mut main
            } else if packet.image() == handles.rtt_packet.image() {
                if main.is_some() {
                    return Err("the security feed was rendered after its monitor".into());
                }
                &mut rtt
            } else {
                continue;
            };
            let bytes = runner.readback_target(&output, packet.image())?;
            *slot = Some(Capture {
                extent: packet.extent(),
                pixels: bytes.as_chunks::<4>().0.to_vec(),
            });
        }
    }
    drop(output);

    if !custom_pipeline {
        let world = runner.runtime().world();
        let mut materials = world
            .try_query_filtered::<(Entity, &Name), nara::ecs::With<Material3d>>()
            .ok_or("missing Foundry WESL materials")?;
        let names: Vec<_> = materials
            .iter(world)
            .map(|(entity, name)| (entity, name.clone()))
            .collect();
        let pass = runner
            .renderer_mut()
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(ViewDimension::ThreeD)
            .ok_or("missing stock 3D view pass")?;
        for (entity, name) in names {
            if let Some(error) = pass.material_pipeline_error(entity) {
                return Err(format!("{}: {error}", name.as_str()).into());
            }
        }
    }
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
    Ok((main, rtt))
}

fn verify_graph(
    report: &RenderReport,
    main: RenderImagePacket,
    rtt: RenderImagePacket,
    custom_pipeline: bool,
) -> Result<(), Box<dyn Error>> {
    let required_main: &[&str] = if custom_pipeline {
        &[
            "foundry.toon.main",
            "fret.ui.world",
            "foundry.tactical_edge",
            "fret.ui.screen",
        ]
    } else {
        &[
            "3d.csm",
            "3d.shadow_atlas",
            "3d.depth_prepass",
            "3d.gtao",
            "3d.opaque_sky",
            // With 4× MSAA the decal pass resolves the snapshot before the prism draws.
            "3d.decals",
            "3d.scene_color_opaque",
            "3d.outline_mask",
            "3d.transparent",
            "3d.after_transparent",
            "fret.ui.world",
            "foundry.tactical_edge",
            "foundry.selection_outline",
            "fret.ui.screen",
        ]
    };
    for (packet, passes) in [
        (main, required_main),
        (
            rtt,
            &[
                "3d.depth_prepass",
                "3d.opaque_sky",
                "3d.decals",
                "3d.scene_color_copy",
                "3d.scene_color_opaque",
                "3d.outline_mask",
            ][..],
        ),
    ]
    .into_iter()
    .take(if custom_pipeline { 1 } else { 2 })
    {
        let target = RenderFrameTarget::Image(packet);
        if !report.includes_target(target) {
            return Err("missing Foundry render target in the final frame".into());
        }
        let pass_ids = report.pass_ids(target);
        let mut recorded = pass_ids.iter();
        for &required in passes {
            if !recorded.any(|pass| pass.0 == required) {
                return Err(format!(
                    "{:?}: expected ordered pass {required} in {pass_ids:?}",
                    target.logical_id(),
                )
                .into());
            }
        }
    }
    Ok(())
}

fn verify_captures(captures: &[(&str, Capture)]) -> Result<(), Box<dyn Error>> {
    // Compare a normalized grid so an identical view at another resolution also fails.
    const GRID: u32 = 32;
    let mut fingerprints: Vec<(&str, Vec<[u8; 4]>)> = Vec::new();
    for (name, capture) in captures {
        verify_visual_richness(name, capture)?;
        let sample = (0..GRID)
            .flat_map(|y| (0..GRID).map(move |x| (x, y)))
            .map(|(x, y)| {
                let x = (2 * x + 1) * capture.extent.width / (2 * GRID);
                let y = (2 * y + 1) * capture.extent.height / (2 * GRID);
                capture.pixels[(y * capture.extent.width + x) as usize]
            })
            .collect::<Vec<_>>();
        for (other, previous) in &fingerprints {
            let difference: u32 = sample
                .iter()
                .zip(previous)
                .map(|(a, b)| (0..3).map(|c| u32::from(a[c].abs_diff(b[c]))).sum::<u32>())
                .sum();
            if difference < GRID * GRID * 3 * 5 {
                return Err(format!("{name} and {other} look unexpectedly similar").into());
            }
        }
        fingerprints.push((name, sample));
    }
    Ok(())
}

fn verify_visual_richness(label: &str, capture: &Capture) -> Result<(), Box<dyn Error>> {
    let pixels = &capture.pixels;
    if pixels.len() != capture.extent.width as usize * capture.extent.height as usize {
        return Err(format!("{label}: incomplete pixel buffer").into());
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
