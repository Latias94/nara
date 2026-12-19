#![forbid(unsafe_code)]

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

use anyhow::{Context as _, Result, bail};
use fret_host::{HostConfig, HostSession};
use nara_editor::{
    app::{DEFAULT_WINDOW_SIZE, EditorApp},
    blueprints::{compile_editor_blueprint, editor_text_cache, with_workbench_stack},
    docking,
    verify::{SharedVerifyOutcome, VerifyConfig},
    viewport::create_shared_gpu,
};
use nara_project::workflow::ProjectTrust;

struct CliOptions {
    project: Option<PathBuf>,
    trusted: bool,
    verify: bool,
    capture_screenshot: Option<PathBuf>,
    capture_frames: Option<u32>,
    tile_scene: Option<String>,
}

fn parse_args(mut args: impl Iterator<Item = String>) -> Result<CliOptions> {
    let mut project = None;
    let mut trusted = false;
    let mut verify = false;
    let mut capture_screenshot = None;
    let mut capture_frames = None;
    let mut tile_scene = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--project" => {
                let path = args.next().context("--project requires a directory path")?;
                project = Some(PathBuf::from(path));
            }
            "--trusted" => trusted = true,
            "--verify" => verify = true,
            "--capture-screenshot" | "--output-dir" => {
                let path = args
                    .next()
                    .context("--capture-screenshot requires an output directory")?;
                capture_screenshot = Some(PathBuf::from(path));
            }
            "--capture-tile-brush" => {
                tile_scene = Some(
                    args.next()
                        .context("--capture-tile-brush requires a scene asset path")?,
                )
            }
            "--capture-frames" => {
                let raw = args
                    .next()
                    .context("--capture-frames requires a positive frame count")?;
                let count: u32 = raw
                    .parse()
                    .with_context(|| format!("Invalid --capture-frames value '{raw}'"))?;
                if count == 0 {
                    bail!("--capture-frames must be at least 1");
                }
                capture_frames = Some(count);
            }
            "--help" | "-h" => {
                println!(
                    "Usage: nara_editor [--trusted] [--project <dir> [--verify] [--output-dir <dir> [--capture-tile-brush <scene>]] [--capture-frames <n>]]"
                );
                std::process::exit(0);
            }
            other => bail!("Unknown argument '{other}'"),
        }
    }
    if project.is_none() && (verify || capture_frames.is_some() || capture_screenshot.is_some()) {
        bail!("--verify, --capture-frames and --capture-screenshot require --project <dir>");
    }
    if tile_scene.is_some() && capture_screenshot.is_none() {
        bail!("--capture-tile-brush requires --capture-screenshot");
    }
    Ok(CliOptions {
        tile_scene,
        project,
        trusted,
        verify,
        capture_screenshot,
        capture_frames,
    })
}

fn main() -> Result<()> {
    let cli = parse_args(std::env::args().skip(1))?;
    // Run HostSession::run on the OS main thread (required on macOS AppKit / winit).
    run_editor(cli)
}

#[test]
fn screenshot_requires_a_project() {
    let args = ["--capture-screenshot", "out"]
        .into_iter()
        .map(String::from);
    let Err(error) = parse_args(args) else {
        panic!("accepted capture without a project")
    };
    assert!(error.to_string().contains("require --project"));
}

fn run_editor(cli: CliOptions) -> Result<()> {
    let trust = if cli.trusted {
        ProjectTrust::Trusted
    } else {
        ProjectTrust::Untrusted
    };
    let verify_config = (cli.verify
        || cli.capture_screenshot.is_some()
        || cli.capture_frames.is_some())
    .then(|| VerifyConfig {
        run_full_verify: cli.verify,
        capture_screenshot_dir: cli.capture_screenshot.clone(),
        capture_frames: cli.capture_frames,
    });

    let blueprint = with_workbench_stack(compile_editor_blueprint)??;
    let mut text = editor_text_cache(true);
    let (gpu_config, instance) = create_shared_gpu()?;
    let gpu_errors = Arc::clone(&gpu_config.errors);
    let verify_outcome: SharedVerifyOutcome = Arc::new(Mutex::new(None));
    let expecting_verify = verify_config.is_some();

    let (mut app, surfaces) = EditorApp::build(
        blueprint,
        &mut text,
        instance,
        gpu_errors,
        cli.project.as_deref(),
        trust,
        verify_config.map(|cfg| (cfg, Arc::clone(&verify_outcome))),
    )?;

    if let Some(scene) = cli.tile_scene {
        app.prepare_tile_capture(&scene)?;
    }
    let mut host_config = HostConfig::new(
        "Nara Editor",
        DEFAULT_WINDOW_SIZE[0],
        DEFAULT_WINDOW_SIZE[1],
    );
    host_config.client_titlebar = true;
    host_config.min_size = Some([960, 620]);

    let mut host =
        surfaces.into_host(|scene| Ok(HostSession::with_gpu(host_config, scene, gpu_config)?))?;
    host = host.with_platform_services(nara_editor::app::platform_services(expecting_verify));
    *host.text_cache_mut() = text;

    let saved_layout = if !cli.verify {
        cli.project.as_deref().and_then(|dir| {
            docking::load_layout_bytes(&docking::layout_path(dir))
                .ok()
                .flatten()
        })
    } else {
        None
    };

    let warning = docking::install_workspace(&mut host, saved_layout.as_deref(), &mut app)?;
    if let Some(warning) = warning {
        app.log_startup_warning(warning);
    }

    if cli.verify {
        app.install_panel_verification(&mut host)?;
    }
    host.run(app)
        .map_err(|error| anyhow::anyhow!("Nara Editor host exited with error: {error}"))?;
    if expecting_verify {
        let outcome = verify_outcome
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        match outcome {
            Some(Ok(())) => {}
            Some(Err(message)) => bail!("{message}"),
            None => bail!("Verification exited without recording an outcome"),
        }
    }
    Ok(())
}
