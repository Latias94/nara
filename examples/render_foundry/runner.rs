//! Headless GPU verification (`--verify`) and per-pass benchmark (`--bench`) harness using
//! the engine's shared RGBA8 readback and PNG writer.

use std::{error::Error, fs, path::Path, time::Duration};

use nara::{
    prelude::*,
    render_core::{RenderFrameTarget, ViewDimension, graph::PassId},
    render_wgpu::{OffscreenRunner, OffscreenRunnerConfig, RenderReport, write_rgba8_png},
    render3d::Gpu3dPass,
};

use crate::{
    gallery::{Gallery, material},
    scene::{FoundryHudState, setup_foundry},
};

const WARMUP_FRAMES: u64 = 56;
const STEADY_FRAMES: u64 = 8;

pub fn run_verify(out_dir: Option<&Path>) -> Result<(), Box<dyn Error>> {
    let extent = Extent2d::new(1280, 720).expect("valid 720p extent");
    if let Some(dir) = out_dir {
        fs::create_dir_all(dir)?;
    }

    println!("=== [1/2] Neon Foundry v2 production PBR and live security feed ===");
    let captures = run_offscreen_session(extent, STEADY_FRAMES, false, Mode::Verify(out_dir))?;

    println!("\n=== [2/2] L4 custom Toon RenderViewPass ===");
    let custom = run_offscreen_session(extent, STEADY_FRAMES, true, Mode::Verify(out_dir))?;
    verify_captures([&captures[0], &captures[1], &custom[0]])?;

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
    run_offscreen_session(extent, measured_frames, custom_pipeline, Mode::Bench)?;
    Ok(())
}

struct Capture {
    extent: Extent2d,
    pixels: Vec<[u8; 4]>,
}

type Captures = Vec<(&'static str, Capture)>;

enum Mode<'a> {
    Verify(Option<&'a Path>),
    Bench,
}

fn run_offscreen_session(
    extent: Extent2d,
    measured_frames: u64,
    custom_pipeline: bool,
    mode: Mode<'_>,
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
    let total_frames = WARMUP_FRAMES
        .checked_add(measured_frames)
        .ok_or("frame count overflows with warmup")?;
    let mut output = runner.step_frames(total_frames, Duration::from_millis(16))?;
    if matches!(mode, Mode::Verify(_)) && handles.gallery.is_some() {
        drop(output);
        output = runner.step_frames(16, Duration::ZERO)?;
    }
    let target = RenderFrameTarget::Image(main_packet);
    let last_draws = output.report.draw_calls(target);
    let last_instances = output.report.world_instances(target);
    let mut captures = Vec::new();
    if let Mode::Verify(out_dir) = mode {
        verify_graph(
            &output.report,
            main_packet,
            handles.rtt_packet,
            custom_pipeline,
        )?;
        let name = if custom_pipeline {
            "foundry_custom_toon.png"
        } else {
            "foundry_pbr.png"
        };
        captures.push((name, capture(&runner, &output, main_packet)?));
        if !custom_pipeline {
            if !matches!(output.images.as_slice(), [(first, _), (second, _)]
                if *first == handles.rtt_packet && *second == main_packet)
            {
                return Err("expected the security feed to render before its monitor".into());
            }
            captures.push((
                "foundry_rtt.png",
                capture(&runner, &output, handles.rtt_packet)?,
            ));
        }
        for (name, capture) in &captures {
            save_capture(out_dir, name, capture)?;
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
    if let Mode::Verify(out_dir) = mode {
        let (Some(cpu), Some(gpu)) = (summary.cpu, summary.gpu) else {
            return Err("missing steady Foundry timings".into());
        };
        println!(
            "Steady frames: {} | CPU p95 {:.3} ms | GPU p95 {:.3} ms | 0 buffers / 0 textures",
            cpu.samples,
            cpu.p95.as_secs_f64() * 1_000.0,
            gpu.p95.as_secs_f64() * 1_000.0
        );
        if let Some(gallery) = handles.gallery {
            verify_gallery(
                &mut runner,
                main_packet,
                &captures[0].1,
                &gallery,
                last_instances,
                out_dir,
            )?;
        }
    } else {
        println!("{summary}");
    }
    runner.finish()?;
    Ok(captures)
}

fn capture(
    runner: &OffscreenRunner,
    frame: &nara::render_wgpu::RenderFrameOutput,
    image: RenderImagePacket,
) -> Result<Capture, Box<dyn Error>> {
    let bytes = runner.readback_target(frame, image.image())?;
    Ok(Capture {
        extent: image.extent(),
        pixels: bytes.as_chunks::<4>().0.to_vec(),
    })
}

fn save_capture(
    out_dir: Option<&Path>,
    name: &str,
    capture: &Capture,
) -> Result<(), Box<dyn Error>> {
    if let Some(dir) = out_dir {
        let path = dir.join(name);
        write_rgba8_png(
            &path,
            capture.extent.width,
            capture.extent.height,
            capture.pixels.as_flattened(),
        )?;
        println!("Saved screenshot: {}", path.display());
    }
    Ok(())
}

fn set_component<C: Component>(
    runner: &mut OffscreenRunner,
    entity: Entity,
    value: C,
) -> Result<(), Box<dyn Error>> {
    let outcome = runner.runtime_mut().with_driver_scope(|scope| {
        scope.with_world_mut(|world| {
            world.entity_mut(entity).insert(value);
        })
    })?;
    if let Some(fault) = outcome.post_operation_fault {
        return Err(nara::app::RuntimeScopeError::Faulted { fault }.into());
    }
    Ok(())
}

fn variant<C: Component + Clone>(
    runner: &mut OffscreenRunner,
    image: RenderImagePacket,
    entity: Entity,
    edit: impl FnOnce(C) -> Result<C, Box<dyn Error>>,
) -> Result<(Capture, usize), Box<dyn Error>> {
    let original = runner
        .runtime()
        .world()
        .get::<C>(entity)
        .ok_or("missing gallery component for comparison")?
        .clone();
    set_component(runner, entity, edit(original.clone())?)?;
    const WARMUP: u64 = 16;
    runner.warm_up_again(WARMUP);
    let output = runner.step_frames(WARMUP + STEADY_FRAMES, Duration::ZERO)?;
    let pixels = capture(runner, &output, image)?;
    let instances = output
        .report
        .world_instances(RenderFrameTarget::Image(image));
    drop(output);
    set_component(runner, entity, original)?;
    runner.warm_up_again(WARMUP);
    runner.step_frames(WARMUP, Duration::ZERO)?;
    Ok((pixels, instances))
}

fn verify_gallery(
    runner: &mut OffscreenRunner,
    image: RenderImagePacket,
    reference: &Capture,
    gallery: &Gallery,
    rendered_instances: usize,
    out_dir: Option<&Path>,
) -> Result<(), Box<dyn Error>> {
    let instance_count = runner
        .runtime()
        .world()
        .get::<MultiMesh3d>(gallery.floor)
        .ok_or("missing gallery MultiMesh3d")?
        .visible_instances()
        .len();
    let (uninstanced, remaining) =
        variant(runner, image, gallery.floor, |mut mesh: MultiMesh3d| {
            mesh.visible_count = Some(0);
            Ok(mesh)
        })?;
    let drawn_tiles = rendered_instances.saturating_sub(remaining);
    if instance_count < 128 || !(128..=instance_count).contains(&drawn_tiles) {
        return Err(format!(
            "gallery MultiMesh3d authored {instance_count}, drew {drawn_tiles} tiles"
        )
        .into());
    }
    println!(
        "MultiMesh3d: {instance_count} tiles on one entity, {drawn_tiles} recorded in the main view"
    );

    let (no_ssr, _) = variant(
        runner,
        image,
        gallery.camera,
        |mut settings: SsrSettings| {
            settings.intensity = 0.0;
            Ok(settings)
        },
    )?;
    let (no_refraction, _) = variant(runner, image, gallery.crystal, |glass: StandardMaterial| {
        let mut descriptor = glass.0.descriptor().clone();
        descriptor.ior = 1.0;
        material(descriptor)
    })?;
    let (no_absorption, _) = variant(runner, image, gallery.crystal, |glass: StandardMaterial| {
        let mut descriptor = glass.0.descriptor().clone();
        descriptor.attenuation_distance = f32::INFINITY;
        material(descriptor)
    })?;
    let (no_fog, _) = variant(
        runner,
        image,
        gallery.atmosphere,
        |mut fog: VolumetricFog3d| {
            fog.extinction_scale = 0.0;
            Ok(fog)
        },
    )?;
    let (no_shaft, _) = variant(runner, image, gallery.shaft, |mut volume: FogVolume3d| {
        volume.density = 0.0;
        Ok(volume)
    })?;
    let (no_cookie, _) = variant(runner, image, gallery.gobo, |mut cookie: LightCookie3d| {
        cookie.intensity = 0.0;
        Ok(cookie)
    })?;
    let (no_softbox, _) = variant(runner, image, gallery.softbox, |mut light: AreaLight3d| {
        light.intensity = 0.0;
        Ok(light)
    })?;
    for (name, variant) in [
        ("foundry_ssr_off.png", &no_ssr),
        ("foundry_refraction_off.png", &no_refraction),
        ("foundry_fog_off.png", &no_fog),
        ("foundry_shaft_off.png", &no_shaft),
        ("foundry_cookie_off.png", &no_cookie),
        ("foundry_softbox_off.png", &no_softbox),
    ] {
        save_capture(out_dir, name, variant)?;
    }
    for (effect, variant, bounds, minimum_mae, minimum_changed) in [
        (
            "Obsidian tiles",
            &uninstanced,
            [420, 560, 865, 711],
            1.0,
            500,
        ),
        ("SSR on the floor", &no_ssr, [420, 560, 865, 711], 0.55, 100),
        (
            "Crystal refraction (IOR 1.51 vs 1.0)",
            &no_refraction,
            [680, 305, 850, 561],
            1.0,
            500,
        ),
        (
            "Crystal Beer–Lambert absorption",
            &no_absorption,
            [680, 305, 850, 561],
            0.45,
            200,
        ),
        (
            "Froxel atmosphere",
            &no_fog,
            [235, 135, 630, 570],
            0.65,
            400,
        ),
        (
            "Local volumetric shaft",
            &no_shaft,
            [235, 135, 630, 570],
            0.24,
            200,
        ),
        (
            "Clerestory gobo",
            &no_cookie,
            [235, 550, 645, 718],
            0.55,
            200,
        ),
        (
            "Rectangular softbox",
            &no_softbox,
            [850, 490, 1059, 613],
            0.50,
            200,
        ),
    ] {
        verify_feature_delta(
            effect,
            reference,
            variant,
            bounds,
            minimum_mae,
            minimum_changed,
        )?;
    }
    println!("Feature controls: {STEADY_FRAMES} steady frames each, 0 buffers / 0 textures");
    Ok(())
}

fn verify_feature_delta(
    label: &str,
    reference: &Capture,
    variant: &Capture,
    [left, top, right, bottom]: [usize; 4],
    minimum_mae: f64,
    minimum_changed: usize,
) -> Result<(), Box<dyn Error>> {
    let width = reference.extent.width as usize;
    let mut sum = 0u64;
    let mut changed = 0;
    for row in top..bottom {
        for column in left..right {
            let index = row * width + column;
            let delta = std::array::from_fn::<_, 3, _>(|channel| {
                reference.pixels[index][channel].abs_diff(variant.pixels[index][channel])
            });
            sum += delta.into_iter().map(u64::from).sum::<u64>();
            changed += usize::from(delta.into_iter().any(|channel| channel > 8));
        }
    }
    let mae = sum as f64 / (3 * (right - left) * (bottom - top)) as f64;
    println!("{label}: RGB MAE {mae:.4}/255, {changed} pixels above 8 LSB");
    if mae < minimum_mae || changed < minimum_changed {
        return Err(format!("{label}: not visible in the staged gallery").into());
    }
    Ok(())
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
            "3d.opaque_composite",
            "3d.scene_color_mips",
            "3d.outline_mask",
            "3d.after_transparent",
            "fret.ui.world",
            "foundry.tactical_edge",
            "foundry.selection_outline",
            "fret.ui.screen",
        ]
    };
    if !custom_pipeline {
        let main = RenderFrameTarget::Image(main);
        if !report.pass_ids(main).contains(&PassId("nara.3d.ssr")) {
            return Err(format!(
                "Foundry main view did not record SSR: {:?}",
                report.pass_ids(main)
            )
            .into());
        }
    }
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

fn verify_captures(captures: [&(&str, Capture); 3]) -> Result<(), Box<dyn Error>> {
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
