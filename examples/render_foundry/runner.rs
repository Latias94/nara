//! Headless GPU verification (`--verify`) and per-pass benchmark (`--bench`) harness with
//! a zero-dependency RGBA PNG writer for visual inspection.

use std::{
    collections::BTreeMap,
    error::Error,
    fs,
    path::{Path, PathBuf},
    sync::mpsc,
    time::{Duration, Instant},
};

use nara::{
    prelude::*,
    render_core::{
        Extent2d, ExtractedViews, RenderFrameBuilder, RenderFrameTarget, RenderImage2d,
        RenderImagePacket, RenderTarget, ViewDimension,
    },
    render_wgpu::{
        GpuContext, RenderDiagnostics, RenderFrameOutput, RenderPassRegistry, RenderReport,
        Renderer, WgpuImageOutput, wgpu,
    },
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
            write_rgba_png(
                &path,
                capture.extent.width,
                capture.extent.height,
                &capture.pixels,
            )?;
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

    let handles = setup_foundry(
        &mut app,
        RenderTarget::Image(main_packet.image()),
        custom_pipeline,
        false,
    )?;

    *renderer.passes_mut() = app
        .world_mut()?
        .remove_non_send::<RenderPassRegistry>()
        .ok_or("missing RenderPassRegistry")?;
    if let Some(inventory) = &handles.prewarm {
        let pass = renderer
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(ViewDimension::ThreeD)
            .ok_or("missing stock 3D view pass")?;
        let counts = inventory.prewarm(&context, pass)?;
        app.world_mut()?
            .resource_mut::<FoundryHudState>()
            .report_prewarm(counts);
    }

    let mut runtime = RuntimeInstance::start(app)?;
    let mut cpu_samples = Vec::new();
    let mut gpu_samples = Vec::new();
    let mut pass_samples: BTreeMap<String, Vec<Duration>> = BTreeMap::new();
    let mut pass_order: Vec<String> = Vec::new();
    let mut last_draws = 0usize;
    let mut last_instances = 0usize;
    let mut main = None;
    let mut rtt = None;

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
            verify_graph(
                &renderer,
                &output.report,
                main_packet,
                handles.rtt_packet,
                custom_pipeline,
            )?;
            for (packet, image) in &output.images {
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
                let extent = packet.extent();
                let pixels = read_image(&context, image, extent)?;
                *slot = Some(Capture { extent, pixels });
            }
        }

        context.device().poll(wgpu::PollType::Wait {
            submission_index: Some(output.report.submission),
            timeout: Some(Duration::from_secs(10)),
        })?;
        renderer.poll_gpu()?;

        if is_steady {
            if let Some(timing) = renderer.latest_gpu_timing() {
                gpu_samples.push(timing.duration);
            }
            if let Some(pass_timings) = renderer.latest_gpu_pass_timings() {
                for p in pass_timings.passes.iter() {
                    if let Some(duration) = p.duration {
                        let target_tag =
                            if p.target == RenderTarget::Image(handles.rtt_packet.image()) {
                                "rtt"
                            } else {
                                "main"
                            };
                        let key = format!("{target_tag}:{}", p.id.0);
                        if !pass_samples.contains_key(&key) {
                            pass_order.push(key.clone());
                        }
                        pass_samples.entry(key).or_default().push(duration);
                    }
                }
            }
        }
    }

    if !custom_pipeline {
        let pass = renderer
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(ViewDimension::ThreeD)
            .ok_or("missing stock 3D view pass")?;
        let world = runtime.world();
        let mut materials = world
            .try_query_filtered::<(Entity, &Name), nara::ecs::With<Material3d>>()
            .ok_or("missing Foundry WESL materials")?;
        for (entity, name) in materials.iter(world) {
            if let Some(error) = pass.material_pipeline_error(entity) {
                return Err(format!("{}: {error}", name.as_str()).into());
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
                println!("  {key:<34} {}", format_stats(samples));
            }
        }
    }

    Ok((main, rtt))
}

fn verify_graph(
    renderer: &Renderer,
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
    let mut diagnostics = RenderDiagnostics::default();
    diagnostics.set_enabled(true);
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
        let rendered = report
            .presented_packet(RenderFrameTarget::Image(packet))
            .ok_or("missing Foundry render target in the final frame")?;
        diagnostics.presented(renderer, rendered, report);
        let frame = diagnostics
            .latest_frame()
            .ok_or("missing Foundry render graph diagnostics")?;
        let mut recorded = frame.passes.iter();
        for &required in passes {
            if !recorded.any(|pass| pass.0 == required) {
                return Err(format!(
                    "{:?}: expected ordered pass {required} in {:?}",
                    frame.target, frame.passes
                )
                .into());
            }
        }
    }
    Ok(())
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

fn read_image(
    context: &GpuContext,
    output: &WgpuImageOutput,
    extent: Extent2d,
) -> Result<Vec<[u8; 4]>, Box<dyn Error>> {
    let texture = output
        .native_texture()
        .ok_or("GPU device lost during readback")?;
    let stride = (extent.width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    let buffer = context.device().create_buffer(&wgpu::BufferDescriptor {
        label: Some("foundry.readback"),
        size: u64::from(stride) * u64::from(extent.height),
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let mut encoder = context.device().create_command_encoder(&Default::default());
    encoder.copy_texture_to_buffer(
        texture.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(stride),
                rows_per_image: None,
            },
        },
        wgpu::Extent3d {
            width: extent.width,
            height: extent.height,
            depth_or_array_layers: 1,
        },
    );
    let submission = context.queue().submit([encoder.finish()]);
    let (tx, rx) = mpsc::channel();
    buffer.slice(..).map_async(wgpu::MapMode::Read, move |res| {
        let _ = tx.send(res);
    });
    context.device().poll(wgpu::PollType::Wait {
        submission_index: Some(submission),
        timeout: Some(Duration::from_secs(10)),
    })?;
    rx.recv_timeout(Duration::from_secs(10))??;
    let mapped = buffer.slice(..).get_mapped_range()?;
    let pixels = mapped
        .chunks_exact(stride as usize)
        .flat_map(|row| row[..extent.width as usize * 4].chunks_exact(4))
        .map(|px| [px[0], px[1], px[2], px[3]])
        .collect();
    drop(mapped);
    buffer.unmap();
    Ok(pixels)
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

/// Minimal zero-dependency RGBA8 PNG encoder using uncompressed zlib stored blocks.
fn write_rgba_png(
    path: &Path,
    width: u32,
    height: u32,
    pixels: &[[u8; 4]],
) -> Result<(), Box<dyn Error>> {
    let row_bytes = (width as usize) * 4;
    let mut raw = Vec::with_capacity((row_bytes + 1) * height as usize);
    for row in pixels.chunks_exact(width as usize) {
        raw.push(0); // PNG filter type 0 (None)
        for px in row {
            raw.extend_from_slice(px);
        }
    }

    // Wrap raw scanlines in a valid zlib stream of uncompressed deflate stored blocks.
    let mut zlib = Vec::with_capacity(raw.len() + (raw.len() / 65_535 + 1) * 5 + 6);
    zlib.extend_from_slice(&[0x78, 0x01]); // CMF/FLG (deflate, fastest)
    let mut offset = 0;
    while offset < raw.len() {
        let len = (raw.len() - offset).min(65_535);
        let is_final = u8::from(offset + len == raw.len());
        zlib.push(is_final);
        let l16 = len as u16;
        zlib.extend_from_slice(&l16.to_le_bytes());
        zlib.extend_from_slice(&(!l16).to_le_bytes());
        zlib.extend_from_slice(&raw[offset..offset + len]);
        offset += len;
    }
    let adler = adler32(&raw);
    zlib.extend_from_slice(&adler.to_be_bytes());

    let mut png = Vec::with_capacity(zlib.len() + 64);
    png.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);

    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8; // bit depth
    ihdr[9] = 6; // RGBA
    write_png_chunk(&mut png, b"IHDR", &ihdr);
    write_png_chunk(&mut png, b"IDAT", &zlib);
    write_png_chunk(&mut png, b"IEND", &[]);
    fs::write(path, png)?;
    Ok(())
}

fn write_png_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(chunk_type);
    out.extend_from_slice(data);
    let mut crc = crc32_update(0xFFFF_FFFF, chunk_type);
    crc = crc32_update(crc, data) ^ 0xFFFF_FFFF;
    out.extend_from_slice(&crc.to_be_bytes());
}

fn crc32_update(mut crc: u32, data: &[u8]) -> u32 {
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    crc
}

fn adler32(data: &[u8]) -> u32 {
    const MOD: u32 = 65_521;
    let mut a = 1u32;
    let mut b = 0u32;
    for &byte in data {
        a = (a + u32::from(byte)) % MOD;
        b = (b + a) % MOD;
    }
    (b << 16) | a
}
