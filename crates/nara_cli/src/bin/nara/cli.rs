use std::{
    env,
    error::Error,
    ffi::OsString,
    fs,
    io::{self, Write as _},
    path::Path,
    process::ExitCode,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{SyncSender, TrySendError, sync_channel},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use clap_complete::generate;
use serde::Serialize;

#[cfg(feature = "delivery")]
use nara_bake_lighting::bake_project_lighting;
#[cfg(feature = "delivery")]
use nara_cook::delivery::{
    CookOptions, DeliveryError, DeliveryReport, SharedDdcConfig, cook_project_with_options,
    default_importers, export_project_with_shared_ddc,
};
use nara_cook::{
    baked_scene::DeliveryScene,
    cargo::{BuildDiagnostic, BuildError, BuildEvent, BuildRequest, build_interruptible},
    diagnostics::{
        DIAGNOSTICS_SCHEMA_VERSION, Diagnostic, DiagnosticSeverity, FailureKind,
        collect_build_diagnostics, diagnostics_ok,
    },
    process::{OutputLine, OutputStream, ProjectTrust},
    project::{CargoPackage, ProjectCheckError},
    schema::{
        SCHEMA_BINARY, SCHEMA_CACHE_PATH, SchemaCacheError, read_schema_cache,
        refresh_schema_interruptible,
    },
};
#[cfg(feature = "delivery")]
use nara_project::workflow::resolve_export_profile;
#[cfg(feature = "delivery")]
use nara_project::workflow::shot::{capture_project, capture_ui_preview};
use nara_project::workflow::{
    StarterError, StarterTemplate, create_project_with_template,
    inspect::{
        InspectError, inspect_asset, inspect_project, inspect_scene, inspect_schema_example,
        inspect_spatial_digest, inspect_spatial_query, load_spatial_query_spec,
    },
    mcp,
    replay::{ReplayOutcome, compare_logs, run_project},
    verify::verify_project,
};

mod args;
mod check;
mod clean;
mod inspect;
mod render;
mod session;
mod tools;
use args::{Command, Global, InspectTarget, RunOptions};
use nara_project::workflow::asset;
use nara_project::workflow::operation::Execution;
use nara_project::workflow::{catalog, probe};
use render::Report;
use serde_json::{Value, json};
type Outcome = Result<Report, Box<dyn Error>>;

pub(super) fn run() -> ExitCode {
    let input: Vec<_> = env::args_os().skip(1).collect();
    if input.len() == 1 && input[0] == probe::PROBE_WORKER_SUBCOMMAND {
        return match probe::execute_probe_worker_stdio() {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => ExitCode::from(3),
        };
    }
    let mut global = Global::default();
    let mut previous_format = false;
    for arg in input.iter().take_while(|arg| *arg != "--") {
        match arg.to_str() {
            Some("--json" | "--format=json") => global.format = args::Format::Json,
            Some("--format=json-lines") => global.format = args::Format::JsonLines,
            Some("json") if previous_format => global.format = args::Format::Json,
            Some("json-lines") if previous_format => global.format = args::Format::JsonLines,
            _ => (),
        }
        previous_format = arg == "--format";
    }
    let error_format = global.format;
    let mut root = std::path::PathBuf::from(".");
    let mut mutation = false;
    let mut report = match args::parse_with(input, &mut global) {
        Err(args::ParseError::Display(message)) => {
            print!("{message}");
            return ExitCode::SUCCESS;
        }
        Err(args::ParseError::Usage(message)) => {
            global.format = error_format;
            Report::error(FailureKind::Usage, "nara.cli.invalid_arguments", message)
        }
        Err(args::ParseError::Trust(action)) => Report::error(
            FailureKind::Tool,
            "nara.cli.trust_required",
            format!("{action} requires --trusted"),
        ),
        Ok(command) => {
            if let Some(project) = &global.project {
                root.clone_from(project)
            }
            mutation = command.has_receipt();
            if global.verbose {
                eprintln!("Project {}", root.display());
            }
            if let Command::Mcp { project, options } = command {
                return match mcp::serve(&project, &options) {
                    Ok(()) => ExitCode::SUCCESS,
                    Err(error) => {
                        eprintln!("{error}");
                        ExitCode::from(3)
                    }
                };
            }
            execute(command, &global).unwrap_or_else(|error| {
                let (kind, ds) = cli_failure(error.as_ref());
                Report::new(json!({})).with(ds).failed(kind)
            })
        }
    };
    if mutation {
        report
            .execution
            .get_or_insert_with(|| Execution::known(false));
    }
    report
        .emit(&global, &root, &mut io::stdout(), &mut io::stderr())
        .unwrap_or_else(|_| ExitCode::from(3))
}
fn cli_failure(error: &(dyn Error + 'static)) -> (FailureKind, Vec<Diagnostic>) {
    #[cfg(feature = "delivery")]
    if let Some(error) = error.downcast_ref::<DeliveryError>() {
        let diagnostics = vec![Diagnostic::from(error)];
        return (
            FailureKind::from_diagnostics(&diagnostics).unwrap_or(FailureKind::Domain),
            diagnostics,
        );
    }
    if let Some(error @ ProjectCheckError::Read { .. }) = error.downcast_ref::<ProjectCheckError>()
    {
        return (FailureKind::Tool, vec![Diagnostic::from(error)]);
    }
    let diagnostics = if let Some(error) = error.downcast_ref::<InspectError>() {
        error.diagnostics().to_vec()
    } else if let Some(error) = error.downcast_ref::<ProjectCheckError>() {
        vec![Diagnostic::from(error)]
    } else if let Some(error) = error.downcast_ref::<SchemaCacheError>() {
        vec![Diagnostic::from(error)]
    } else if let Some(error) = error.downcast_ref::<BuildError>() {
        vec![Diagnostic::from(error)]
    } else {
        let (kind, code) = match error.downcast_ref::<StarterError>() {
            Some(StarterError::InvalidPackage(_)) => {
                (FailureKind::Usage, "nara.new.invalid_package")
            }
            Some(StarterError::Identity(_) | StarterError::CheckoutIo(_)) => {
                (FailureKind::Tool, "nara.new.io")
            }
            Some(StarterError::Create { source, .. })
                if source.kind() != io::ErrorKind::AlreadyExists =>
            {
                (FailureKind::Tool, "nara.new.io")
            }
            _ if error.is::<io::Error>()
                || matches!(
                    error.downcast_ref::<nara_project::dev_session::replay::ReplayDriveError>(),
                    Some(nara_project::dev_session::replay::ReplayDriveError::Session(_))
                )
                || error.is::<ctrlc::Error>()
                || error.is::<nara_project::workflow::DevSessionError>() =>
            {
                (FailureKind::Tool, "nara.cli.io")
            }
            _ => (FailureKind::Domain, "nara.cli.failed"),
        };
        return (
            kind,
            vec![Diagnostic::error(code, "cli", error.to_string())],
        );
    };
    (
        FailureKind::from_diagnostics(&diagnostics).unwrap_or(FailureKind::Domain),
        diagnostics,
    )
}

fn execute(command: Command, g: &Global) -> Outcome {
    match command {
        Command::Help(schema, help) => Ok(Report::new(schema).text(help)),
        #[cfg(feature = "delivery")]
        Command::ShaderCheck(path) => Ok(asset::shader_check(
            g.project.as_deref().unwrap_or(Path::new(".")),
            &path.to_string_lossy(),
            || false,
        )
        .into()),
        Command::Completions(shell) => {
            let mut command = args::completion_command();
            let mut output = Vec::new();
            generate(shell, &mut command, "nara", &mut output);
            Ok(Report::new(json!({"shell": format!("{shell:?}")}))
                .text(String::from_utf8_lossy(&output).into_owned()))
        }
        Command::New {
            destination,
            package,
            checkout,
            template,
        } => {
            let template_name = match template {
                StarterTemplate::TwoD => "2d",
                StarterTemplate::ThreeD => "3d",
            };
            let mut report = Report::new(json!({"package":package,"template":template_name}));
            report.data["destination"] = serde_json::to_value(&destination)?;
            create_project_with_template(&destination, &package, &checkout, template)?;
            Ok(report
                .executed(Execution::known(true))
                .text(format!("Created {}.", destination.display())))
        }
        Command::UiCompile {
            input,
            output,
            check,
        } => {
            let cwd = env::current_dir()?;
            let display = input
                .strip_prefix(&cwd)
                .ok()
                .filter(|p| !p.components().any(|c| c == std::path::Component::ParentDir))
                .or_else(|| input.file_name().map(Path::new))
                .unwrap_or(&input);
            compile_ui(&input, &output, check, display)
        }
        Command::Check { project, options } => check::run(&project, options, g.deny_warnings),
        Command::Clean { project, options } => clean::run(&project, options),
        Command::Inspect { project, target } => inspect::show(&project, target, g.trusted),
        Command::Schema { project, refresh } => inspect::schema(&project, refresh, g),
        Command::Run {
            project,
            options,
            game_args,
        } => session::run(&project, &options, &game_args, g),
        Command::Session { project, options } => {
            nara_project::workflow::session::control(&project, options).map(Into::into)
        }
        Command::Find(query) => Ok(Report::new(catalog::query_catalog(&query))),
        Command::Explain(code) => tools::explain(&code),
        Command::Probe {
            project,
            path,
            ram,
            plan,
            target_height,
        } => asset::probe_asset(&project, &path, ram, plan, target_height).map(Into::into),
        Command::Sprite {
            project,
            action,
            options,
        } => asset::run_sprite_action(&project, &action, options).map(Into::into),
        Command::Scaffold(role) => tools::scaffold(&role),
        Command::Codegen {
            project,
            check,
            editor_ipc,
        } => asset::codegen(&project, check, editor_ipc.as_deref(), g.trusted).map(Into::into),
        Command::Transaction {
            project,
            action,
            options,
        } => asset::transaction(&project, &action, options).map(Into::into),
        Command::ReplayCompare {
            expected,
            actual,
            verification,
        } => show_replay(compare_logs(&expected, &actual, &verification)),
        Command::Replay {
            project,
            log,
            options,
            trust,
            flags,
        } => {
            if flags.mode.is_some() || flags.drive.is_some() || flags.continue_ticks.is_some() {
                return session::resumable(&project, &log, options, flags, g);
            }
            let interrupted = watch_interrupt()?;
            let console = WorkflowConsole::start(g)?;
            let report = run_project(
                &project,
                &log,
                &options,
                trust,
                || interrupted.load(Ordering::Relaxed),
                |event| console.build(event),
                |line| console.stderr(line),
            );
            console.finish(&interrupted);
            show_replay(report)
        }
        Command::Verify { project, options } => {
            if !g.trusted
                && options.suite == nara_project::workflow::verify::VerifySuite::Budget
                && options
                    .budget
                    .as_ref()
                    .is_some_and(|b| b.report_file.is_none())
            {
                return Ok(Report::error(
                    FailureKind::Tool,
                    "nara.verify.helper_untrusted",
                    "Use --budget-report <path> for offline verification or --trusted to run a budget helper.",
                ));
            }
            let interrupted = watch_interrupt()?;
            let console = WorkflowConsole::start(g)?;
            let report = verify_project(
                &project,
                &options,
                || interrupted.load(Ordering::Relaxed),
                |event| console.build(event),
                |line| console.stderr(line),
            );
            console.finish(&interrupted);
            let mut text = scene_text(&report.delivery_scenes)?;
            if report.ok {
                text.push_str("Verification passed.");
            }
            Ok(Report::from_output(&report)?.text(text))
        }
        Command::Mcp { .. } => unreachable!("MCP owns stdio"),
        #[cfg(feature = "delivery")]
        Command::BakeLighting { project, options } => {
            let interrupted = watch_interrupt()?;
            let report =
                bake_project_lighting(&project, &options, || interrupted.load(Ordering::Relaxed));
            let mut result = Report::from_output(&report)?;
            result.execution = Some(Execution::known(
                !report.dry_run && !report.scenes.is_empty(),
            ));
            if report.exit_code() == 3 {
                result.failure = Some(FailureKind::Tool);
            }
            let mut text = format!(
                "{} {} probes and {} covered atlas texels across {} scenes. Effective atlas size {}.",
                if report.dry_run { "Found" } else { "Baked" },
                report.probe_count,
                report.atlas_texel_coverage,
                report.scenes.len(),
                report.effective_atlas_size
            );
            for scene in &report.scenes {
                text.push_str(&format!(
                    "\nBake {} ({}) from {} ({}), source BLAKE3 {}.\n  Output {} (selected for delivery: {}).\n  {}",
                    scene.entry_uuid,scene.freshness_status,scene.scene,scene.authored_scene_id,
                    scene.authored_scene_digest,scene.output.display(),scene.selected_for_delivery,scene.next_step
                ));
                if let Some(digest) = &scene.baked_output_digest {
                    text.push_str(&format!("\n  Baked output BLAKE3 {digest}."));
                }
            }
            Ok(result.text(text))
        }
        #[cfg(feature = "delivery")]
        Command::UiPreview { project, options } => {
            let interrupted = watch_interrupt()?;
            let console = WorkflowConsole::start(g)?;
            let report = capture_ui_preview(
                project.as_deref(),
                &options,
                || interrupted.load(Ordering::Relaxed),
                |line| console.stderr(line),
            );
            console.finish(&interrupted);
            let mut result = Report::from_output(&report)?;
            result.data["domain"] = "ui_preview".into();
            if let Some(e) = report.ui_preview {
                result = result.text(format!(
                    "Captured {} x {} ({} nodes) to {}.\n",
                    e.physical_width, e.physical_height, e.inspect.total_nodes, e.out
                ));
            }
            Ok(result)
        }
        #[cfg(feature = "delivery")]
        Command::Auxiliary(options) => {
            let interrupted = watch_interrupt()?;
            let console = WorkflowConsole::start(g)?;
            let report = nara_project::workflow::shot::capture_auxiliary(
                options,
                || interrupted.load(Ordering::Relaxed),
                |line| console.stderr(line),
            );
            console.finish(&interrupted);
            Ok(report.into())
        }
        #[cfg(feature = "delivery")]
        Command::Capture { project, options } => {
            let interrupted = watch_interrupt()?;
            let console = WorkflowConsole::start(g)?;
            let report = capture_project(
                &project,
                &options,
                || interrupted.load(Ordering::Relaxed),
                |event| console.build(event),
                |line| console.stderr(line),
            );
            console.finish(&interrupted);
            let mut result = Report::from_output(&report)?;
            result.data["domain"] = "preview_helper".into();
            let mut text = String::new();
            if let Some(e) = report.evidence {
                for v in &e.views {
                    text.push_str(&format!(
                        "Captured {} × {} to {}.\n",
                        e.width, e.height, v.image.out
                    ));
                }
            }
            Ok(result.text(text))
        }
        #[cfg(feature = "delivery")]
        Command::Cook {
            project,
            trusted,
            preset,
        } => deliver(g, &project, None, |stop, emit| {
            cook_project_with_options(
                &project,
                if trusted {
                    ProjectTrust::Trusted
                } else {
                    ProjectTrust::Untrusted
                },
                CookOptions {
                    preset,
                    ..CookOptions::default().with_env_shared_ddc()
                },
                default_importers()?,
                stop,
                emit,
            )
        }),
        #[cfg(feature = "delivery")]
        Command::Export {
            project,
            output,
            options,
        } => deliver(g, &project, output.as_deref(), |stop, emit| {
            let (output, created_dist) = match &output {
                Some(output) => (output.clone(), false),
                None => {
                    let profile = resolve_export_profile(
                        &project,
                        options.preset.as_deref(),
                        options.target,
                    )?;
                    let slot = profile.preset.as_deref().unwrap_or(profile.target.as_str());
                    if slot.contains('/') || nara_core::vfs::VfsPath::new(slot).is_err() {
                        return Err(DeliveryError::Io(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!(
                                "export preset {slot:?} is not a valid dist directory name; pass --out"
                            ),
                        )));
                    }
                    let layout = nara_core::ProjectWorkspaceLayout::new(&project);
                    let dist_dir = layout.dist_dir();
                    let existed = dist_dir.try_exists()?;
                    nara_core::fs::SafeDir::open_root(&project)?
                        .ensure_authored_dir(nara_core::ProjectWorkspaceLayout::DIST_DIR)?;
                    (layout.dist_target_dir(slot), !existed)
                }
            };
            let result = export_project_with_shared_ddc(
                &project,
                &output,
                options,
                SharedDdcConfig::from_env(),
                ProjectTrust::Trusted,
                default_importers()?,
                stop,
                emit,
            );
            if result.is_err() && created_dist {
                let _ = fs::remove_dir(nara_core::ProjectWorkspaceLayout::new(&project).dist_dir());
            }
            result
        }),
    }
}
fn show_replay(outcome: ReplayOutcome) -> Outcome {
    let msg = if outcome.ok {
        format!(
            "Replay matched {} fixed ticks.",
            outcome.report.verified_ticks
        )
    } else {
        String::new()
    };
    Ok(Report::from_output(&outcome)?.text(msg))
}
fn scene_text(scenes: &[DeliveryScene]) -> io::Result<String> {
    let mut buf = vec![];
    write_delivery_scenes(&mut buf, scenes)?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}
// Keep in sync with the authoring contract, checked against nara_asset in tests.
const MAX_FRET_DOCUMENT_BYTES: usize = 2 * 1024 * 1024;

// Both Fret reads reject final-component links and non-regular files at open time.
fn open_fret_file(path: &Path) -> io::Result<fs::File> {
    #[cfg(windows)]
    {
        nara_core::vfs::open_regular(path)
    }
    #[cfg(unix)]
    {
        let file = nara_core::fs::open_nofollow_options()
            .read(true)
            .open(path)?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a regular file",
            ));
        }
        Ok(file)
    }
}

fn matches_image(path: &Path, expected: &[u8]) -> io::Result<bool> {
    use std::io::Read;
    let mut file = open_fret_file(path)?;
    if file.metadata()?.len() != expected.len() as u64 {
        return Ok(false);
    }
    let mut buffer = [0; 8192];
    for chunk in expected.chunks(buffer.len()) {
        match file.read_exact(&mut buffer[..chunk.len()]) {
            Ok(()) if &buffer[..chunk.len()] == chunk => (),
            Ok(()) => return Ok(false),
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(false),
            Err(e) => return Err(e),
        }
    }
    Ok(file.read(&mut buffer[..1])? == 0)
}

fn compile_ui(input: &Path, output: &Path, check: bool, display: &Path) -> Outcome {
    let mut result = Report::new(json!({"check":check}));
    result.data["input"] = serde_json::to_value(input)?;
    result.data["output"] = serde_json::to_value(output)?;
    let source = match open_fret_file(input)
        .and_then(|mut file| nara_core::vfs::read_bounded(&mut file, MAX_FRET_DOCUMENT_BYTES))
    {
        Err(error) if error.kind() == io::ErrorKind::FileTooLarge => {
            return Ok(Report::error(
                FailureKind::Domain,
                "nara.ui.source_too_large",
                format!(
                    "{} exceeds {MAX_FRET_DOCUMENT_BYTES} bytes",
                    display.display()
                ),
            ));
        }
        Err(error) => {
            return Err(io::Error::new(
                error.kind(),
                format!("could not read {}: {error}", input.display()),
            )
            .into());
        }
        Ok(bytes) => String::from_utf8(bytes).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("could not read {}: {error}", input.display()),
            )
        })?,
    };
    let image = match nara_ui::compile_fretb(&source) {
        Ok(image) => image,
        Err(error) => {
            result.diagnostics = check::fret(&display.to_string_lossy(), &source);
            if diagnostics_ok(&result.diagnostics) {
                result.diagnostics.push(
                    Diagnostic::error("nara.ui.compile", "ui", error.to_string())
                        .at_path(display.to_string_lossy()),
                );
            }
            return Ok(result.text(""));
        }
    };
    if check {
        match matches_image(output, &image) {
            Ok(true) => {
                return Ok(result.text(format!("Verified {}.", output.display())));
            }
            Ok(false) => {
                return Ok(Report::error(
                    FailureKind::Domain,
                    "nara.ui.output_stale",
                    format!(
                        "{} is out of date. Run nara ui compile without --check.",
                        output.display()
                    ),
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Report::error(
                    FailureKind::Domain,
                    "nara.ui.output_missing",
                    format!(
                        "{} is missing. Run nara ui compile without --check.",
                        output.display()
                    ),
                ));
            }
            Err(error) => {
                return Err(io::Error::new(
                    error.kind(),
                    format!("could not read {}: {error}", output.display()),
                )
                .into());
            }
        }
    }
    if nara_core::fs::CanonicalPath::resolve(output).is_ok_and(|path| {
        nara_core::fs::CanonicalPath::resolve_existing(input)
            .is_ok_and(|input| path.same_as(&input))
    }) {
        return Err("ui compile requires different input and output paths".into());
    }
    nara_core::vfs::write_atomic(output, &image).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("could not write {}: {error}", output.display()),
        )
    })?;
    Ok(result
        .executed(Execution::known(true))
        .text(format!("Compiled {}.", output.display())))
}

fn write_delivery_scenes(stdout: &mut impl io::Write, scenes: &[DeliveryScene]) -> io::Result<()> {
    for scene in scenes {
        writeln!(
            stdout,
            "Delivery scene {} ({}) from {} ({}).",
            scene.entry_uuid,
            scene.freshness.as_str(),
            scene.authored_scene_path,
            scene.authored_scene_id
        )?;
        if let Some(digest) = &scene.source_digest {
            writeln!(stdout, "  Source BLAKE3 {digest}.")?;
        }
        if let (Some(id), Some(digest)) = (scene.baked_asset_id, &scene.baked_digest) {
            writeln!(stdout, "  Baked asset {id}, BLAKE3 {digest}.")?;
        }
    }
    Ok(())
}

#[cfg(feature = "delivery")]
fn deliver(
    g: &Global,
    project: &Path,
    output: Option<&Path>,
    run: impl FnOnce(
        &mut dyn FnMut() -> bool,
        &mut dyn FnMut(BuildEvent),
    ) -> Result<DeliveryReport, DeliveryError>,
) -> Outcome {
    // Cook reports paths under the physical project. Export resolves the existing
    // parent of its new destination, whose final name was checked during parsing.
    for (label, path) in [
        ("project", Some(project)),
        ("export parent", output.and_then(Path::parent)),
    ] {
        if let Some(path) = path
            && path.canonicalize()?.to_str().is_none()
        {
            return Ok(Report::error(
                FailureKind::Usage,
                "nara.cli.invalid_arguments",
                format!("resolved {label} requires a UTF-8 path"),
            ));
        }
    }
    let interrupted = watch_interrupt()?;
    let console = WorkflowConsole::start(g)?;
    let mut ds = vec![];
    let result = run(&mut || interrupted.load(Ordering::Relaxed), &mut |event| {
        if let BuildEvent::Diagnostic { diagnostic, .. } = &event {
            collect_build_diagnostics(diagnostic, &mut ds);
        }
        console.build(event)
    });
    console.finish(&interrupted);
    delivery_report(result, ds)
}
#[cfg(feature = "delivery")]
fn delivery_report(
    result: Result<DeliveryReport, DeliveryError>,
    mut ds: Vec<Diagnostic>,
) -> Outcome {
    let mut r = match result {
        Ok(r) => r,
        Err(error) => {
            ds.extend(nara_cook::diagnostics::extract_delivery_diagnostics(&error));
            let mut result = Report::new(json!({})).with(ds);
            if let DeliveryError::StaleBakedScene {
                delivery_scenes, ..
            } = &error
            {
                result.data["delivery_scenes"] = serde_json::to_value(delivery_scenes)?;
                result = result.text(scene_text(delivery_scenes)?);
            }
            return Ok(result);
        }
    };
    ds.append(&mut r.diagnostics);
    let data = match published_delivery_data(&r) {
        Ok(data) => data,
        Err(error) => {
            ds.push(Diagnostic::error(
                "nara.cli.report_encoding",
                "cli",
                format!("Delivery published but could not encode the report: {error}"),
            ));
            return Ok(Report::new(json!({}))
                .with(ds)
                .failed(FailureKind::Tool)
                .executed(Execution::known(true)));
        }
    };
    let seg = r.segmented.as_ref();
    let mut text = scene_text(&r.delivery_scenes)?;
    if diagnostics_ok(&ds) {
        text.push_str(&format!(
            "Cooked {} assets into {} ({} bytes, {} cache hits, {} cache misses).",
            r.assets,
            r.archive.display(),
            r.bytes,
            r.cache_hits,
            r.cache_misses
        ));
        if let Some(s) = seg {
            text.push_str(&format!(
                "\nSegmented assets at {} and {} ({} bytes).",
                s.manifest.display(),
                s.packs.display(),
                s.bytes
            ));
        }
        if let Some(path) = r.executable {
            text.push_str(&format!("\nExported {}.", path.display()));
        }
        if let Some(w) = r.web_wasm {
            text.push_str(&format!("\nWasm size is {} bytes.", w.bytes));
            for v in [w.brotli, w.gzip] {
                text.push_str(&format!(
                    "\nExported {} ({} bytes).",
                    v.path.display(),
                    v.bytes
                ));
            }
        }
    }
    Ok(Report::new(data)
        .executed(Execution::known(true))
        .with(ds)
        .text(text))
}

#[cfg(feature = "delivery")]
fn published_delivery_data(r: &DeliveryReport) -> serde_json::Result<Value> {
    let seg = r.segmented.as_ref();
    let mut data = json!({
        "segmented_bytes": seg.map(|s| s.bytes), "bytes": r.bytes, "assets": r.assets,
        "cache_hits": r.cache_hits, "cache_misses": r.cache_misses,
    });
    data["archive"] = serde_json::to_value(r.archive.ends_with("game.npak").then_some(&r.archive))?;
    data["asset_manifest"] = serde_json::to_value(seg.map(|s| &s.manifest))?;
    data["packs"] = serde_json::to_value(seg.map(|s| &s.packs))?;
    data["executable"] = serde_json::to_value(&r.executable)?;
    data["delivery_scenes"] = serde_json::to_value(&r.delivery_scenes)?;
    if let Some(w) = &r.web_wasm {
        data["web_wasm"] = serde_json::to_value(w)?;
    }
    if let Some(b) = &r.build {
        data["build"] = serde_json::to_value(b)?;
    }
    data["texture_package"] = serde_json::to_value(r.texture_package())?;
    if let Some(p) = &r.export_profile {
        data["export_profile"] = serde_json::to_value(p)?;
    }
    Ok(data)
}

fn watch_interrupt() -> Result<Arc<AtomicBool>, ctrlc::Error> {
    let interrupted = Arc::new(AtomicBool::new(false));
    let signal = Arc::clone(&interrupted);
    ctrlc::set_handler(move || signal.store(true, Ordering::Relaxed))?;
    Ok(interrupted)
}

enum ConsoleEvent {
    Build(BuildEvent),
    Game(OutputLine),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum DrainStatus {
    #[default]
    Completed,
    TimedOut,
    Interrupted,
}

struct WorkflowConsole<'a> {
    status: &'a std::cell::Cell<DrainStatus>,
    sender: Option<SyncSender<ConsoleEvent>>,
    omitted: Arc<AtomicUsize>,
    writer: Option<JoinHandle<()>>,
}

impl<'a> WorkflowConsole<'a> {
    fn start(g: &'a Global) -> io::Result<Self> {
        let quiet = g.quiet;
        let (sender, receiver) = sync_channel(256);
        let omitted = Arc::new(AtomicUsize::new(0));
        let skipped = Arc::clone(&omitted);
        let writer = thread::Builder::new()
            .name("nara-console".into())
            .spawn(move || {
                for event in receiver {
                    if quiet {
                        continue;
                    }
                    match event {
                        ConsoleEvent::Build(event) => build_event(event),
                        ConsoleEvent::Game(line) => game_output(line),
                    }
                }
                let skipped = skipped.load(Ordering::Relaxed);
                if skipped != 0 {
                    let _ = writeln!(
                        io::stderr().lock(),
                        "omitted {skipped} buffered log entries"
                    );
                }
            })?;
        Ok(Self {
            status: &g.console_drain,
            sender: Some(sender),
            omitted,
            writer: Some(writer),
        })
    }

    fn build(&self, event: BuildEvent) {
        self.send(ConsoleEvent::Build(event));
    }

    fn game(&self, line: OutputLine) {
        self.send(ConsoleEvent::Game(line));
    }

    fn stderr(&self, mut line: OutputLine) {
        line.stream = OutputStream::Stderr;
        self.game(line);
    }

    fn send(&self, event: ConsoleEvent) {
        if let Some(sender) = &self.sender
            && matches!(sender.try_send(event), Err(TrySendError::Full(_)))
        {
            self.omitted.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn finish(mut self, interrupted: &AtomicBool) -> DrainStatus {
        self.drain(Some(interrupted))
    }

    fn drain(&mut self, interrupted: Option<&AtomicBool>) -> DrainStatus {
        drop(self.sender.take());
        let Some(writer) = self.writer.take() else {
            return self.status.get();
        };
        let status = Self::wait_writer(writer, interrupted);
        // Early errors (including spawn failures) drain through Drop.
        self.status.set(status);
        status
    }

    fn wait_writer(writer: JoinHandle<()>, interrupted: Option<&AtomicBool>) -> DrainStatus {
        // A full stderr pipe can block a write forever. Only join a completed writer.
        let deadline = std::time::Instant::now() + Duration::from_millis(150);
        while !writer.is_finished() {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if interrupted.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                return DrainStatus::Interrupted;
            }
            if remaining.is_zero() {
                return DrainStatus::TimedOut;
            }
            thread::sleep(remaining.min(Duration::from_millis(5)));
        }
        let _ = writer.join();
        DrainStatus::Completed
    }
}

impl Drop for WorkflowConsole<'_> {
    fn drop(&mut self) {
        self.drain(None);
    }
}

fn build_event(event: BuildEvent) {
    let mut stderr = io::stderr().lock();
    match event {
        BuildEvent::Output(line) => {
            let _ = writeln!(stderr, "{}", line.text);
        }
        BuildEvent::Diagnostic { diagnostic, .. } => {
            let _ = write_diagnostic(&mut stderr, &diagnostic);
        }
    }
}

fn write_diagnostic(output: &mut impl io::Write, diagnostic: &BuildDiagnostic) -> io::Result<()> {
    if let Some(rendered) = &diagnostic.rendered {
        return writeln!(output, "{}", rendered.trim_end_matches(['\r', '\n']));
    }
    let structured = diagnostic.diagnostic();
    if let Some(location) = structured.location {
        write!(output, "{}:", location.path.display())?;
        if let Some((line, column)) = location.line_column {
            write!(output, "{line}:{column}:")?;
        }
        write!(output, " ")?;
    }
    write!(output, "{}", diagnostic.level)?;
    if let Some(code) = structured.code {
        write!(output, "[{code}]")?;
    }
    writeln!(output, ": {}", structured.message)?;
    for child in &diagnostic.children {
        write_diagnostic(output, child)?;
    }
    Ok(())
}

fn game_output(line: OutputLine) {
    match line.stream {
        OutputStream::Stdout => {
            let _ = writeln!(io::stdout().lock(), "{}", line.text);
        }
        OutputStream::Stderr => {
            let _ = writeln!(io::stderr().lock(), "{}", line.text);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "delivery")]
    fn delivery_fixture() -> DeliveryReport {
        let id = "0193a100-1111-7000-8000-000000000201".parse().unwrap();
        DeliveryReport {
            archive: nara_core::ProjectWorkspaceLayout::COOK_ARCHIVE_REL.into(),
            archive_kind: nara_asset::image::TexturePackageKind::NpakArchive,
            archive_digest: blake3::hash(&[]).to_hex().to_string(),
            pso_manifest: None,
            pso_manifest_cooked: None,
            segmented: None,
            executable: None,
            web_wasm: None,
            build: None,
            required_textures: Default::default(),
            export_profile: None,
            bytes: 0,
            assets: 0,
            cache_hits: 0,
            cache_misses: 0,
            delivery_scenes: vec![DeliveryScene {
                entry_uuid: id,
                authored_scene_id: id,
                authored_document_id: None,
                authored_scene_path: "level.scene.ron".into(),
                source_digest: None,
                baked_asset_id: None,
                baked_digest: None,
                dependency_chain: Vec::new(),
                freshness: nara_cook::baked_scene::SceneFreshness::Fresh,
            }],
            diagnostics: vec![Diagnostic::error(
                "nara.delivery.test",
                "cook",
                "asset invalid",
            )],
        }
    }

    #[cfg(feature = "delivery")]
    #[test]
    fn published_delivery_encoding_failure_is_not_retry_safe() {
        let mut report = delivery_fixture();
        report.diagnostics.clear();
        #[cfg(unix)]
        let invalid = {
            use std::os::unix::ffi::OsStringExt;
            OsString::from_vec(vec![0xff])
        };
        #[cfg(windows)]
        let invalid = {
            use std::os::windows::ffi::OsStringExt;
            OsString::from_wide(&[0xd800])
        };
        report.archive = Path::new(&invalid).join("game.npak");
        let global = Global {
            format: args::Format::Json,
            ..Default::default()
        };
        let mut stdout = Vec::new();
        let code = delivery_report(Ok(report), vec![])
            .unwrap()
            .emit(&global, Path::new("."), &mut stdout, &mut Vec::new())
            .unwrap();
        assert_eq!(code, ExitCode::from(3));
        let data: Value = serde_json::from_slice(&stdout).unwrap();
        assert_eq!(data["failure_kind"], "tool");
        assert_eq!(data["exit_code"], 3);
        assert_eq!(data["diagnostics"][0]["code"], "nara.cli.report_encoding");
        assert_eq!(data["receipt"]["applied"], true);
        assert_eq!(data["receipt"]["retry_safe"], false);
    }

    #[cfg(feature = "delivery")]
    #[test]
    fn delivery_displays_error_diagnostics_and_scene_status_on_failure() {
        let report = delivery_fixture();
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let code = delivery_report(Ok(report), vec![])
            .unwrap()
            .emit(&Global::default(), Path::new("."), &mut stdout, &mut stderr)
            .unwrap();
        assert_eq!(code, ExitCode::from(1));
        assert!(String::from_utf8(stderr).unwrap().contains("asset invalid"));
        let stdout = String::from_utf8(stdout).unwrap();
        assert!(stdout.contains("level.scene.ron"));
        assert!(!stdout.contains("Cooked"));
    }

    #[test]
    fn source_limit_matches_authoring() {
        assert_eq!(
            MAX_FRET_DOCUMENT_BYTES,
            nara_asset::fret::MAX_FRET_DOCUMENT_BYTES
        );
    }

    #[test]
    fn console_closes_and_joins_its_writer_during_unwind() {
        let completed = Arc::new(AtomicBool::new(false));
        let result = std::panic::catch_unwind(|| {
            let (sender, receiver) = sync_channel::<ConsoleEvent>(1);
            let worker_completed = completed.clone();
            let _console = WorkflowConsole {
                status: &Default::default(),
                sender: Some(sender),
                omitted: Arc::default(),
                writer: Some(thread::spawn(move || {
                    assert!(receiver.recv().is_err());
                    worker_completed.store(true, Ordering::Relaxed);
                })),
            };
            panic!("unexpected workflow failure");
        });
        assert!(result.is_err());
        assert!(completed.load(Ordering::Relaxed));
    }

    #[test]
    fn fallback_preserves_cargo_levels_positions_and_rendered_children() {
        let diagnostic = serde_json::from_value(serde_json::json!({
            "level": "failure-note",
            "code": { "code": "E0001" },
            "message": "the build failed",
            "rendered": null,
            "spans": [{
                "file_name": "game.rs",
                "line_start": 2,
                "line_end": 2,
                "column_start": 3,
                "column_end": 3,
                "is_primary": true
            }],
            "children": [{
                "level": "help",
                "message": "original help",
                "rendered": "rendered help\r\n",
                "spans": [],
                "children": []
            }]
        }))
        .unwrap();
        let mut output = Vec::new();
        write_diagnostic(&mut output, &diagnostic).unwrap();
        assert_eq!(
            output,
            b"game.rs:2:3: failure-note[E0001]: the build failed\nrendered help\n"
        );
    }
}
