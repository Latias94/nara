use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

use anyhow::{Context as _, Result, bail};
use fret_core::behaviors::KeepLifecycle;
use fret_host::{HostConfig, HostSession};
use nara_editor::{
    app::{DEFAULT_WINDOW_SIZE, EditorApp, EditorSurfaces},
    blueprints::{compile_editor_blueprint, editor_text_cache, with_workbench_stack},
    docking::{self, ASSETS, CONSOLE, HIERARCHY, INSPECTOR},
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
}

fn parse_args() -> Result<CliOptions> {
    let mut project = None;
    let mut trusted = false;
    let mut verify = false;
    let mut capture_screenshot = None;
    let mut capture_frames = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--project" => {
                let path = args.next().context("--project requires a directory path")?;
                project = Some(PathBuf::from(path));
            }
            "--trusted" => trusted = true,
            "--verify" => verify = true,
            "--capture-screenshot" => {
                let path = args
                    .next()
                    .context("--capture-screenshot requires an output directory")?;
                capture_screenshot = Some(PathBuf::from(path));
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
                    "Usage: nara_editor [--project <dir>] [--trusted] [--verify] [--capture-screenshot <dir>] [--capture-frames <n>]"
                );
                std::process::exit(0);
            }
            other => bail!("Unknown argument '{other}'"),
        }
    }
    if (verify || capture_frames.is_some()) && project.is_none() {
        bail!("--verify and --capture-frames require --project <dir>");
    }
    Ok(CliOptions {
        project,
        trusted,
        verify,
        capture_screenshot,
        capture_frames,
    })
}

fn main() -> Result<()> {
    let cli = parse_args()?;
    // Run HostSession::run on the OS main thread (required on macOS AppKit / winit).
    run_editor(cli)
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

    let EditorSurfaces {
        scene,
        hierarchy,
        inspector,
        assets,
        console,
    } = surfaces;

    let mut host_config = HostConfig::new(
        "Nara Editor",
        DEFAULT_WINDOW_SIZE[0],
        DEFAULT_WINDOW_SIZE[1],
    );
    host_config.min_size = Some([960, 620]);

    let mut host = HostSession::with_gpu(host_config, scene, gpu_config)
        .map_err(|error| anyhow::anyhow!("Could not initialize Fret HostSession: {error}"))?;
    *host.text_cache_mut() = text;

    for (pane_id, surface, name) in [
        (HIERARCHY, hierarchy, "Hierarchy"),
        (INSPECTOR, inspector, "Inspector"),
        (ASSETS, assets, "Assets"),
        (CONSOLE, console, "Console"),
    ] {
        if !host.add_tab(pane_id, surface, KeepLifecycle::Keep) {
            bail!("Could not register the {name} dock pane");
        }
    }

    let saved_layout = if !cli.verify {
        cli.project.as_deref().and_then(|dir| {
            docking::load_layout_bytes(&docking::layout_path(dir))
                .ok()
                .flatten()
        })
    } else {
        None
    };

    let (items, warning) = docking::install_workspace(&mut host, saved_layout.as_deref())?;
    app.dock_items = Some(items);
    if let Some(warning) = warning {
        app.log_startup_warning(warning);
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
