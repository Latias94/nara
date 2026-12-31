use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use nara_cook::process::ProjectTrust;
pub(super) use nara_project::workflow::session::{AssetMode, RunOptions};
use nara_project::workflow::{
    DevLaunchMode,
    catalog::{FindQuery, FindTopic},
    events::EventChannel,
    mcp::McpOptions,
    replay::{ReplayRunOptions, ReplayVerification},
    verify::{VerifyOptions, VerifySuite},
};
use nara_project::workflow::{
    asset::{SpriteOptions, TransactionOptions},
    clean::CleanOptions,
    session::SessionOptions,
};
use std::{
    env,
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    time::Duration,
};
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
#[derive(Debug, Default)]
pub(super) struct CheckOptions {
    pub scope: Option<String>,
    pub fix: bool,
    pub dry_run: bool,
    pub max: Option<usize>,
    pub scene: Option<String>,
}
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub(super) struct ReplayFlags {
    pub mode: Option<nara_dev_protocol::rebuild::ReplayExecutionMode>,
    pub drive: Option<nara_dev_protocol::rebuild::ReplayDriveMode>,
    pub continue_ticks: Option<u32>,
}
#[derive(Debug)]
pub(super) enum Command {
    Help(serde_json::Value, String),
    #[cfg(feature = "delivery")]
    ShaderCheck(PathBuf),
    Completions(clap_complete::Shell),
    Find(FindQuery),
    Explain(String),
    Codegen {
        project: PathBuf,
        check: bool,
        editor_ipc: Option<PathBuf>,
    },
    Session {
        project: PathBuf,
        options: SessionOptions,
    },
    Probe {
        project: PathBuf,
        path: String,
        ram: Option<u64>,
        plan: bool,
        target_height: Option<f32>,
    },
    Sprite {
        project: PathBuf,
        action: String,
        options: SpriteOptions,
    },
    Scaffold(String),
    Transaction {
        project: PathBuf,
        action: String,
        options: TransactionOptions,
    },
    UiCompile {
        input: PathBuf,
        output: PathBuf,
        check: bool,
    },
    New {
        destination: PathBuf,
        package: String,
        checkout: PathBuf,
        template: nara_project::workflow::StarterTemplate,
    },
    Check {
        project: PathBuf,
        options: CheckOptions,
    },
    Clean {
        project: PathBuf,
        options: CleanOptions,
    },
    Inspect {
        project: PathBuf,
        target: InspectTarget,
    },
    Schema {
        project: PathBuf,
        refresh: bool,
    },
    Run {
        project: PathBuf,
        options: RunOptions,
        game_args: Vec<OsString>,
    },
    ReplayCompare {
        expected: PathBuf,
        actual: PathBuf,
        verification: ReplayVerification,
    },
    Replay {
        project: PathBuf,
        log: PathBuf,
        options: ReplayRunOptions,
        flags: ReplayFlags,
        trust: ProjectTrust,
    },
    Verify {
        project: PathBuf,
        options: Box<VerifyOptions>,
    },
    Mcp {
        project: PathBuf,
        options: McpOptions,
    },
    #[cfg(feature = "delivery")]
    UiPreview {
        project: Option<PathBuf>,
        options: nara_project::workflow::shot::UiPreviewShotOptions,
    },
    #[cfg(feature = "delivery")]
    Auxiliary(nara_project::workflow::shot::AuxiliaryShot),
    #[cfg(feature = "delivery")]
    Capture {
        project: PathBuf,
        options: nara_project::workflow::shot::ShotOptions,
    },
    #[cfg(feature = "delivery")]
    BakeLighting {
        project: PathBuf,
        options: nara_bake_lighting::BakeLightingOptions,
    },
    #[cfg(feature = "delivery")]
    Cook {
        preset: Option<String>,
        project: PathBuf,
        trusted: bool,
    },
    #[cfg(feature = "delivery")]
    Export {
        project: PathBuf,
        output: Option<PathBuf>,
        options: nara_project::workflow::ExportOptions,
    },
}
#[derive(Debug)]
pub(super) enum InspectTarget {
    Project,
    Prefab(Option<String>, Option<nara_core::EntityUuid>),
    Scene(String),
    Asset(String),
    SchemaExample(String),
    SpatialDigest(Option<String>),
    SpatialQuery {
        scene: Option<String>,
        spec: String,
    },
    #[cfg(feature = "delivery")]
    ExportProfile(nara_project::workflow::ExportOptions),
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
    #[command(subcommand_negates_reqs = true)]
    Verify {
        /// Run a suite with its default options. Use a subcommand for suite-specific flags.
        #[arg(long, required = true, value_parser = verification::suite)]
        suite: Option<VerifySuite>,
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
struct StartArgs {
    #[arg(long, value_enum)]
    mode: Option<Launch>,
    #[arg(long)]
    source: bool,
    #[arg(long)]
    bin: Option<String>,
    #[arg(short = 'F', long, value_delimiter = ',')]
    features: Vec<String>,
    #[arg(long)]
    release: bool,
    #[arg(last = true)]
    game_args: Vec<OsString>,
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
#[derive(Subcommand, Debug)]
enum InspectArgs {
    Project,
    Scene {
        scene: String,
    },
    Asset {
        asset: String,
    },
    Space(SpaceArgs),
    Schema {
        #[arg(long)]
        example: Option<String>,
    },
    #[cfg(feature = "delivery")]
    ExportProfile {
        #[arg(long)]
        preset: Option<String>,
        #[arg(long, value_enum)]
        target: Option<Target>,
    },
    PrefabProvenance {
        #[arg(long)]
        scene: Option<String>,
        #[arg(long)]
        entity: Option<nara_core::EntityUuid>,
    },
}
#[derive(Args, Debug)]
#[command(group(clap::ArgGroup::new("selection").required(true).args(["digest","query"])))]
struct SpaceArgs {
    #[arg(long, conflicts_with = "query")]
    digest: bool,
    #[arg(long, conflicts_with = "digest")]
    query: Option<String>,
    #[arg(long)]
    scene: Option<String>,
}
#[derive(Args, Debug)]
struct FindArgs {
    topic: Option<String>,
    query: Option<String>,
    #[arg(long)]
    limit: Option<usize>,
}
#[derive(Subcommand, Debug)]
enum AssetCommand {
    Probe {
        path: PathBuf,
        #[arg(long,value_parser=clap::value_parser!(u64).range(1..=512))]
        max_ram_mb: Option<u64>,
    },
    Plan {
        path: PathBuf,
        #[arg(long,value_parser=positive)]
        target_height: Option<f32>,
        #[arg(long,value_parser=clap::value_parser!(u64).range(1..=512))]
        max_ram_mb: Option<u64>,
    },
    Apply(AssetApply),
    Mv(AssetMove),
    Cp(AssetMove),
    Recover {
        #[arg(long)]
        editor_ipc_dir: Option<PathBuf>,
    },
    SpriteSlice(SpriteSlice),
    SpriteAtlas(SpriteAtlas),
    ShaderScaffold {
        #[arg(value_parser=["2d","3d","post","ui"])]
        role: String,
    },
    #[cfg(feature = "delivery")]
    ShaderCheck {
        path: PathBuf,
    },
    #[cfg(feature = "delivery")]
    BakeLighting(BakeArgs),
    SchemaRefresh,
}
#[derive(Args, Debug)]
#[command(group(clap::ArgGroup::new("proposal").required(true).multiple(true).args(["settings","target_height"])))]
struct AssetApply {
    asset: PathBuf,
    #[arg(long)]
    settings: Option<String>,
    #[arg(long,value_parser=positive)]
    target_height: Option<f32>,
    #[arg(long)]
    dry_run: bool,
    #[arg(long)]
    overwrite: bool,
    #[arg(long)]
    editor_ipc_dir: Option<PathBuf>,
}
#[derive(Args, Debug)]
struct AssetMove {
    source: PathBuf,
    destination: PathBuf,
    #[arg(long)]
    dry_run: bool,
    #[arg(long)]
    overwrite: bool,
    #[arg(long)]
    editor_ipc_dir: Option<PathBuf>,
}
#[derive(Args, Debug)]
#[command(group(clap::ArgGroup::new("slice_mode").required(true).args(["cols","cell_width","alpha_islands"])))]
struct SpriteSlice {
    source: PathBuf,
    #[arg(long,requires="rows",value_parser=clap::value_parser!(u32).range(1..))]
    cols: Option<u32>,
    #[arg(long,requires="cols",value_parser=clap::value_parser!(u32).range(1..))]
    rows: Option<u32>,
    #[arg(long,requires="cell_height",value_parser=clap::value_parser!(u32).range(1..))]
    cell_width: Option<u32>,
    #[arg(long,requires="cell_width",value_parser=clap::value_parser!(u32).range(1..))]
    cell_height: Option<u32>,
    #[arg(long)]
    alpha_islands: bool,
    #[arg(short = 'o', long)]
    out: Option<PathBuf>,
    #[arg(long)]
    dry_run: bool,
    #[arg(long)]
    overwrite: bool,
}
#[derive(Args, Debug)]
struct SpriteAtlas {
    source_dir: PathBuf,
    #[arg(long)]
    padding: Option<u32>,
    #[arg(long)]
    extrude: Option<u32>,
    #[arg(long)]
    max_size: Option<u32>,
    #[arg(long)]
    allow_rotation: bool,
    #[arg(short = 'o', long)]
    out: Option<PathBuf>,
    #[arg(long)]
    dry_run: bool,
    #[arg(long)]
    overwrite: bool,
}
#[cfg(feature = "delivery")]
#[derive(Clone, Copy, Debug, ValueEnum)]
enum BakeMode {
    Indirect,
    Static,
    MixedShadowmask,
}
#[cfg(feature = "delivery")]
#[derive(Args, Debug)]
struct BakeArgs {
    #[arg(long)]
    scene: Option<String>,
    #[arg(long, default_value_t = 32,value_parser=clap::value_parser!(u32).range(1..))]
    samples: u32,
    #[arg(long, default_value_t = 2)]
    bounces: u32,
    #[arg(long, default_value_t = 256)]
    atlas_size: u32,
    #[arg(short = 'o', long)]
    out: Option<PathBuf>,
    #[arg(long, value_enum)]
    mode: Option<BakeMode>,
    #[arg(long)]
    directional: bool,
    #[arg(long)]
    include_direct: bool,
    #[arg(long)]
    pin_baked: bool,
    #[arg(long)]
    dry_run: bool,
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
mod verification;
use verification::{ReplayCommand, VerifyCommand, replay_command, verify_command};
#[cfg(feature = "delivery")]
mod capture;
#[cfg(feature = "delivery")]
use capture::{CaptureCommand, capture_command};
#[derive(Subcommand, Debug)]
enum SessionCommand {
    Start(StartArgs),
    Status,
    Pause,
    Resume,
    Rebuild(SessionRebuild),
    Stop,
    Step {
        #[arg(long)]
        ticks: Option<u32>,
    },
    Observe {
        #[arg(long)]
        view: String,
        #[arg(long)]
        filter: Option<String>,
    },
    Run(SessionOp),
    Patch(SessionPatch),
    Sync(SessionSync),
    Checkpoint(SessionCheckpoint),
    Events(SessionEvents),
}
#[derive(Args, Debug)]
struct SessionRebuild {
    #[arg(long,value_parser=["regression","reconstruction"])]
    mode: Option<String>,
    #[arg(long,value_parser=["batch","per-tick","host-frame"])]
    drive: Option<String>,
    #[arg(long)]
    bin: Option<String>,
    #[arg(long)]
    replay: Option<PathBuf>,
    #[arg(long)]
    target_tick: Option<u64>,
    #[arg(long)]
    release: bool,
}
#[derive(Args, Debug)]
struct SessionOp {
    #[arg(long)]
    op: String,
    #[arg(long)]
    ticks: Option<u32>,
    #[arg(long)]
    payload: Option<String>,
}
#[derive(Args, Debug)]
struct SessionPatch {
    #[arg(long)]
    op: String,
    #[arg(long)]
    payload: String,
}
#[derive(Args, Debug)]
struct SessionSync {
    #[arg(long,value_parser=["observed","applied","presented"])]
    stage: String,
    #[arg(long)]
    path: Vec<String>,
    #[arg(long,value_parser=parse_duration)]
    timeout: Option<Duration>,
}
#[derive(Args, Debug)]
struct SessionCheckpoint {
    #[arg(long)]
    op: String,
    #[arg(long)]
    checkpoint_id: Option<u64>,
}
#[derive(Args, Debug)]
struct SessionEvents {
    #[arg(long)]
    since: Option<u64>,
    #[arg(long)]
    limit: Option<usize>,
    #[arg(long)]
    channel: Vec<String>,
}
#[derive(Subcommand, Debug)]
enum McpArgs {
    Serve {
        #[arg(long)]
        editor_ipc: bool,
    },
}
fn positive(s: &str) -> Result<f32, String> {
    s.parse::<f32>()
        .ok()
        .filter(|v| v.is_finite() && *v > 0.)
        .ok_or_else(|| "expected positive finite height".into())
}
pub(super) fn parse_duration(value: &str) -> Result<Duration, String> {
    let mut total = 0.0;
    let mut rest = value;
    while !rest.is_empty() {
        let digits = rest
            .find(|c: char| !c.is_ascii_digit() && c != '.')
            .unwrap_or(rest.len());
        if digits == 0 {
            return Err("duration requires a number and unit".into());
        }
        let n: f64 = rest[..digits].parse().map_err(|_| "invalid duration")?;
        rest = &rest[digits..];
        let len = if rest.starts_with("ms") {
            2
        } else if rest.starts_with(['s', 'm', 'h']) {
            1
        } else {
            return Err("duration units are ms, s, m, or h".into());
        };
        total += n * match &rest[..len] {
            "ms" => 0.001,
            "s" => 1.0,
            "m" => 60.0,
            "h" => 3600.0,
            _ => unreachable!(),
        };
        rest = &rest[len..]
    }
    if !(0.001..=3600.).contains(&total) {
        return Err("duration must be between 1ms and 1h".into());
    }
    Duration::try_from_secs_f64(total).map_err(|_| "duration is out of range".into())
}
fn absolute(p: PathBuf) -> PathBuf {
    if p.is_absolute() {
        p
    } else {
        env::current_dir().unwrap_or_default().join(p)
    }
}
fn infer_package(destination: &std::path::Path) -> Result<String, String> {
    let err =
        || "could not infer a package name from the destination. Pass --package <name>".to_owned();
    let path = std::path::absolute(destination).map_err(|_| err())?;
    let name = path.file_name().and_then(OsStr::to_str).ok_or_else(err)?;
    let name = name
        .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_' && ch != '-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-")
        .to_ascii_lowercase();
    let name = name.trim_matches(['-', '_']);
    if name.is_empty() || name.len() > 59 {
        return Err(err());
    }
    if name.starts_with(|ch: char| ch.is_ascii_digit())
        || name == "nara"
        || name.starts_with("nara_")
    {
        Ok(format!("game-{name}"))
    } else {
        Ok(name.to_owned())
    }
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

fn make_global(a: GlobalArgs, uses_project: bool) -> Result<Global, ParseError> {
    let project = uses_project.then(|| absolute(a.project));
    if project.as_ref().is_some_and(|p| p.to_str().is_none()) {
        return Err(ParseError::Usage("project requires a UTF-8 path".into()));
    }
    Ok(Global {
        console_drain: Default::default(),
        project,
        trusted: a.trusted,
        format: if a.json {
            Format::Json
        } else {
            match a.format.unwrap_or_default() {
                CliFormat::Human => Format::Human,
                CliFormat::Short => Format::Short,
                CliFormat::Json => Format::Json,
                CliFormat::JsonLines => Format::JsonLines,
            }
        },
        color: match a.color {
            CliColor::Auto => None,
            CliColor::Always => Some(true),
            CliColor::Never => Some(false),
        },
        quiet: a.quiet,
        verbose: a.verbose,
        deny_warnings: a.deny_warnings,
    })
}
fn project(g: &Global) -> PathBuf {
    g.project.clone().unwrap_or_else(|| PathBuf::from("."))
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
fn tx(
    paths: Vec<PathBuf>,
    dry_run: bool,
    overwrite: bool,
    settings: Option<String>,
    height: Option<f32>,
    ipc: Option<PathBuf>,
) -> TransactionOptions {
    TransactionOptions {
        paths,
        dry_run,
        overwrite,
        settings,
        target_height: height,
        editor_ipc: ipc,
    }
}

pub(super) enum ParseError {
    Display(String),
    Usage(String),
    Trust(&'static str),
}
// Inspect clap's typed paths, including nested subcommands and environment defaults.
// Game arguments are opaque OsStrings and need not be Unicode.
fn validate_paths(matches: &clap::ArgMatches, command: &str) -> Result<(), ParseError> {
    for id in matches.ids() {
        if let Ok(Some(paths)) = matches.try_get_many::<PathBuf>(id.as_str()) {
            for path in paths {
                // Only caller-relative arguments inherit the working directory. The
                // project (including its implicit default) is resolved once in make_global.
                if path.to_str().is_none()
                    || (id != "project"
                        && discovery::path_base(command, id.as_str()) == Some("cwd")
                        && absolute(path.clone()).to_str().is_none())
                {
                    return Err(ParseError::Usage(format!("{id} requires a UTF-8 path")));
                }
            }
        }
    }
    if let Some((name, subcommand)) = matches.subcommand() {
        let path = format!("{command} {name}");
        validate_paths(subcommand, path.trim_start())?;
    }
    Ok(())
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
fn inspect_target(a: InspectArgs) -> Result<InspectTarget, ParseError> {
    match a {
        InspectArgs::Project => Ok(InspectTarget::Project),
        InspectArgs::Scene { scene } => Ok(InspectTarget::Scene(scene)),
        InspectArgs::Asset { asset } => Ok(InspectTarget::Asset(asset)),
        InspectArgs::Schema { example } => Ok(example
            .map(InspectTarget::SchemaExample)
            .unwrap_or(InspectTarget::Project)),
        InspectArgs::Space(s) => {
            if s.digest {
                Ok(InspectTarget::SpatialDigest(s.scene))
            } else {
                Ok(InspectTarget::SpatialQuery {
                    scene: s.scene,
                    spec: s.query.ok_or_else(|| {
                        ParseError::Usage("inspect space requires --digest or --query".into())
                    })?,
                })
            }
        }
        #[cfg(feature = "delivery")]
        InspectArgs::ExportProfile { preset, target } => Ok(InspectTarget::ExportProfile(
            nara_project::workflow::ExportOptions {
                target: target.map(|t| match t {
                    Target::Host => nara_project::workflow::ExportTarget::Host,
                    Target::Web => nara_project::workflow::ExportTarget::Web,
                }),
                preset,
                ..Default::default()
            },
        )),
        InspectArgs::PrefabProvenance { scene, entity } => Ok(InspectTarget::Prefab(scene, entity)),
    }
}
fn asset_command(a: AssetCommand, p: &Path) -> Result<Command, ParseError> {
    let project = p.to_path_buf();
    match a {
        AssetCommand::Probe { path, max_ram_mb } => Ok(Command::Probe {
            project,
            path: path.to_string_lossy().into_owned(),
            ram: max_ram_mb.map(|v| v * 1024 * 1024),
            plan: false,
            target_height: None,
        }),
        AssetCommand::Plan {
            path,
            target_height,
            max_ram_mb,
        } => Ok(Command::Probe {
            project,
            path: path.to_string_lossy().into_owned(),
            ram: max_ram_mb.map(|v| v * 1024 * 1024),
            plan: true,
            target_height,
        }),
        AssetCommand::Apply(x) => {
            if x.settings.is_none() && x.target_height.is_none() {
                return Err(ParseError::Usage(
                    "asset apply requires --settings or --target-height".into(),
                ));
            }
            Ok(Command::Transaction {
                project,
                action: "apply".into(),
                options: tx(
                    vec![x.asset],
                    x.dry_run,
                    x.overwrite,
                    x.settings,
                    x.target_height,
                    x.editor_ipc_dir,
                ),
            })
        }
        AssetCommand::Mv(x) => Ok(Command::Transaction {
            project,
            action: "mv".into(),
            options: tx(
                vec![x.source, x.destination],
                x.dry_run,
                x.overwrite,
                None,
                None,
                x.editor_ipc_dir,
            ),
        }),
        AssetCommand::Cp(x) => Ok(Command::Transaction {
            project,
            action: "cp".into(),
            options: tx(
                vec![x.source, x.destination],
                x.dry_run,
                x.overwrite,
                None,
                None,
                x.editor_ipc_dir,
            ),
        }),
        AssetCommand::Recover { editor_ipc_dir } => Ok(Command::Transaction {
            project,
            action: "recover".into(),
            options: tx(Vec::new(), false, false, None, None, editor_ipc_dir),
        }),
        AssetCommand::ShaderScaffold { role } => Ok(Command::Scaffold(role)),
        #[cfg(feature = "delivery")]
        AssetCommand::ShaderCheck { path } => Ok(Command::ShaderCheck(path)),
        AssetCommand::SchemaRefresh => Ok(Command::Schema {
            project,
            refresh: true,
        }),
        AssetCommand::SpriteSlice(x) => Ok(Command::Sprite {
            project,
            action: "sprite-slice".into(),
            options: SpriteOptions {
                paths: vec![x.source],
                output: x.out.map(absolute),
                dry_run: x.dry_run,
                overwrite: x.overwrite,
                cols: x.cols,
                rows: x.rows,
                cell_width: x.cell_width,
                cell_height: x.cell_height,
                alpha_islands: x.alpha_islands,
                ..Default::default()
            },
        }),
        AssetCommand::SpriteAtlas(x) => Ok(Command::Sprite {
            project,
            action: "sprite-atlas".into(),
            options: SpriteOptions {
                paths: vec![x.source_dir],
                output: x.out.map(absolute),
                dry_run: x.dry_run,
                overwrite: x.overwrite,
                padding: x.padding,
                extrude: x.extrude,
                max_size: x.max_size,
                allow_rotation: x.allow_rotation,
                ..Default::default()
            },
        }),
        #[cfg(feature = "delivery")]
        AssetCommand::BakeLighting(x) => {
            let explicit = x.mode.map(|mode| match mode {
                BakeMode::Indirect => nara_bake_lighting::BakeLightingMode::Indirect,
                BakeMode::Static => nara_bake_lighting::BakeLightingMode::Static,
                BakeMode::MixedShadowmask => nara_bake_lighting::BakeLightingMode::MixedShadowmask,
            });
            let mode =
                nara_bake_lighting::BakeLightingOptions::resolve_mode(explicit, x.include_direct)
                    .map_err(|e| ParseError::Usage(e.into()))?;
            Ok(Command::BakeLighting {
                project,
                options: nara_bake_lighting::BakeLightingOptions {
                    scene: x.scene,
                    samples: x.samples,
                    bounces: x.bounces,
                    atlas_size: x.atlas_size,
                    output_dir: x.out.map(absolute),
                    directional_lightmaps: x.directional,
                    pin_baked: x.pin_baked,
                    dry_run: x.dry_run,
                    mode,
                },
            })
        }
    }
}
fn session_command(a: SessionCommand, p: &Path) -> Result<Command, ParseError> {
    let mut o = SessionOptions::default();
    let mut args = serde_json::json!({});
    match a {
        SessionCommand::Start(x) => {
            use std::io::IsTerminal;
            let mode = x.mode.unwrap_or_else(|| {
                if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
                    Launch::Windowed
                } else {
                    Launch::Headless
                }
            });
            let (r, g) = run_options(
                RunArgs {
                    mode: Some(mode),
                    bin: x.bin,
                    features: x.features,
                    source: x.source,
                    cooked: false,
                    release: x.release,
                    game_args: x.game_args,
                },
                true,
            );
            return Ok(Command::Run {
                project: p.to_path_buf(),
                options: r,
                game_args: g,
            });
        }
        SessionCommand::Status => o.action = "status".into(),
        SessionCommand::Pause => o.action = "pause".into(),
        SessionCommand::Resume => o.action = "resume".into(),
        SessionCommand::Stop => o.action = "stop".into(),
        SessionCommand::Step { ticks } => {
            o.action = "step".into();
            o.ticks = ticks
        }
        SessionCommand::Observe { view, filter } => {
            o.action = "observe".into();
            args["view"] = view.into();
            if let Some(v) = filter {
                args["filter"] = serde_json::from_str(&v)
                    .map_err(|e| ParseError::Usage(format!("--filter: {e}")))?
            }
        }
        SessionCommand::Run(x) => {
            o.action = "run".into();
            args["op"] = x.op.into();
            if let Some(v) = x.ticks {
                args["ticks"] = v.into()
            }
            if let Some(payload) = x.payload {
                merge_payload(&mut args, &payload)?;
            }
            if args["op"] == "step_fixed" && args.get("ticks").is_none() {
                args["ticks"] = 1.into();
            }
        }
        SessionCommand::Patch(x) => {
            o.action = "patch".into();
            args["op"] = x.op.into();
            merge_payload(&mut args, &x.payload)?
        }
        SessionCommand::Sync(x) => {
            o.action = "sync".into();
            args["stage"] = x.stage.into();
            args["paths"] = serde_json::json!(x.path);
            if let Some(t) = x.timeout {
                args["timeout_ms"] = serde_json::json!(t.as_millis());
            }
        }
        SessionCommand::Checkpoint(x) => {
            o.action = "checkpoint".into();
            args["op"] = x.op.into();
            if let Some(v) = x.checkpoint_id {
                args["checkpoint_id"] = v.into()
            }
        }
        SessionCommand::Events(x) => {
            o.action = "events".into();
            o.since = x.since;
            o.limit = x.limit;
            o.channels = x
                .channel
                .iter()
                .map(|v| {
                    EventChannel::parse(v)
                        .ok_or_else(|| ParseError::Usage("invalid event channel".into()))
                })
                .collect::<Result<_, _>>()?
        }
        SessionCommand::Rebuild(x) => {
            o.action = "rebuild".into();
            if let Some(v) = x.mode {
                args["mode"] = v.into()
            }
            if let Some(v) = x.drive {
                args["drive"] = v.replace('-', "_").into()
            }
            if let Some(v) = x.bin {
                args["binary"] = v.into()
            }
            if let Some(v) = x.replay {
                args["replay"] = absolute(v).to_string_lossy().into_owned().into()
            }
            if let Some(v) = x.target_tick {
                args["target_tick"] = v.into()
            }
            args["release"] = x.release.into()
        }
    }
    if o.ticks
        .is_some_and(|n| !(1..=nara_project::workflow::MAX_STEP_FIXED_TICKS).contains(&n))
    {
        return Err(ParseError::Usage("invalid tick count".into()));
    }
    if matches!(
        o.action.as_str(),
        "run" | "patch" | "checkpoint" | "observe" | "sync"
    ) {
        nara_project::workflow::DevSession::validate_command(&o.action, args.clone())
            .map_err(|e| ParseError::Usage(e.to_string()))?;
    }
    o.arguments = args;
    Ok(Command::Session {
        project: p.to_path_buf(),
        options: o,
    })
}
fn merge_payload(a: &mut serde_json::Value, s: &str) -> Result<(), ParseError> {
    let v: serde_json::Value =
        serde_json::from_str(s).map_err(|e| ParseError::Usage(format!("--payload: {e}")))?;
    let serde_json::Value::Object(m) = v else {
        return Err(ParseError::Usage("--payload must be an object".into()));
    };
    for (k, v) in m {
        if a.get(&k).is_some() {
            return Err(ParseError::Usage(format!("conflicting payload field {k}")));
        }
        a[&k] = v
    }
    Ok(())
}
impl Command {
    pub(super) fn has_receipt(&self) -> bool {
        match self {
            Self::Check { options, .. } => options.fix,
            Self::Run { options, .. } => options.supervised,
            Self::Clean { .. }
            | Self::Session { .. }
            | Self::Codegen { .. }
            | Self::Sprite { .. }
            | Self::Transaction { .. }
            | Self::Schema { refresh: true, .. }
            | Self::UiCompile { .. }
            | Self::New { .. } => true,
            #[cfg(feature = "delivery")]
            Self::BakeLighting { .. } | Self::Export { .. } | Self::Cook { .. } => true,
            _ => false,
        }
    }
}
mod discovery;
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
