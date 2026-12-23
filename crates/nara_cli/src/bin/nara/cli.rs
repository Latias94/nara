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

use serde::Serialize;

#[cfg(feature = "delivery")]
use nara_bake_lighting::bake_project_lighting;
#[cfg(feature = "delivery")]
use nara_cook::delivery::{DeliveryError, DeliveryReport, cook_project};
use nara_cook::{
    baked_scene::DeliveryScene,
    cargo::{BuildDiagnostic, BuildError, BuildEvent, BuildRequest, build_interruptible},
    check::check_project_with_options,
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
use nara_project::workflow::shot::capture_project;
#[cfg(feature = "delivery")]
use nara_project::workflow::{export_project, resolve_export_profile};
use nara_project::{
    play::PlayProcess,
    workflow::{
        StarterError, StarterTemplate, create_project_with_template,
        inspect::{
            InspectError, inspect_asset, inspect_project, inspect_scene, inspect_schema_example,
            inspect_spatial_digest, inspect_spatial_query, load_spatial_query_spec,
        },
        mcp,
        replay::{ReplayOutcome, compare_logs, run_project},
        verify::verify_project,
    },
};

mod args;
mod help;
use args::{Command, InspectTarget, PlayOptions};

const HELP: &str = "\
Nara project workflow

Usage:
  nara new <destination> --nara-checkout <path> [--package <name>] [--template <2d|3d>] [--json]
  nara ui compile <in.fret> --out <out.fretb> [--check]
  nara check [project] [--fix-sidecars] [--json]
  nara inspect [project] [--scene <path|uuid> | --asset <path|uuid> | --schema-example <component_type>] [--json]
  nara inspect [project] [--scene <path|uuid>] (--spatial-digest | --spatial-query <json-or-path>)
  nara verify [project] [--suite <static|gameplay|perf|all|budget>] [--scene <path|uuid>] [--trusted] [--json]
    --scene selects authored scenes for static and perf checks.
    Gameplay uses --log <expected.json> or replay.json in the project directory.
    Perf options: --max-entities, --max-assets, --max-source-bytes, --max-archive-bytes,
    --max-cooked-products, --helper, --max-draw-calls, --max-frame-ns, --baseline-draw-calls.
  nara verify [project] --budget (--budget-report <snapshot-or-trace.json> | --trusted [--helper <path>]) [--strict] [--json]
    --budget-file <limits.ron|json> overrides nara.toml [verify.budget]. Flags override both.
    --max-vram-mb <MiB>, --max-steady-gpu-allocs <N>, --max-frame-p95-ms <ms>,
    --max-entities <N>, --max-resident-assets <N>, --trace-out <path.trace.json>.
    A budget probe runs in the project directory with --budget --json and optional --scene.
    --strict requires evidence that the preview skipped no components or dependencies.
    Add --suite to include its checks alongside the runtime budget gate.
  nara mcp serve [project] [--trusted] [--editor-ipc]
  nara schema [project] [--trusted] [--json]
  nara dev [project] --trusted [--bin <name>] [--features <list>] [--release] [-- <game args>]
  nara play [project] --trusted [--bin <name>] [--features <list>] [--release] [-- <game args>]
  nara replay compare <expected.json> <actual.json> [replay options] [--json]
  nara replay run [project] --trusted --log <expected.json> [--bin <name>] [--features <list>] [--release] [replay options] [--json] [-- <game args>]
  nara replay run [project] --trusted --log <expected.json> --wasm <module.wasm> [replay options] [--json]
    Wasm requires Node.js and wasm-bindgen matching the module's build.
    --tier bit-exact|tolerance (default bit-exact)
    --tolerance name=eps or name[unit]=eps (repeatable), --default-tolerance eps
    --event-tick-window ticks (default 0)
    Wasm runs with Node.js on PATH and requires the nara_replay guest ABI.

Project commands use the current directory by default. Pass [project] or --project <dir>.
Options that take a value also accept --option=value. See `nara help <command>`.
Exit codes
  0  Success
  1  Domain, check, budget, or replay failure (failure_kind: domain)
  2  Invalid arguments or usage (failure_kind: usage)
  3  Tool or environment failure, including interruption (failure_kind: tool)
Failed JSON reports include failure_kind.
New creates a 2D starter by default. Dev builds and runs the game with source assets.
Check validates project manifests and sidecars. Pass --fix-sidecars to create missing sidecars.
Inspect reads manifests, assets, and cached schemas without changing the project.
Schema prints the cached catalog by default. --json wraps it in a diagnostic report.
With --trusted it builds and runs the exporter.
Play builds and runs Cargo's default-run target or game, with the target's
declared required features. Trusted commands can execute project code.
";

#[cfg(feature = "delivery")]
const DELIVERY_HELP: &str = "
Delivery:
  nara cook [project] [--trusted] [--json]
  nara bake-lighting [project | --project <dir>] [--scene <path|uuid>] [--samples <u32>] [--bounces <u32>]
    [--atlas-size <u32>] [--output-dir <dir>] [--mode <indirect|static|mixed-shadowmask>]
    [--directional] [--include-direct] [--pin-baked] [--dry-run] [--json]
    Bakes HDR scenes to <assets>/baked-lighting by default. Relative paths use the project directory.
    --directional stores signed L1 lightmaps. --include-direct selects static mode.
    --pin-baked keeps the snapshot eligible for Cook after its inputs change.
  nara shot [project] --out <image.png> [--scene <path|uuid>] [--archive <path.npak> | --cook [--trusted]] [--helper <path>] [--timeout-secs <seconds>] [--json]
    Capture options: --width, --height, --steps, --frames, --fixed-dt-ms, --camera-3d,
    --camera-2d, --camera <uuid|name|2d:override|3d:override> (repeatable),
    --aov <3d.depth|3d.normal|entity_id> and --probe <zfight|missing_mat|luma_hist> (repeatable),
    --default-light, --require-gi, --color-conversion, --backend, --compare, --channel-tolerance,
    --max-channel-diff, --max-mean-abs-error, --max-outlier-ratio.
  nara inspect export-profile [project] [--preset <name>] [--target <host|web>] [--json]
  nara migrate-camera [project] --out <new directory> [--json]
  nara migrate-spatial [project] --out <new directory> [--depth-target <entity UUID>]... [--json]
  nara export [project] [--preset <name>] [--target <host|web>] --out <new directory> --trusted [--force] [--unlocked] [--json]

Cook uses the last compatible Schema cache unless --trusted refreshes it.
Cook writes .nara/game.npak, .nara/assets.manifest, and .nara/packs/.
Cook and Export read asset sidecars. Use check --fix-sidecars to create missing ones.
Export uses Cargo --locked unless you pass --unlocked. Host export packages the executable,
game.npak, and delivery.extra_files. Web export packages a static WebGPU site with
assets.manifest and packs/ and starts the game through nara_segmented_start.
";
#[cfg(not(feature = "delivery"))]
const DELIVERY_HELP: &str = "";

pub(super) fn run() -> ExitCode {
    let arguments: Vec<_> = env::args_os().skip(1).collect();
    let json = args::requests_json(&arguments);
    match args::parse(arguments.iter().cloned()) {
        Ok(command) => match execute(command) {
            Ok(code) => code,
            Err(error) => {
                let (kind, diagnostics) = cli_failure(error.as_ref());
                if json {
                    json_failure(&diagnostics, kind)
                } else {
                    let _ = writeln!(io::stderr().lock(), "error: {error}");
                    ExitCode::from(kind.exit_code())
                }
            }
        },
        Err(error) => {
            let kind = FailureKind::Usage;
            if json {
                return json_failure(
                    &[Diagnostic::error(
                        "nara.cli.invalid_arguments",
                        "cli",
                        error,
                    )],
                    kind,
                );
            }
            let mut stderr = io::stderr().lock();
            let _ = writeln!(stderr, "error: {error}");
            if let Some(command) = arguments.first().and_then(|command| command.to_str()) {
                if help::subcommand(command).is_some() {
                    let _ = writeln!(stderr, "Run 'nara {command} --help' for usage.");
                } else {
                    let _ = writeln!(stderr, "Run 'nara --help' for usage.");
                }
            }
            ExitCode::from(kind.exit_code())
        }
    }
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
            _ if error.is::<io::Error>() || error.is::<ctrlc::Error>() => {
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

fn execute(command: Command) -> Result<ExitCode, Box<dyn Error>> {
    match command {
        Command::Help => write!(io::stdout().lock(), "{HELP}{DELIVERY_HELP}")?,
        Command::SubcommandHelp(help) => write!(io::stdout().lock(), "{help}")?,
        Command::Version => writeln!(io::stdout().lock(), "nara {}", env!("CARGO_PKG_VERSION"))?,
        Command::UiCompile {
            input,
            output,
            check,
        } => compile_ui(&input, &output, check)?,
        Command::New {
            destination,
            package,
            checkout,
            template,
            json,
        } => {
            create_project_with_template(&destination, &package, &checkout, template)?;
            if json {
                write_json(&serde_json::json!({
                    "schema_version": DIAGNOSTICS_SCHEMA_VERSION,
                    "ok": true,
                    "diagnostics": [],
                    "destination": destination.to_string_lossy(),
                    "package": package,
                    "template": match template { StarterTemplate::TwoD => "2d", StarterTemplate::ThreeD => "3d" },
                }))?;
            } else {
                writeln!(io::stdout().lock(), "Created {}.", destination.display())?;
            }
        }
        Command::Check {
            project,
            options,
            json,
        } => {
            let diagnostics = check_project_with_options(&project, options)?;
            let failure = FailureKind::from_diagnostics(&diagnostics);
            if json {
                write_report(&OperationStatus::new(&diagnostics), failure)?;
            } else {
                print_diagnostics(&diagnostics)?;
                if failure.is_none() {
                    writeln!(
                        io::stdout().lock(),
                        "Checked the project manifests and asset sidecars."
                    )?;
                }
            }
            return Ok(exit_code(failure));
        }
        Command::Inspect {
            project,
            target,
            json,
        } => return show_inspection(&project, target, json),
        Command::Schema {
            project,
            refresh,
            json,
        } => {
            let mut diagnostics = Vec::new();
            if refresh {
                let package = CargoPackage::read(&project)?;
                let features: Vec<_> = package
                    .required_features(SCHEMA_BINARY)
                    .iter()
                    .map(String::as_str)
                    .collect();
                let request = BuildRequest {
                    features: &features,
                    ..BuildRequest::new(&project, package.name(), SCHEMA_BINARY)
                };
                let interrupted = watch_interrupt()?;
                let console = WorkflowConsole::start()?;
                let result = refresh_schema_interruptible(
                    &request,
                    ProjectTrust::Trusted,
                    || interrupted.load(Ordering::Relaxed),
                    |event| {
                        if let BuildEvent::Diagnostic { diagnostic, .. } = &event {
                            collect_build_diagnostics(diagnostic, &mut diagnostics);
                        }
                        console.build(event)
                    },
                );
                if json {
                    let result = match result {
                        Ok(catalog) => show_schema_json(&catalog, &diagnostics),
                        Err(error) => {
                            diagnostics.insert(0, Diagnostic::from(&error));
                            let failure = FailureKind::from_diagnostics(&diagnostics)
                                .unwrap_or(FailureKind::Domain);
                            write_report(&OperationStatus::new(&diagnostics), Some(failure))
                                .map(|()| exit_code(Some(failure)))
                                .map_err(Into::into)
                        }
                    };
                    console.finish_bounded(&interrupted);
                    return result;
                }
                console.finish(&interrupted);
                writeln!(io::stdout().lock(), "{}", result?.to_json_string()?)?;
                return Ok(ExitCode::SUCCESS);
            }
            let catalog = read_schema_cache(&project)?.ok_or_else(|| {
                format!(
                    "no Schema cache at {SCHEMA_CACHE_PATH}. Create it with `nara schema --trusted`"
                )
            })?;
            if json {
                return show_schema_json(&catalog, &diagnostics);
            }
            writeln!(io::stdout().lock(), "{}", catalog.to_json_string()?)?;
        }
        Command::Play {
            project,
            options,
            game_args,
        } => return play(&project, &options, &game_args),
        Command::ReplayCompare {
            expected,
            actual,
            verification,
            json,
        } => return show_replay(&compare_logs(&expected, &actual, &verification), json),
        Command::Replay {
            project,
            log,
            options,
            trust,
            json,
        } => {
            let interrupted = watch_interrupt()?;
            let console = WorkflowConsole::start()?;
            let report = run_project(
                &project,
                &log,
                &options,
                trust,
                || interrupted.load(Ordering::Relaxed),
                |event| console.build(event),
                |line| console.stderr(line),
            );
            if json {
                let result = show_replay(&report, true);
                console.finish_bounded(&interrupted);
                return result;
            }
            console.finish(&interrupted);
            return show_replay(&report, json);
        }
        Command::Verify {
            project,
            options,
            json,
        } => {
            let interrupted = watch_interrupt()?;
            let console = WorkflowConsole::start()?;
            let report = verify_project(
                &project,
                &options,
                || interrupted.load(Ordering::Relaxed),
                |event| console.build(event),
                |line| console.stderr(line),
            );
            if json {
                let result = write_report(&report, report.failure_kind());
                console.finish_bounded(&interrupted);
                result?;
            } else {
                console.finish(&interrupted);
                print_diagnostics(&report.diagnostics)?;
                print_delivery_scenes(&report.delivery_scenes)?;
                if report.ok {
                    writeln!(io::stdout().lock(), "Verification passed.")?;
                }
            }
            return Ok(ExitCode::from(report.exit_code()));
        }
        Command::Mcp { project, options } => mcp::serve(&project, &options)?,
        #[cfg(feature = "delivery")]
        Command::BakeLighting {
            project,
            options,
            json,
        } => {
            let interrupted = watch_interrupt()?;
            let report =
                bake_project_lighting(&project, &options, || interrupted.load(Ordering::Relaxed));
            let failure = FailureKind::from_diagnostics(&report.diagnostics);
            if json {
                write_report(&report, failure)?;
            } else {
                print_diagnostics(&report.diagnostics)?;
                if report.ok {
                    writeln!(
                        io::stdout().lock(),
                        "{} {} probes and {} covered atlas texels across {} scenes.",
                        if report.dry_run { "Found" } else { "Baked" },
                        report.probe_count,
                        report.atlas_texel_coverage,
                        report.scenes.len()
                    )?;
                }
                writeln!(
                    io::stdout().lock(),
                    "Effective atlas size {}.",
                    report.effective_atlas_size
                )?;
                for scene in &report.scenes {
                    writeln!(
                        io::stdout().lock(),
                        "Bake {} ({}) from {} ({}), source BLAKE3 {}.",
                        scene.entry_uuid,
                        scene.freshness_status,
                        scene.scene,
                        scene.authored_scene_id,
                        scene.authored_scene_digest
                    )?;
                    writeln!(
                        io::stdout().lock(),
                        "  Output {} (selected for delivery: {}).",
                        scene.output.display(),
                        scene.selected_for_delivery
                    )?;
                    writeln!(io::stdout().lock(), "  {}", scene.next_step)?;
                    if let Some(digest) = &scene.baked_output_digest {
                        writeln!(io::stdout().lock(), "  Baked output BLAKE3 {digest}.")?;
                    }
                }
            }
            return Ok(ExitCode::from(report.exit_code()));
        }
        #[cfg(feature = "delivery")]
        Command::Shot {
            project,
            options,
            json,
        } => {
            let interrupted = watch_interrupt()?;
            let console = WorkflowConsole::start()?;
            let report = capture_project(
                &project,
                &options,
                || interrupted.load(Ordering::Relaxed),
                |event| console.build(event),
                |line| console.stderr(line),
            );
            let failure = FailureKind::from_diagnostics(&report.diagnostics);
            if json {
                let result = write_report(&report, failure);
                console.finish_bounded(&interrupted);
                result?;
            } else {
                console.finish(&interrupted);
                print_diagnostics(&report.diagnostics)?;
                if let Some(evidence) = report.evidence {
                    for view in &evidence.views {
                        writeln!(
                            io::stdout().lock(),
                            "Captured {} × {} to {}.",
                            evidence.width,
                            evidence.height,
                            view.image.out
                        )?;
                    }
                }
            }
            return Ok(exit_code(failure));
        }
        #[cfg(feature = "delivery")]
        Command::MigrateSources {
            camera,
            project,
            output,
            depth_targets,
            json,
        } => {
            let (files, unchanged) = if camera {
                match nara_project::workflow::stage_camera_migration(&project, &output) {
                    Ok(report) => (report.files, Some(report.unchanged)),
                    Err(error) if json => {
                        let (kind, diagnostics) = cli_failure(&error);
                        let blocked = diagnostics
                            .iter()
                            .filter_map(|d| d.asset_id)
                            .collect::<std::collections::BTreeSet<_>>()
                            .len();
                        write_report(
                            &serde_json::json!({
                                "schema_version": DIAGNOSTICS_SCHEMA_VERSION,
                                "ok": false,
                                "diagnostics": diagnostics,
                                "files": [],
                                "changed": 0,
                                "unchanged": null,
                                "blocked": blocked,
                            }),
                            Some(kind),
                        )?;
                        return Ok(ExitCode::from(kind.exit_code()));
                    }
                    Err(error) => return Err(error.into()),
                }
            } else {
                (
                    nara_project::workflow::stage_spatial_migration(
                        &project,
                        &output,
                        &depth_targets,
                    )?,
                    None,
                )
            };
            let label = if camera { "Camera" } else { "Spatial" };
            if json {
                let mut report = serde_json::json!({
                    "schema_version": DIAGNOSTICS_SCHEMA_VERSION,
                    "ok": true,
                    "diagnostics": [],
                    "files": files,
                });
                if let Some(unchanged) = unchanged {
                    report["changed"] = files.len().into();
                    report["unchanged"] = unchanged.into();
                    report["blocked"] = 0.into();
                }
                write_json(&report)?;
            } else if files.is_empty() {
                writeln!(io::stdout().lock(), "{label} sources are up to date.")?;
            } else {
                writeln!(
                    io::stdout().lock(),
                    "Staged {} {label} source files in {}.",
                    files.len(),
                    output.display()
                )?;
            }
        }
        #[cfg(feature = "delivery")]
        Command::Cook {
            project,
            trusted,
            json,
        } => {
            let trust = if trusted {
                ProjectTrust::Trusted
            } else {
                ProjectTrust::Untrusted
            };
            return deliver(json, |stop, emit| cook_project(&project, trust, stop, emit));
        }
        #[cfg(feature = "delivery")]
        Command::Export {
            project,
            output,
            options,
            json,
        } => {
            return deliver(json, |stop, emit| {
                export_project(
                    &project,
                    &output,
                    options,
                    ProjectTrust::Trusted,
                    stop,
                    emit,
                )
            });
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn compile_ui(input: &Path, output: &Path, check: bool) -> Result<(), Box<dyn Error>> {
    let source = fs::read_to_string(input).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("could not read {}: {error}", input.display()),
        )
    })?;
    let image =
        nara_ui::compile_fretb(&source).map_err(|error| format!("{}: {error}", input.display()))?;
    if check {
        match fs::read(output) {
            Ok(current) if current == image => {
                writeln!(io::stdout().lock(), "Verified {}.", output.display())?;
                return Ok(());
            }
            Ok(_) => {
                return Err(format!(
                    "{} is out of date. Run nara ui compile without --check.",
                    output.display()
                )
                .into());
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(format!(
                    "{} is missing. Run nara ui compile without --check.",
                    output.display()
                )
                .into());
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
    writeln!(io::stdout().lock(), "Compiled {}.", output.display())?;
    Ok(())
}

fn show_replay(outcome: &ReplayOutcome, json: bool) -> Result<ExitCode, Box<dyn Error>> {
    let failure = FailureKind::from_diagnostics(&outcome.diagnostics);
    if json {
        write_report(outcome, failure)?;
    } else {
        print_diagnostics(&outcome.diagnostics)?;
        if outcome.ok {
            writeln!(
                io::stdout().lock(),
                "Replay matched {} fixed ticks.",
                outcome.report.verified_ticks
            )?;
        }
    }
    Ok(exit_code(failure))
}

fn exit_code(failure: Option<FailureKind>) -> ExitCode {
    ExitCode::from(failure.map_or(0, FailureKind::exit_code))
}

fn show_schema_json(
    catalog: &nara_reflect::ComponentSchemaCatalog,
    diagnostics: &[Diagnostic],
) -> Result<ExitCode, Box<dyn Error>> {
    #[derive(Serialize)]
    struct SchemaOutput<'a> {
        #[serde(flatten)]
        status: OperationStatus<'a>,
        catalog: serde_json::Value,
    }
    let failure = FailureKind::from_diagnostics(diagnostics);
    write_report(
        &SchemaOutput {
            status: OperationStatus::new(diagnostics),
            catalog: serde_json::from_str(&catalog.to_json_string()?)?,
        },
        failure,
    )?;
    Ok(exit_code(failure))
}

#[derive(Serialize)]
struct OperationStatus<'a> {
    schema_version: u32,
    ok: bool,
    diagnostics: &'a [Diagnostic],
}

impl<'a> OperationStatus<'a> {
    fn new(diagnostics: &'a [Diagnostic]) -> Self {
        Self {
            schema_version: DIAGNOSTICS_SCHEMA_VERSION,
            ok: diagnostics_ok(diagnostics),
            diagnostics,
        }
    }
}

fn write_json(payload: &impl Serialize) -> io::Result<()> {
    let json = serde_json::to_string_pretty(payload)?;
    writeln!(io::stdout().lock(), "{json}")
}

fn write_report(payload: &impl Serialize, failure_kind: Option<FailureKind>) -> io::Result<()> {
    #[derive(Serialize)]
    struct Report<'a, T> {
        #[serde(flatten)]
        payload: &'a T,
        #[serde(skip_serializing_if = "Option::is_none")]
        failure_kind: Option<FailureKind>,
    }
    write_json(&Report {
        payload,
        failure_kind,
    })
}

fn json_failure(diagnostics: &[Diagnostic], kind: FailureKind) -> ExitCode {
    if let Err(error) = write_report(&OperationStatus::new(diagnostics), Some(kind)) {
        let _ = writeln!(io::stderr().lock(), "error: {error}");
        return exit_code(Some(FailureKind::Tool));
    }
    exit_code(Some(kind))
}

fn show_inspection(
    project: &Path,
    target: InspectTarget,
    json: bool,
) -> Result<ExitCode, Box<dyn Error>> {
    let failure = match target {
        #[cfg(feature = "delivery")]
        InspectTarget::ExportProfile(options) => {
            let profile =
                resolve_export_profile(project, options.preset.as_deref(), options.target)?;
            if json {
                write_json(&profile)?;
            } else {
                writeln!(
                    io::stdout().lock(),
                    "Preset {}\nTarget {}\nCargo features [{}]\nFeature tags [{}]\nTexture profile {}\nAudio profile {}\nSegment limit {}",
                    profile.preset.as_deref().unwrap_or("(base)"),
                    profile.target.as_str(),
                    profile.features.join(", "),
                    profile.feature_tags.join(", "),
                    profile.texture_profile.as_deref().unwrap_or("(default)"),
                    profile.audio_profile.as_deref().unwrap_or("(default)"),
                    profile
                        .max_segment_mib
                        .map_or_else(|| "(none)".to_owned(), |n| format!("{n} MiB"))
                )?;
            }
            None
        }
        InspectTarget::Project => {
            let report = inspect_project(project)?;
            let failure = print_inspection(&report, json, &report.diagnostics, || {
                format!(
                    "{} {} ({}). {} assets under {}. Cached schema: {}.",
                    report.name,
                    report.version,
                    report.default_binary,
                    report.assets.len(),
                    report.assets_root,
                    if report.schema_cache.available {
                        format!("{} components", report.schema_cache.component_count)
                    } else {
                        "unavailable".into()
                    },
                )
            })?;
            if !json {
                print_delivery_scenes(&report.delivery_scenes)?;
            }
            failure
        }
        InspectTarget::Scene(target) => {
            let report = inspect_scene(project, &target)?;
            let failure = print_inspection(&report, json, &report.diagnostics, || {
                format!(
                    "{} ({}). {} authored entities, {} declared assets. Expanded entities: {}.",
                    report.path,
                    report.document_id,
                    report.entities.len(),
                    report.declared_assets.len(),
                    report
                        .prefab_expansion
                        .expanded_entity_count
                        .map_or_else(|| "unavailable".into(), |count| count.to_string()),
                )
            })?;
            if !json {
                print_delivery_scenes(report.delivery_scene.as_slice())?;
            }
            failure
        }
        InspectTarget::Asset(target) => {
            let report = inspect_asset(project, &target)?;
            let failure = print_inspection(&report, json, &report.diagnostics, || {
                format!(
                    "{} ({}). {} bytes, importer {}. {} products.",
                    report.path,
                    report.asset_id,
                    report.byte_size,
                    report.importer,
                    report.products.len(),
                )
            })?;
            if !json && let Some(model) = &report.model {
                let mut stdout = io::stdout().lock();
                for (label, slots) in [
                    ("Material", &model.material_slots),
                    ("Texture", &model.texture_slots),
                ] {
                    for (slot, product) in slots {
                        writeln!(stdout, "{label} slot {slot:?} -> {product}")?;
                    }
                }
            }
            if !json && let Some(field) = &report.heightfield {
                writeln!(
                    io::stdout().lock(),
                    "NTER v1, {} rows × {} columns, XZ size {} × {}, height scale {}, height range {} to {}.",
                    field.rows,
                    field.columns,
                    field.size[0],
                    field.size[1],
                    field.height_scale,
                    field.height_range[0],
                    field.height_range[1],
                )?;
            }
            failure
        }
        InspectTarget::SchemaExample(component) => {
            let report = inspect_schema_example(project, &component)?;
            print_inspection(&report, json, &report.diagnostics, || {
                report.example_ron.clone().unwrap_or_default()
            })?
        }
        InspectTarget::SpatialDigest(scene) => {
            let report = inspect_spatial_digest(project, scene.as_deref())?;
            print_inspection(&report, true, &report.diagnostics, String::new)?
        }
        InspectTarget::SpatialQuery { scene, spec } => {
            let spec = load_spatial_query_spec(project, &spec)?;
            let report = inspect_spatial_query(project, scene.as_deref(), &spec)?;
            print_inspection(&report, true, &report.diagnostics, String::new)?
        }
    };
    Ok(exit_code(failure))
}

fn print_inspection(
    report: &impl Serialize,
    json: bool,
    diagnostics: &[Diagnostic],
    summary: impl FnOnce() -> String,
) -> io::Result<Option<FailureKind>> {
    let failure = FailureKind::from_diagnostics(diagnostics);
    if json {
        write_report(report, failure)?;
    } else {
        writeln!(io::stdout().lock(), "{}", summary())?;
        print_diagnostics(diagnostics)?;
    }
    Ok(failure)
}

fn print_diagnostics(diagnostics: &[Diagnostic]) -> io::Result<()> {
    write_diagnostics(&mut io::stderr().lock(), diagnostics)
}

fn write_diagnostics(stderr: &mut impl io::Write, diagnostics: &[Diagnostic]) -> io::Result<()> {
    for diagnostic in diagnostics {
        let level = match diagnostic.severity {
            DiagnosticSeverity::Error => "error",
            DiagnosticSeverity::Warning => "warning",
            DiagnosticSeverity::Info => "info",
        };
        write!(
            stderr,
            "{level}[{}]: {}",
            diagnostic.code, diagnostic.message
        )?;
        for (field, value) in [
            ("path", diagnostic.path.as_deref()),
            ("slot", diagnostic.slot.as_deref()),
            ("owner_path", diagnostic.owner_path.as_deref()),
        ] {
            if let Some(value) = value {
                write!(stderr, " {field}={value:?}")?;
            }
        }
        if let Some(product) = diagnostic.product_ref {
            write!(stderr, " product_ref={product}")?;
        }
        writeln!(stderr)?;
    }
    Ok(())
}

fn print_delivery_scenes(scenes: &[DeliveryScene]) -> io::Result<()> {
    write_delivery_scenes(&mut io::stdout().lock(), scenes)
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
    json: bool,
    run: impl FnOnce(
        &mut dyn FnMut() -> bool,
        &mut dyn FnMut(BuildEvent),
    ) -> Result<DeliveryReport, DeliveryError>,
) -> Result<ExitCode, Box<dyn Error>> {
    let interrupted = watch_interrupt()?;
    let console = WorkflowConsole::start()?;
    let mut diagnostics = Vec::new();
    let result = run(&mut || interrupted.load(Ordering::Relaxed), &mut |event| {
        if let BuildEvent::Diagnostic { diagnostic, .. } = &event {
            collect_build_diagnostics(diagnostic, &mut diagnostics);
        }
        console.build(event)
    });
    if json {
        let result = show_delivery(result, diagnostics, true);
        console.finish_bounded(&interrupted);
        return result;
    }
    console.finish(&interrupted);
    show_delivery(result, diagnostics, false)
}

#[cfg(feature = "delivery")]
fn show_delivery(
    result: Result<DeliveryReport, DeliveryError>,
    diagnostics: Vec<Diagnostic>,
    json: bool,
) -> Result<ExitCode, Box<dyn Error>> {
    show_delivery_to(
        result,
        diagnostics,
        json,
        &mut io::stdout(),
        &mut io::stderr(),
    )
}

#[cfg(feature = "delivery")]
fn show_delivery_to(
    result: Result<DeliveryReport, DeliveryError>,
    mut diagnostics: Vec<Diagnostic>,
    json: bool,
    stdout: &mut impl io::Write,
    stderr: &mut impl io::Write,
) -> Result<ExitCode, Box<dyn Error>> {
    diagnostics.sort_unstable();
    let report = match result {
        Ok(report) => report,
        Err(error) => {
            diagnostics.insert(0, Diagnostic::from(&error));
            let kind = FailureKind::from_diagnostics(&diagnostics).unwrap_or(FailureKind::Domain);
            if let DeliveryError::StaleBakedScene {
                delivery_scenes, ..
            } = &error
            {
                if json {
                    #[derive(Serialize)]
                    struct StaleDelivery<'a> {
                        #[serde(flatten)]
                        status: OperationStatus<'a>,
                        delivery_scenes: &'a [DeliveryScene],
                    }
                    write_report(
                        &StaleDelivery {
                            status: OperationStatus::new(&diagnostics),
                            delivery_scenes,
                        },
                        Some(kind),
                    )?;
                } else {
                    write_diagnostics(stderr, &diagnostics)?;
                    write_delivery_scenes(stdout, delivery_scenes)?;
                }
            } else if json {
                write_report(&OperationStatus::new(&diagnostics), Some(kind))?;
            } else {
                write_diagnostics(stderr, &diagnostics)?;
            }
            return Ok(exit_code(Some(kind)));
        }
    };
    let mut report = report;
    diagnostics.append(&mut report.diagnostics);
    diagnostics.sort_unstable();
    diagnostics.dedup();
    let failure = FailureKind::from_diagnostics(&diagnostics);
    if json {
        #[derive(Serialize)]
        struct DeliveryOutput<'a> {
            #[serde(flatten)]
            status: OperationStatus<'a>,
            archive: Option<std::borrow::Cow<'a, str>>,
            asset_manifest: Option<std::borrow::Cow<'a, str>>,
            packs: Option<std::borrow::Cow<'a, str>>,
            segmented_bytes: Option<u64>,
            executable: Option<std::borrow::Cow<'a, str>>,
            #[serde(skip_serializing_if = "Option::is_none")]
            web_wasm: Option<&'a nara_cook::delivery::WebWasmReport>,
            #[serde(skip_serializing_if = "Option::is_none")]
            build: Option<&'a nara_cook::delivery::ExportBuildReport>,
            #[serde(skip_serializing_if = "Option::is_none")]
            export_profile: Option<&'a nara_project::workflow::ResolvedExportProfile>,
            bytes: u64,
            assets: usize,
            cache_hits: usize,
            cache_misses: usize,
            delivery_scenes: &'a [DeliveryScene],
        }
        let segmented = report.segmented.as_ref();
        write_report(
            &DeliveryOutput {
                status: OperationStatus::new(&diagnostics),
                archive: report
                    .archive
                    .ends_with("game.npak")
                    .then(|| report.archive.to_string_lossy()),
                asset_manifest: segmented.map(|assets| assets.manifest.to_string_lossy()),
                packs: segmented.map(|assets| assets.packs.to_string_lossy()),
                segmented_bytes: segmented.map(|assets| assets.bytes),
                executable: report.executable.as_deref().map(Path::to_string_lossy),
                web_wasm: report.web_wasm.as_ref(),
                build: report.build.as_ref(),
                export_profile: report.export_profile.as_ref(),
                bytes: report.bytes,
                assets: report.assets,
                cache_hits: report.cache_hits,
                cache_misses: report.cache_misses,
                delivery_scenes: &report.delivery_scenes,
            },
            failure,
        )?;
        return Ok(exit_code(failure));
    }
    write_diagnostics(stderr, &diagnostics)?;
    write_delivery_scenes(stdout, &report.delivery_scenes)?;
    if failure.is_some() {
        return Ok(exit_code(failure));
    }
    writeln!(
        stdout,
        "Cooked {} assets into {} ({} bytes, {} cache hits, {} cache misses).",
        report.assets,
        report.archive.display(),
        report.bytes,
        report.cache_hits,
        report.cache_misses,
    )?;
    if let Some(assets) = &report.segmented {
        writeln!(
            stdout,
            "Segmented assets at {} and {} ({} bytes).",
            assets.manifest.display(),
            assets.packs.display(),
            assets.bytes
        )?;
    }
    if let Some(executable) = report.executable {
        writeln!(stdout, "Exported {}.", executable.display())?;
    }
    if let Some(wasm) = report.web_wasm {
        writeln!(stdout, "Wasm size is {} bytes.", wasm.bytes)?;
        for variant in [wasm.brotli, wasm.gzip] {
            writeln!(
                stdout,
                "Exported {} ({} bytes).",
                variant.path.display(),
                variant.bytes
            )?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn play(
    project: &Path,
    options: &PlayOptions,
    game_args: &[OsString],
) -> Result<ExitCode, Box<dyn Error>> {
    let package = CargoPackage::read(project)?;
    let binary = options
        .binary
        .as_deref()
        .unwrap_or_else(|| package.default_binary());
    let mut features: Vec<_> = package
        .required_features(binary)
        .iter()
        .chain(&options.features)
        .map(String::as_str)
        .collect();
    if options.source {
        if !package.has_feature("source") {
            return Err("nara dev requires a project with a `source` Cargo feature".into());
        }
        features.extend(
            ["desktop", "source", "hot-reload"]
                .into_iter()
                .filter(|name| package.has_feature(name)),
        );
    }
    features.sort_unstable();
    features.dedup();
    let request = BuildRequest {
        features: &features,
        release: options.release,
        no_default_features: options.source,
        ..BuildRequest::new(project, package.name(), binary)
    };
    let interrupted = watch_interrupt()?;
    let stop_requested = || interrupted.load(Ordering::Relaxed);
    let console = WorkflowConsole::start()?;
    let trust = ProjectTrust::Trusted;
    let result = (|| {
        let executable = match build_interruptible(&request, trust, stop_requested, |event| {
            console.build(event)
        }) {
            Err(BuildError::Interrupted) => return Ok(exit_code(Some(FailureKind::Tool))),
            result => result?,
        };
        if stop_requested() {
            return Ok(exit_code(Some(FailureKind::Tool)));
        }
        let status = PlayProcess::launch(project, &executable, game_args, trust)?
            .wait_interruptible(stop_requested, |line| console.game(line))?;
        if stop_requested() {
            return Ok(exit_code(Some(FailureKind::Tool)));
        }
        Ok(exit_code(match status.code() {
            Some(0) => None,
            Some(_) => Some(FailureKind::Domain),
            None => Some(FailureKind::Tool),
        }))
    })();
    console.finish(&interrupted);
    result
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

struct WorkflowConsole {
    sender: Option<SyncSender<ConsoleEvent>>,
    omitted: Arc<AtomicUsize>,
    writer: Option<JoinHandle<()>>,
}

impl WorkflowConsole {
    fn start() -> io::Result<Self> {
        let (sender, receiver) = sync_channel(256);
        let omitted = Arc::new(AtomicUsize::new(0));
        let skipped = Arc::clone(&omitted);
        let writer = thread::Builder::new()
            .name("nara-console".into())
            .spawn(move || {
                for event in receiver {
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

    fn finish(self, interrupted: &AtomicBool) {
        self.drain(interrupted, None);
    }

    fn finish_bounded(self, interrupted: &AtomicBool) {
        self.drain(interrupted, Some(Duration::from_millis(150)));
    }

    fn drain(mut self, interrupted: &AtomicBool, timeout: Option<Duration>) {
        drop(self.sender.take());
        let Some(writer) = self.writer.take() else {
            return;
        };
        let started = std::time::Instant::now();
        while !writer.is_finished()
            && !interrupted.load(Ordering::Relaxed)
            && timeout.is_none_or(|timeout| started.elapsed() < timeout)
        {
            thread::sleep(Duration::from_millis(10));
        }
        if writer.is_finished() {
            let _ = writer.join();
        }
    }
}

impl Drop for WorkflowConsole {
    fn drop(&mut self) {
        drop(self.sender.take());
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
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
    #[test]
    fn delivery_displays_error_diagnostics_and_scene_status_on_failure() {
        let id = "0193a100-1111-7000-8000-000000000201".parse().unwrap();
        let report = DeliveryReport {
            archive: ".nara/game.npak".into(),
            pso_manifest: None,
            pso_manifest_cooked: None,
            segmented: None,
            executable: None,
            web_wasm: None,
            build: None,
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
        };
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let code =
            show_delivery_to(Ok(report), Vec::new(), false, &mut stdout, &mut stderr).unwrap();
        assert_eq!(code, ExitCode::from(1));
        assert!(String::from_utf8(stderr).unwrap().contains("asset invalid"));
        let stdout = String::from_utf8(stdout).unwrap();
        assert!(stdout.contains("level.scene.ron"));
        assert!(!stdout.contains("Cooked"));
    }

    #[test]
    fn console_closes_and_joins_its_writer_during_unwind() {
        let completed = Arc::new(AtomicBool::new(false));
        let result = std::panic::catch_unwind(|| {
            let (sender, receiver) = sync_channel::<ConsoleEvent>(1);
            let worker_completed = completed.clone();
            let _console = WorkflowConsole {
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
