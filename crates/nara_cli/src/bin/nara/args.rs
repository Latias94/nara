use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use nara_cook::process::ProjectTrust;
pub(super) use nara_project::workflow::session::{AssetMode, RunOptions};
use nara_project::workflow::{
    DevLaunchMode,
    catalog::{FindQuery, FindTopic},
    clean::CleanOptions,
    events::EventChannel,
    mcp::McpOptions,
    replay::{ReplayRunOptions, ReplayVerification},
    verify::{VerifyOptions, VerifySuite},
};
#[cfg(test)]
use std::env;
#[cfg(any(test, feature = "delivery"))]
use std::time::Duration;
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

mod asset;
#[cfg(feature = "delivery")]
mod capture;
mod command;
mod discovery;
mod inspect;
mod resolve;
mod session;
mod verification;

use asset::{AssetCommand, asset_command};
#[cfg(feature = "delivery")]
use capture::{CaptureCommand, capture_command};
pub(super) use command::{CheckOptions, Command, InspectTarget, ReplayFlags};
use inspect::{InspectArgs, inspect_target};
use resolve::{absolute, infer_package, make_global, parse_duration, project, validate_paths};
use session::{SessionCommand, session_command};
use verification::{ReplayCommand, VerifyCommand, VerifySuiteArg, replay_command, verify_command};

#[derive(Default, Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) enum Format {
    #[default]
    Human,
    Short,
    Json,
    JsonLines,
}
#[derive(Default, Debug)]
pub(crate) struct Global {
    pub(super) console_drain: std::cell::Cell<super::DrainStatus>,
    pub project: Option<PathBuf>,
    pub trusted: bool,
    pub format: Format,
    pub color: Option<bool>,
    pub quiet: bool,
    pub verbose: bool,
    pub deny_warnings: bool,
}
impl Global {
    pub fn machine(&self) -> bool {
        matches!(self.format, Format::Json | Format::JsonLines)
    }
}

#[derive(Parser, Debug)]
#[command(
    name = "nara",
    version,
    about = "Create, inspect, build and verify Nara projects",
    disable_help_subcommand = true,
    infer_subcommands = false
)]
struct Cli {
    #[command(flatten)]
    global: GlobalArgs,
    #[command(subcommand)]
    command: Option<CliCommand>,
}
#[derive(Args, Debug, Default)]
struct GlobalArgs {
    #[arg(
        short = 'p',
        long,
        global = true,
        env = "NARA_PROJECT_ROOT",
        hide_env_values = true,
        value_name = "DIR",
        default_value = "."
    )]
    project: PathBuf,
    /// Emit a single JSON report on stdout.
    #[arg(long, global = true, conflicts_with = "format")]
    json: bool,
    /// Output format (default: human).
    #[arg(long, global = true, value_enum)]
    format: Option<CliFormat>,
    #[arg(long,global=true,value_enum,default_value_t=CliColor::Auto)]
    color: CliColor,
    #[arg(short = 'q', long, global = true, conflicts_with = "verbose")]
    quiet: bool,
    #[arg(short = 'v', long, global = true, conflicts_with = "quiet")]
    verbose: bool,
    #[arg(long, global = true)]
    deny_warnings: bool,
    /// Permit execution of reviewed project code.
    #[arg(long, global = true)]
    trusted: bool,
}
#[derive(Clone, Copy, Debug, Default, ValueEnum)]
enum CliFormat {
    #[default]
    Human,
    Short,
    Json,
    JsonLines,
}
#[derive(Clone, Copy, Debug, Default, ValueEnum)]
enum CliColor {
    #[default]
    Auto,
    Always,
    Never,
}
#[derive(Clone, Copy, Debug, ValueEnum)]
enum Launch {
    Windowed,
    Offscreen,
    Headless,
}
impl From<Launch> for DevLaunchMode {
    fn from(v: Launch) -> Self {
        match v {
            Launch::Windowed => Self::Windowed,
            Launch::Offscreen => Self::Offscreen,
            Launch::Headless => Self::Headless,
        }
    }
}
#[derive(Clone, Copy, Debug, ValueEnum)]
enum Template {
    #[value(name = "2d")]
    TwoD,
    #[value(name = "3d")]
    ThreeD,
}
#[derive(Clone, Copy, Debug, ValueEnum)]
enum Scope {
    All,
    Assets,
    Scenes,
    Schemas,
    Ui,
    Shaders,
}
#[cfg(feature = "delivery")]
#[derive(Clone, Copy, Debug, ValueEnum)]
enum Target {
    Host,
    Web,
}
#[derive(Subcommand, Debug)]
enum CliCommand {
    /// Create a starter project.
    New(NewArgs),
    /// Validate project data and optionally apply safe fixes.
    Check(CheckArgs),
    /// Build and launch a game.
    Run(RunArgs),
    /// Cook runtime assets.
    #[cfg(feature = "delivery")]
    Build {
        /// Select a named delivery preset, as for export.
        #[arg(long)]
        preset: Option<String>,
    },
    /// Package a desktop or WebGPU build.
    #[cfg(feature = "delivery")]
    Export(ExportArgs),
    /// Remove selected caches and project artifacts.
    Clean(CleanArgs),
    /// Generate project sources or check for drift.
    Codegen(CodegenArgs),
    /// Read project, scene and asset metadata.
    Inspect {
        #[command(subcommand)]
        command: InspectArgs,
    },
    /// Search the engine catalog.
    Find(FindArgs),
    /// Explain a diagnostic code.
    Explain { diagnostic_code: String },
    /// Inspect and edit authored assets.
    Asset {
        #[command(subcommand)]
        command: AssetCommand,
    },
    /// Compile Fret UI documents.
    Ui {
        #[command(subcommand)]
        command: UiCommand,
    },
    /// Run static, gameplay, performance or budget checks.
    #[command(arg_required_else_help = true)]
    Verify {
        /// Run a suite with its default options. Use a subcommand for suite-specific flags.
        #[arg(long, value_enum)]
        suite: Option<VerifySuiteArg>,
        #[command(subcommand)]
        command: Option<VerifyCommand>,
    },
    /// Compare logs or run a verification probe.
    Replay {
        #[command(subcommand)]
        command: ReplayCommand,
    },
    /// Capture scenes and UI, compare images or collect budgets.
    #[cfg(feature = "delivery")]
    Capture {
        #[command(subcommand)]
        command: CaptureCommand,
    },
    /// Start and control a supervised game.
    Session {
        #[command(subcommand)]
        command: SessionCommand,
    },
    /// Serve project tools over JSON-RPC.
    #[command(subcommand)]
    Mcp(McpArgs),
    /// Generate shell completions.
    Completions { shell: Shell },
    /// Show command help or a machine-readable schema.
    Help(HelpArgs),
    #[command(name = "__probe-worker", hide = true)]
    ProbeWorker,
}
#[derive(Clone, Copy, Debug, ValueEnum)]
enum Shell {
    Bash,
    Zsh,
    Fish,
    Powershell,
}
#[derive(Args, Debug)]
struct HelpArgs {
    #[arg(value_name = "COMMAND")]
    path: Vec<String>,
}
#[derive(Args, Debug)]
struct NewArgs {
    destination: PathBuf,
    #[arg(long = "engine-path")]
    engine_path: PathBuf,
    #[arg(long)]
    package: Option<String>,
    #[arg(long,value_enum,default_value_t=Template::TwoD)]
    template: Template,
}
#[derive(Args, Debug)]
struct CheckArgs {
    #[arg(long,value_enum,default_value_t=Scope::All)]
    scope: Scope,
    #[arg(long)]
    scene: Option<String>,
    #[arg(long)]
    fix: bool,
    #[arg(long, requires = "fix")]
    dry_run: bool,
    #[arg(long)]
    max_diagnostics: Option<usize>,
}
#[derive(Args, Debug)]
struct RunArgs {
    #[arg(long, value_enum)]
    mode: Option<Launch>,
    #[arg(long, conflicts_with = "cooked")]
    source: bool,
    #[arg(long, conflicts_with = "source")]
    cooked: bool,
    #[arg(long)]
    bin: Option<String>,
    #[arg(short = 'F', long, value_delimiter = ',')]
    features: Vec<String>,
    #[arg(long)]
    release: bool,
    #[arg(last = true)]
    game_args: Vec<OsString>,
}
#[cfg(feature = "delivery")]
#[derive(Args, Debug)]
struct ExportArgs {
    #[arg(long, value_enum)]
    target: Option<Target>,
    #[arg(long)]
    preset: Option<String>,
    #[arg(short = 'o', long)]
    out: Option<PathBuf>,
    #[arg(long)]
    force: bool,
    #[arg(long)]
    unlocked: bool,
}
#[derive(Args, Debug)]
struct CleanArgs {
    #[arg(long)]
    cache: bool,
    #[arg(long)]
    cook: bool,
    #[arg(long)]
    rebuild: bool,
    #[arg(long)]
    run: bool,
    #[arg(long)]
    trash: bool,
    #[arg(long)]
    local: bool,
    #[arg(long)]
    all: bool,
    #[arg(long)]
    shared_cache: bool,
    #[arg(long)]
    gpu_cache: bool,
    #[arg(long)]
    dry_run: bool,
}
#[derive(Args, Debug)]
struct CodegenArgs {
    #[arg(long)]
    check: bool,
    #[arg(long)]
    editor_ipc_dir: Option<PathBuf>,
}
#[derive(Args, Debug)]
struct FindArgs {
    topic: Option<String>,
    query: Option<String>,
    #[arg(long)]
    limit: Option<usize>,
}
#[derive(Subcommand, Debug)]
enum UiCommand {
    Compile {
        input: PathBuf,
        #[arg(short = 'o', long)]
        out: PathBuf,
        #[arg(long)]
        check: bool,
    },
}
#[derive(Subcommand, Debug)]
enum McpArgs {
    Serve {
        #[arg(long)]
        editor_ipc: bool,
    },
}
impl CliCommand {
    fn uses_project(&self) -> bool {
        match self {
            Self::Help(_)
            | Self::Completions { .. }
            | Self::New(_)
            | Self::Find(_)
            | Self::Explain { .. }
            | Self::Ui { .. }
            | Self::ProbeWorker
            | Self::Asset {
                command: AssetCommand::ShaderScaffold { .. },
            }
            | Self::Replay {
                command: ReplayCommand::Compare { .. },
            } => false,
            #[cfg(feature = "delivery")]
            Self::Capture {
                command: CaptureCommand::Diff { .. },
            } => false,
            #[cfg(feature = "delivery")]
            Self::Capture {
                command: CaptureCommand::Budget { input, .. },
            } => !input
                .archive
                .as_ref()
                .is_some_and(|path| path.is_absolute()),
            _ => true,
        }
    }
}

fn run_options(a: RunArgs, supervised: bool) -> (RunOptions, Vec<OsString>) {
    (
        RunOptions {
            binary: a.bin,
            features: a.features,
            release: a.release,
            assets: if a.source {
                AssetMode::Source
            } else if a.cooked {
                AssetMode::Cooked
            } else {
                AssetMode::Project
            },
            mode: a.mode.map(Into::into),
            supervised,
        },
        a.game_args,
    )
}
pub(super) enum ParseError {
    Display(String),
    Usage(String),
    Trust(&'static str),
}
pub(super) fn parse_with(
    input: impl IntoIterator<Item = OsString>,
    out: &mut Global,
) -> Result<Command, ParseError> {
    let args: Vec<_> = input.into_iter().collect();
    nara_capture_args::check_globals(&args).map_err(ParseError::Usage)?;
    let mut matches = Cli::command()
        .try_get_matches_from(std::iter::once(OsString::from("nara")).chain(args))
        .map_err(|e| {
            if e.use_stderr() {
                ParseError::Usage(e.to_string())
            } else {
                ParseError::Display(e.to_string())
            }
        })?;
    validate_paths(&matches, "")?;
    let parsed =
        Cli::from_arg_matches_mut(&mut matches).map_err(|e| ParseError::Usage(e.to_string()))?;
    // clap evaluates conflicts within each command level. Recheck propagated globals.
    if parsed.global.json && parsed.global.format.is_some() {
        return Err(ParseError::Usage("--json conflicts with --format".into()));
    }
    if parsed.global.quiet && parsed.global.verbose {
        return Err(ParseError::Usage("--quiet conflicts with --verbose".into()));
    }
    let command = parsed
        .command
        .unwrap_or(CliCommand::Help(HelpArgs { path: vec![] }));
    *out = make_global(parsed.global, command.uses_project())?;
    let g = &*out;
    let p = project(g);
    let c = match command {
        CliCommand::Help(a) => discovery::help(&a.path)?,
        CliCommand::Completions { shell } => Command::Completions(match shell {
            Shell::Bash => clap_complete::Shell::Bash,
            Shell::Zsh => clap_complete::Shell::Zsh,
            Shell::Fish => clap_complete::Shell::Fish,
            Shell::Powershell => clap_complete::Shell::PowerShell,
        }),
        CliCommand::ProbeWorker => {
            return Err(ParseError::Usage(
                "internal worker must be launched directly".into(),
            ));
        }
        CliCommand::New(a) => Command::New {
            destination: absolute(a.destination.clone()),
            package: a
                .package
                .map_or_else(|| infer_package(&a.destination), Ok)
                .map_err(ParseError::Usage)?,
            checkout: absolute(a.engine_path),
            template: match a.template {
                Template::TwoD => nara_project::workflow::StarterTemplate::TwoD,
                Template::ThreeD => nara_project::workflow::StarterTemplate::ThreeD,
            },
        },
        CliCommand::Check(a) if a.fix && !matches!(a.scope, Scope::All | Scope::Assets) => {
            return Err(ParseError::Usage(
                "--fix requires --scope assets or all".into(),
            ));
        }
        CliCommand::Check(a) => Command::Check {
            project: p,
            options: CheckOptions {
                scope: Some(format!("{:?}", a.scope).to_ascii_lowercase()),
                fix: a.fix,
                dry_run: a.dry_run,
                max: a.max_diagnostics,
                scene: a.scene,
            },
        },
        CliCommand::Run(a)
            if a.cooked
                && a.features
                    .iter()
                    .any(|f| matches!(f.as_str(), "source" | "hot-reload")) =>
        {
            return Err(ParseError::Usage(
                "--cooked conflicts with source features".into(),
            ));
        }
        CliCommand::Run(a) => {
            let (o, ga) = run_options(a, false);
            Command::Run {
                project: p,
                options: o,
                game_args: ga,
            }
        }
        #[cfg(feature = "delivery")]
        CliCommand::Build { preset } => Command::Cook {
            preset,
            project: p,
            trusted: g.trusted,
        },
        #[cfg(feature = "delivery")]
        CliCommand::Export(_) if !g.trusted => return Err(ParseError::Trust("export")),
        #[cfg(feature = "delivery")]
        CliCommand::Export(a) => Command::Export {
            project: p,
            output: a.out.map(absolute),
            options: nara_project::workflow::ExportOptions {
                target: a.target.map(|t| match t {
                    Target::Host => nara_project::workflow::ExportTarget::Host,
                    Target::Web => nara_project::workflow::ExportTarget::Web,
                }),
                preset: a.preset,
                force: a.force,
                lockfile: if a.unlocked {
                    nara_cook::cargo::LockfilePolicy::Unlocked
                } else {
                    nara_cook::cargo::LockfilePolicy::Locked
                },
            },
        },
        CliCommand::Clean(a) => Command::Clean {
            project: p,
            options: CleanOptions {
                cache: a.cache,
                cook: a.cook,
                rebuild: a.rebuild,
                run: a.run,
                trash: a.trash,
                local: a.local,
                all: a.all,
                shared_cache: a.shared_cache,
                gpu_cache: a.gpu_cache,
                dry_run: a.dry_run,
            },
        },
        CliCommand::Codegen(a) => Command::Codegen {
            project: p,
            check: a.check,
            editor_ipc: a.editor_ipc_dir,
        },
        CliCommand::Inspect {
            command: InspectArgs::Schema { example: None },
        } => Command::Schema {
            project: p,
            refresh: false,
        },
        CliCommand::Inspect { command: a } => Command::Inspect {
            project: p,
            target: inspect_target(a)?,
        },
        CliCommand::Find(a) => {
            let topic = a.topic.as_deref().and_then(FindTopic::parse);
            if topic.is_none() && a.query.is_some() {
                return Err(ParseError::Usage(format!(
                    "unknown find topic {}",
                    a.topic.as_deref().unwrap_or_default()
                )));
            }
            Command::Find(FindQuery {
                topic,
                query: if topic.is_some() {
                    a.query
                } else {
                    a.topic.or(a.query)
                },
                limit: a.limit,
            })
        }
        CliCommand::Explain { diagnostic_code } => Command::Explain(diagnostic_code),
        CliCommand::Asset { command: a } => asset_command(a, &p)?,
        CliCommand::Ui {
            command: UiCommand::Compile { input, out, check },
        } => Command::UiCompile {
            input: absolute(input),
            output: absolute(out),
            check,
        },
        CliCommand::Verify { command, suite } => verify_command(command, suite, &p, g.trusted)?,
        CliCommand::Replay { command: a } => replay_command(a, &p, g.trusted)?,
        #[cfg(feature = "delivery")]
        CliCommand::Capture { command: a } => capture_command(a, g)?,
        CliCommand::Session { command: a } => session_command(a, &p)?,
        CliCommand::Mcp(McpArgs::Serve { editor_ipc }) => Command::Mcp {
            project: p,
            options: McpOptions {
                trusted: g.trusted,
                editor_ipc,
            },
        },
    };
    if !g.trusted && matches!(&c,Command::Mcp{options,..} if options.editor_ipc) {
        return Err(ParseError::Trust("--editor-ipc"));
    }
    if !g.trusted
        && matches!(
            &c,
            Command::Run { .. }
                | Command::Schema { refresh: true, .. }
                | Command::Inspect {
                    target: InspectTarget::Prefab(..),
                    ..
                }
        )
    {
        return Err(ParseError::Trust("this operation"));
    }
    Ok(c)
}
pub(super) fn completion_command() -> clap::Command {
    // Some clap_complete generators include hidden subcommands in their scripts.
    let root = Cli::command();
    clap::Command::new("nara")
        .disable_help_subcommand(true)
        .version(env!("CARGO_PKG_VERSION"))
        .args(root.get_arguments().cloned())
        .subcommands(
            root.get_subcommands()
                .filter(|cmd| !cmd.is_hide_set())
                .cloned(),
        )
}

pub(super) fn distance(a: &str, b: &str) -> usize {
    let mut row: Vec<_> = (0..=b.chars().count()).collect();
    for (i, x) in a.chars().enumerate() {
        let mut diag = row[0];
        row[0] = i + 1;
        for (j, y) in b.chars().enumerate() {
            let prev = row[j + 1];
            row[j + 1] = (diag + usize::from(x != y)).min(row[j] + 1).min(prev + 1);
            diag = prev;
        }
    }
    row[row.len() - 1]
}

#[cfg(test)]
mod paths;
