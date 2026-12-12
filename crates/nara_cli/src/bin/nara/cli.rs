use std::{
    env,
    error::Error,
    ffi::OsString,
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
use nara_cook::delivery::{DeliveryError, DeliveryReport, cook_project, export_project_for_target};
#[cfg(feature = "delivery")]
use nara_cook::diagnostics::collect_build_diagnostics;
use nara_cook::{
    cargo::{BuildDiagnostic, BuildError, BuildEvent, BuildRequest, build_interruptible},
    check::check_project_with_options,
    diagnostics::{DIAGNOSTICS_SCHEMA_VERSION, Diagnostic, DiagnosticSeverity, diagnostics_ok},
    process::{OutputLine, OutputStream, ProjectTrust},
    project::{CargoPackage, ProjectCheckError},
    schema::{
        SCHEMA_BINARY, SCHEMA_CACHE_PATH, SchemaCacheError, read_schema_cache,
        refresh_schema_interruptible,
    },
};
#[cfg(feature = "delivery")]
use nara_project::workflow::shot::capture_project;
use nara_project::{
    play::PlayProcess,
    workflow::{
        create_project_with_template,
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
  nara new <destination> --nara-checkout <path> [--package <name>] [--template <2d|3d>]
  nara check [project] [--fix-sidecars] [--json]
  nara inspect [project] [--scene <path|uuid> | --asset <path|uuid> | --schema-example <component_type>] [--json]
  nara inspect [project] [--scene <path|uuid>] (--spatial-digest | --spatial-query <json-or-path>)
  nara verify [project] [--suite <static|gameplay|perf|all|budget>] [--scene <path|uuid>] [--trusted] [--json]
    --scene selects authored scenes for static and perf checks.
    Gameplay uses --log <expected.json> or replay.json in the project directory.
    Perf options: --max-entities, --max-assets, --max-source-bytes, --max-archive-bytes,
    --max-cooked-products, --helper, --max-draw-calls, --max-frame-ns, --baseline-draw-calls.
  nara verify [project] --budget (--budget-report <snapshot-or-trace.json> | --trusted [--helper <path>]) [--json]
    --budget-file <limits.ron|json> overrides nara.toml [verify.budget]. Flags override both.
    --max-vram-mb <MiB>, --max-steady-gpu-allocs <N>, --max-frame-p95-ms <ms>,
    --max-entities <N>, --max-resident-assets <N>, --trace-out <path.trace.json>.
    A budget probe runs in the project directory with --budget --json and optional --scene.
    Add --suite to include its checks alongside the runtime budget gate.
  nara mcp serve [project] [--trusted] [--editor-ipc]
  nara schema [project] [--trusted]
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

Project commands use the current directory by default. See `nara <command> --help`.
New creates a 2D starter by default. Dev builds and runs the game with source assets.
Check validates project manifests and sidecars. Pass --fix-sidecars to create missing sidecars.
Inspect reads manifests, assets, and cached schemas without changing the project.
Schema reads the last cache by default. With --trusted it builds and runs the exporter.
Play builds and runs Cargo's default-run target or game, with the target's
declared required features. Trusted commands can execute project code.
";

#[cfg(feature = "delivery")]
const DELIVERY_HELP: &str = "
Delivery:
  nara cook [project] [--trusted] [--json]
  nara bake-lighting [project | --project <dir>] [--scene <path|uuid>] [--samples <u32>] [--bounces <u32>]
    [--atlas-size <u32>] [--output-dir <dir>] [--include-direct] [--dry-run] [--json]
    Bakes HDR scenes to <assets>/baked-lighting by default. Relative paths use the project directory.
    --include-direct transfers static punctual and ambient lighting to the bake and removes
    those lights from the baked scene copy.
  nara shot [project] --out <image.png> [--scene <path|uuid>] [--archive <path.npak> | --cook [--trusted]] [--helper <path>] [--timeout-secs <seconds>] [--json]
    Capture options: --width, --height, --steps, --frames, --fixed-dt-ms, --camera-3d,
    --camera-2d, --camera <uuid|name|2d:override|3d:override> (repeatable),
    --aov <3d.depth|3d.normal|entity_id> and --probe <zfight|missing_mat|luma_hist> (repeatable),
    --default-light, --color-conversion, --backend, --compare, --channel-tolerance,
    --max-channel-diff, --max-mean-abs-error, --max-outlier-ratio.
  nara export [project] [--target <host|web>] --out <new directory> --trusted [--force] [--json]

Cook uses the last compatible Schema cache unless --trusted refreshes it.
Cook writes .nara/game.npak, .nara/assets.manifest, and .nara/packs/.
Export builds with Cargo defaults disabled. Host export packages the executable,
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
            Err(error) if json => {
                if let Some(error) = error.downcast_ref::<InspectError>() {
                    return json_failure(error.diagnostics(), ExitCode::FAILURE);
                }
                let diagnostic = error.downcast_ref::<ProjectCheckError>().map_or_else(
                    || Diagnostic::error("nara.cli.failed", "cli", error.to_string()),
                    Diagnostic::from,
                );
                json_failure(&[diagnostic], ExitCode::FAILURE)
            }
            Err(error) => {
                let _ = writeln!(io::stderr().lock(), "error: {error}");
                ExitCode::FAILURE
            }
        },
        Err(error) if json => json_failure(
            &[Diagnostic::error(
                "nara.cli.invalid_arguments",
                "cli",
                error,
            )],
            usage_exit(&arguments),
        ),
        Err(error) => {
            let mut stderr = io::stderr().lock();
            let _ = writeln!(stderr, "error: {error}");
            if let Some(command) = arguments.first().and_then(|command| command.to_str()) {
                if help::subcommand(command).is_some() {
                    let _ = writeln!(stderr, "Run 'nara {command} --help' for usage.");
                } else {
                    let _ = writeln!(stderr, "Run 'nara --help' for usage.");
                }
            }
            usage_exit(&arguments)
        }
    }
}

fn usage_exit(arguments: &[OsString]) -> ExitCode {
    if arguments.first().is_some_and(|command| command == "verify") {
        ExitCode::FAILURE
    } else {
        ExitCode::from(2)
    }
}

fn execute(command: Command) -> Result<ExitCode, Box<dyn Error>> {
    match command {
        Command::Help => write!(io::stdout().lock(), "{HELP}{DELIVERY_HELP}")?,
        Command::SubcommandHelp(help) => write!(io::stdout().lock(), "{help}")?,
        Command::Version => writeln!(io::stdout().lock(), "nara {}", env!("CARGO_PKG_VERSION"))?,
        Command::New {
            destination,
            package,
            checkout,
            template,
        } => {
            create_project_with_template(&destination, &package, &checkout, template)?;
            writeln!(io::stdout().lock(), "Created {}.", destination.display())?;
        }
        Command::Check {
            project,
            options,
            json,
        } => {
            let diagnostics = check_project_with_options(&project, options)?;
            let ok = diagnostics_ok(&diagnostics);
            if json {
                write_json(&OperationStatus::new(&diagnostics))?;
            } else {
                print_diagnostics(&diagnostics)?;
                if ok {
                    writeln!(
                        io::stdout().lock(),
                        "Checked the project manifests and asset sidecars."
                    )?;
                }
            }
            if !ok {
                return Ok(ExitCode::FAILURE);
            }
        }
        Command::Inspect {
            project,
            target,
            json,
        } => return show_inspection(&project, target, json),
        Command::Schema { project, refresh } => {
            let catalog = if refresh {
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
                    |event| console.build(event),
                );
                console.finish(&interrupted);
                match result {
                    Err(SchemaCacheError::Interrupted) => return Ok(ExitCode::from(130)),
                    result => result?,
                }
            } else {
                read_schema_cache(&project)?.ok_or_else(|| {
                    format!("no Schema cache at {SCHEMA_CACHE_PATH}. Create it with `nara schema --trusted`")
                })?
            };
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
                let result = write_json(&report);
                console.finish_bounded(&interrupted);
                result?;
            } else {
                console.finish(&interrupted);
                print_diagnostics(&report.diagnostics)?;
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
            if json {
                write_json(&report)?;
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
            }
            return Ok(operation_exit(report.ok, report.interrupted));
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
            if json {
                let result = write_json(&report);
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
            return Ok(operation_exit(report.ok, report.interrupted));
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
                export_project_for_target(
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

fn show_replay(outcome: &ReplayOutcome, json: bool) -> Result<ExitCode, Box<dyn Error>> {
    if json {
        write_json(outcome)?;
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
    Ok(operation_exit(outcome.ok, outcome.interrupted))
}

fn operation_exit(ok: bool, interrupted: bool) -> ExitCode {
    if interrupted {
        ExitCode::from(130)
    } else if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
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

fn json_failure(diagnostics: &[Diagnostic], code: ExitCode) -> ExitCode {
    if let Err(error) = write_json(&OperationStatus::new(diagnostics)) {
        let _ = writeln!(io::stderr().lock(), "error: {error}");
    }
    code
}

fn show_inspection(
    project: &Path,
    target: InspectTarget,
    json: bool,
) -> Result<ExitCode, Box<dyn Error>> {
    let ok = match target {
        InspectTarget::Project => {
            let report = inspect_project(project)?;
            print_inspection(&report, json, &report.diagnostics, || {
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
            })?
        }
        InspectTarget::Scene(target) => {
            let report = inspect_scene(project, &target)?;
            print_inspection(&report, json, &report.diagnostics, || {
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
            })?
        }
        InspectTarget::Asset(target) => {
            let report = inspect_asset(project, &target)?;
            let ok = print_inspection(&report, json, &report.diagnostics, || {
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
            ok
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
    Ok(operation_exit(ok, false))
}

fn print_inspection(
    report: &impl Serialize,
    json: bool,
    diagnostics: &[Diagnostic],
    summary: impl FnOnce() -> String,
) -> io::Result<bool> {
    if json {
        write_json(report)?;
    } else {
        writeln!(io::stdout().lock(), "{}", summary())?;
        print_diagnostics(diagnostics)?;
    }
    Ok(diagnostics_ok(diagnostics))
}

fn print_diagnostics(diagnostics: &[Diagnostic]) -> io::Result<()> {
    let mut stderr = io::stderr().lock();
    for diagnostic in diagnostics {
        let level = match diagnostic.severity {
            DiagnosticSeverity::Error => "error",
            DiagnosticSeverity::Warning => "warning",
            DiagnosticSeverity::Info => "info",
        };
        writeln!(
            stderr,
            "{level}[{}]: {}",
            diagnostic.code, diagnostic.message
        )?;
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
    console.finish(&interrupted);
    diagnostics.sort_unstable();
    let report = match result {
        Ok(report) => report,
        Err(error) if json => {
            diagnostics.insert(0, Diagnostic::from(&error));
            let code = if error.is_interrupted() {
                ExitCode::from(130)
            } else {
                ExitCode::FAILURE
            };
            return Ok(json_failure(&diagnostics, code));
        }
        Err(error) if error.is_interrupted() => return Ok(ExitCode::from(130)),
        Err(error) => return Err(Box::new(error)),
    };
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
            bytes: u64,
            assets: usize,
            cache_hits: usize,
            cache_misses: usize,
        }
        let segmented = report.segmented.as_ref();
        write_json(&DeliveryOutput {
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
            bytes: report.bytes,
            assets: report.assets,
            cache_hits: report.cache_hits,
            cache_misses: report.cache_misses,
        })?;
        return Ok(operation_exit(diagnostics_ok(&diagnostics), false));
    }
    if !diagnostics_ok(&diagnostics) {
        return Ok(ExitCode::FAILURE);
    }
    let stdout = &mut io::stdout().lock();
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
            Err(BuildError::Interrupted) => return Ok(ExitCode::from(130)),
            result => result?,
        };
        if stop_requested() {
            return Ok(ExitCode::from(130));
        }
        let status = PlayProcess::launch(project, &executable, game_args, trust)?
            .wait_interruptible(stop_requested, |line| console.game(line))?;
        if stop_requested() {
            return Ok(ExitCode::from(130));
        }
        Ok(status
            .code()
            .and_then(|code| u8::try_from(code).ok())
            .map_or(ExitCode::FAILURE, ExitCode::from))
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
    sender: SyncSender<ConsoleEvent>,
    omitted: Arc<AtomicUsize>,
    writer: JoinHandle<()>,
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
            sender,
            omitted,
            writer,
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
        if matches!(self.sender.try_send(event), Err(TrySendError::Full(_))) {
            self.omitted.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn finish(self, interrupted: &AtomicBool) {
        self.drain(interrupted, None);
    }

    fn finish_bounded(self, interrupted: &AtomicBool) {
        self.drain(interrupted, Some(Duration::from_millis(150)));
    }

    fn drain(self, interrupted: &AtomicBool, timeout: Option<Duration>) {
        drop(self.sender);
        let started = std::time::Instant::now();
        while !self.writer.is_finished()
            && !interrupted.load(Ordering::Relaxed)
            && timeout.is_none_or(|timeout| started.elapsed() < timeout)
        {
            thread::sleep(Duration::from_millis(10));
        }
        if self.writer.is_finished() {
            let _ = self.writer.join();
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
