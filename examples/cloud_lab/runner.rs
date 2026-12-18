use crate::{
    Result,
    forms::Family,
    lighting::Rig,
    scene::{self, Studio},
    showcase_cli, showcase_verify,
};
use nara::{
    prelude::*,
    render_wgpu::{GpuContext, GpuProfilerConfig, OffscreenRunnerConfig, write_rgba8_png},
};
use std::{fs, path::PathBuf, time::Duration};

pub const WARMUP: u64 = 8;

fn run(
    gpu: GpuContext,
    extent: Extent2d,
    studio: Studio,
    frames: u64,
    capture: bool,
) -> Result<Vec<u8>> {
    let info = gpu.adapter().get_info();
    let timeout = showcase_verify::submission_timeout(info.device_type, Duration::from_secs(30));
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::offscreen())?;
    app.init_resource::<GpuProfilerConfig>()?;
    app.world_mut()?
        .resource_mut::<GpuProfilerConfig>()
        .scope_profiling = true;
    let config = OffscreenRunnerConfig {
        warmup_frames: WARMUP,
        assert_zero_steady_allocations: true,
        diagnostics: true,
        gpu_timeout: timeout,
        readback_timeout: timeout,
        ..Default::default()
    };
    let mut builder = OffscreenRunner::builder(gpu, app, extent, config)?;
    let target = RenderTarget::Image(builder.primary_image().image());
    scene::setup(builder.app_mut(), target, studio, false)?;
    let mut runner = builder.start()?;
    let output = runner.step_frames(frames, Duration::from_millis(16))?;
    let pixels = if capture {
        runner.readback_primary(&output)?
    } else {
        Vec::new()
    };
    drop(output);
    println!(
        "{} {:?} | {}x{} | {} frames",
        info.name, info.backend, extent.width, extent.height, frames
    );
    println!("{}", runner.timing_summary());
    if let Some(scopes) = runner.renderer().latest_gpu_scope_timings() {
        for scope in scopes.flat() {
            if scope.label.starts_with("nara.cloud_lab.")
                && let Some(elapsed) = scope.gpu_duration
            {
                println!("  last sample / {} {elapsed:?}", scope.label);
            }
        }
    }
    runner.finish()?;
    Ok(pixels)
}

pub fn bench(extent: Extent2d, frames: u32) -> Result {
    let count = showcase_cli::benchmark_frame_count(WARMUP, frames)?;
    run(
        OffscreenRunner::request_gpu(None, None)?,
        extent,
        Studio::default(),
        count,
        false,
    )?;
    Ok(())
}

#[test]
#[ignore = "requires a native GPU and CLOUD_LAB_HUD_CAPTURE"]
fn capture_studio() -> Result {
    let path =
        PathBuf::from(std::env::var_os("CLOUD_LAB_HUD_CAPTURE").ok_or("missing output path")?);
    let extent = Extent2d::new(1280, 720).unwrap();
    let (gpu, config) = showcase_verify::request_offscreen()?;
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::offscreen())?;
    let mut builder = OffscreenRunner::builder(gpu, app, extent, config)?;
    let target = RenderTarget::Image(builder.primary_image().image());
    scene::setup(builder.app_mut(), target, Studio::default(), true)?;
    let mut runner = builder.start()?;
    let output = runner.step_frames(16, Duration::from_millis(16))?;
    let pixels = runner.readback_primary(&output)?;
    write_rgba8_png(&path, extent.width, extent.height, &pixels)?;
    drop(output);
    // Exercise the compiled button's hit box and action through the mounted document.
    runner.runtime_mut().apply_command(|world: &mut World| {
        use nara::ui::core::{InputEvent, PointerButton, PointerId};
        let id = world.query::<&UiOverlay>().single(world).unwrap().id();
        let mut ui = world.non_send_mut::<Ui>();
        let mut document = ui.document_mut(id).unwrap();
        let tree = document.tree();
        let sea = tree.find_by_key(document.root(), "sea").unwrap();
        let bounds = tree.visual_bounds(sea).unwrap();
        let point = [
            bounds.x + bounds.width * 0.5,
            bounds.y + bounds.height * 0.5,
        ];
        document.dispatch(InputEvent::PointerDown {
            id: PointerId::Mouse,
            point,
            button: PointerButton::Primary,
        });
        document.dispatch(InputEvent::PointerUp {
            id: PointerId::Mouse,
            point,
            button: PointerButton::Primary,
        });
    })?;
    runner.step_frames(3, Duration::from_millis(16))?;
    assert_eq!(
        runner.runtime_mut().world().resource::<Studio>().family,
        Family::Sea
    );
    runner.finish()?;
    Ok(())
}

// Reuse one device, view and history pair across edits. This also checks that
// switching presets and inspection modes keeps the steady allocation budget.
#[test]
#[ignore = "requires a native GPU and CLOUD_LAB_REVIEW_DIR"]
fn review_presets() -> Result {
    let dir =
        PathBuf::from(std::env::var_os("CLOUD_LAB_REVIEW_DIR").ok_or("missing review directory")?);
    fs::create_dir_all(&dir)?;
    let extent = Extent2d::new(640, 360).unwrap();
    let (gpu, mut config) = showcase_verify::request_offscreen()?;
    config.warmup_frames = WARMUP;
    config.assert_zero_steady_allocations = true;
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::offscreen())?;
    let mut builder = OffscreenRunner::builder(gpu, app, extent, config)?;
    let target = RenderTarget::Image(builder.primary_image().image());
    scene::setup(builder.app_mut(), target, Studio::default(), false)?;
    let mut runner = builder.start()?;
    let mut previous = Vec::new();
    let families = Family::ALL
        .into_iter()
        .zip(Rig::ALL.into_iter().cycle())
        .map(|(family, rig)| Studio::new(family, rig));
    let inspections = (1..=6).map(|stage| {
        let mut state = Studio::default();
        state.stage = stage;
        state.slice = stage == 2;
        state
    });
    for mut state in families.chain(inspections) {
        state.paused = true;
        runner
            .runtime_mut()
            .apply_command(move |world: &mut World| {
                *world.resource_mut::<Studio>() = state;
            })?;
        let output = runner.step_frames(12, Duration::from_millis(16))?;
        let pixels = runner.readback_primary(&output)?;
        assert!(
            pixels != previous,
            "stale history at {:?} / {}",
            state.family,
            state.stage
        );
        let path = dir.join(format!("{:?}-{:02}.png", state.family, state.stage));
        write_rgba8_png(&path, extent.width, extent.height, &pixels)?;
        previous = pixels;
    }
    runner.finish()?;
    Ok(())
}

#[test]
#[ignore = "requires a native GPU"]
fn occluded_sun_does_not_bleed_through_cloud_core() -> Result {
    let extent = Extent2d::new(640, 360).unwrap();
    let gpu = OffscreenRunner::request_gpu(None, None)?;
    let mut studio = Studio::new(Family::Cumulus, Rig::Gold);
    studio.paused = true;
    // Place the sun directly behind the center of the opaque cloud core (mu = 1.0 at viewport center).
    studio.sun = studio.angles;
    let pixels = run(gpu, extent, studio, 12, true)?;
    if let Ok(path) = std::env::var("CLOUD_LAB_OCCLUDED_SUN_CAPTURE") {
        write_rgba8_png(path, extent.width, extent.height, &pixels)?;
    }
    let cx = extent.width as usize / 2;
    let cy = extent.height as usize / 2;
    let mut center_max = 0u8;
    for dy in -6isize..=6 {
        for dx in -6isize..=6 {
            let i = (((cy as isize + dy) as usize) * extent.width as usize
                + (cx as isize + dx) as usize)
                * 4;
            center_max = center_max
                .max(pixels[i])
                .max(pixels[i + 1])
                .max(pixels[i + 2]);
        }
    }
    assert!(
        center_max < 180,
        "opaque cloud core leaked the occluded sun disc at center (max channel = {center_max})"
    );
    Ok(())
}

pub fn verify(dir: Option<PathBuf>) -> Result {
    if let Some(path) = &dir {
        fs::create_dir_all(path)?;
    }
    let extent = Extent2d::new(1280, 720).expect("720p");
    let gpu = OffscreenRunner::request_gpu(None, None)?;
    let mut prior = Vec::new();
    for (name, family, rig, compare) in [
        (
            "cloud_lab_cumulus_gold.png",
            Family::Cumulus,
            Rig::Gold,
            false,
        ),
        (
            "cloud_lab_supercell_storm.png",
            Family::Supercell,
            Rig::Storm,
            false,
        ),
        ("cloud_lab_sea_dawn.png", Family::Sea, Rig::Dawn, false),
        (
            "cloud_lab_inspect_split.png",
            Family::Cumulus,
            Rig::Alpine,
            true,
        ),
    ] {
        println!("Verifying {name}");
        let mut studio = Studio::new(family, rig);
        studio.paused = true;
        studio.compare = compare;
        let frames =
            if gpu.adapter().get_info().device_type == nara::render_wgpu::wgpu::DeviceType::Cpu {
                WARMUP + 2
            } else {
                24
            };
        let pixels = run(gpu.clone(), extent, studio, frames, true)?;
        if pixels.len() != 1280 * 720 * 4 {
            return Err("unexpected capture extent".into());
        }
        richness(&pixels, &prior)?;
        if let Some(path) = &dir {
            write_rgba8_png(path.join(name), extent.width, extent.height, &pixels)?;
        }
        prior.push(pixels);
    }
    println!("All four captures passed with zero steady buffer and texture allocations.");
    Ok(())
}

// Percentiles reject isolated hot pixels. Compare all frame pairs in RGB.
fn richness(pixels: &[u8], prior: &[Vec<u8>]) -> Result {
    let mut hist = [0usize; 256];
    let mut chroma = 0usize;
    for &[r, g, b, _] in pixels.as_chunks::<4>().0 {
        hist[(54 * r as usize + 183 * g as usize + 19 * b as usize) / 256] += 1;
        chroma += (r.max(g).max(b) - r.min(g).min(b)) as usize;
    }
    let count = pixels.len() / 4;
    let percentile = |p: usize| {
        let mut sum = 0;
        hist.iter()
            .position(|n| {
                sum += n;
                sum > count * p / 100
            })
            .unwrap_or(0)
    };
    let (low, high) = (percentile(3), percentile(97));
    println!(
        "Luma p03..p97 = {low}..{high}, mean chroma = {}",
        chroma / count
    );
    if high < 110 || high - low < 55 || chroma < 12 * count {
        return Err("insufficient brightness, contrast or color".into());
    }
    for other in prior {
        let diff: usize = pixels
            .iter()
            .zip(other)
            .map(|(a, b)| a.abs_diff(*b) as usize)
            .sum();
        if diff < 3 * count * 12 {
            return Err("captures too similar".into());
        }
    }
    Ok(())
}
