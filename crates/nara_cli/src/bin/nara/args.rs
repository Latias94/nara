use std::{
    ffi::{OsStr, OsString},
    path::PathBuf,
};

#[cfg(feature = "delivery")]
use nara_bake_lighting::BakeLightingOptions;
use nara_cook::process::ProjectTrust;
use nara_project::workflow::{
    DevLaunchMode,
    catalog::{FindQuery, FindTopic},
    events::EventChannel,
};
mod global;
pub(super) use global::{Format, Global};
mod tools;
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct CleanOptions {
    pub cache: bool,
    pub cook: bool,
    pub rebuild: bool,
    pub run: bool,
    pub trash: bool,
    pub local: bool,
    pub all: bool,
    pub shared_cache: bool,
    pub gpu_cache: bool,
    pub dry_run: bool,
}
#[derive(Debug, Default)]
pub(super) struct CheckOptions {
    pub scope: Option<String>,
    pub fix: bool,
    pub dry_run: bool,
    pub max: Option<usize>,
    pub scene: Option<String>,
}
#[derive(Debug, Default)]
pub(super) struct SessionOptions {
    pub action: String,
    pub since: Option<u64>,
    pub limit: Option<usize>,
    pub channel: Option<EventChannel>,
    pub ticks: Option<u32>,
    pub arguments: serde_json::Value,
}

#[cfg(feature = "delivery")]
use nara_project::workflow::shot::ShotOptions;
#[cfg(feature = "delivery")]
use nara_project::workflow::{ExportOptions, ExportTarget};
use nara_project::workflow::{
    StarterTemplate,
    mcp::McpOptions,
    replay::{ReplayRunOptions, ReplayVerification},
    verify::VerifyOptions,
};

#[cfg(feature = "delivery")]
mod bake_lighting;
mod mcp;
mod replay;
#[cfg(feature = "delivery")]
mod shot;
mod verify;

#[derive(Debug, Default, serde::Serialize)]
pub(super) struct SpriteOptions {
    pub paths: Vec<PathBuf>,
    pub output: Option<PathBuf>,
    pub dry_run: bool,
    pub overwrite: bool,
    pub cols: Option<u32>,
    pub rows: Option<u32>,
    pub cell_width: Option<u32>,
    pub cell_height: Option<u32>,
    pub alpha_islands: bool,
    pub padding: Option<u32>,
    pub extrude: Option<u32>,
    pub max_size: Option<u32>,
    pub allow_rotation: bool,
}
#[derive(Debug, Default, serde::Serialize)]
pub(super) struct TransactionOptions {
    pub paths: Vec<PathBuf>,
    pub dry_run: bool,
    pub overwrite: bool,
    pub settings: Option<String>,
    pub target_height: Option<f32>,
    pub editor_ipc: Option<PathBuf>,
}
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct ReplayFlags {
    pub mode: Option<nara_dev_protocol::rebuild::ReplayExecutionMode>,
    pub drive: Option<nara_dev_protocol::rebuild::ReplayDriveMode>,
    pub continue_ticks: Option<u32>,
}
#[derive(Debug)]
pub(super) enum Command {
    Help,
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
    SubcommandHelp(&'static str),
    Version,
    UiCompile {
        input: PathBuf,
        output: PathBuf,
        check: bool,
    },
    New {
        destination: PathBuf,
        package: String,
        checkout: PathBuf,
        template: StarterTemplate,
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
    Capture {
        session: Option<String>,
        project: PathBuf,
        options: ShotOptions,
    },
    #[cfg(feature = "delivery")]
    BakeLighting {
        project: PathBuf,
        options: BakeLightingOptions,
    },
    #[cfg(feature = "delivery")]
    Cook {
        project: PathBuf,
        trusted: bool,
    },
    #[cfg(feature = "delivery")]
    MigrateSources {
        camera: bool,
        project: PathBuf,
        output: PathBuf,
        depth_targets: std::collections::BTreeSet<nara_core::EntityUuid>,
    },
    #[cfg(feature = "delivery")]
    Export {
        project: PathBuf,
        output: Option<PathBuf>,
        options: ExportOptions,
    },
}

#[derive(Debug)]
pub(super) enum InspectTarget {
    Project,
    #[cfg(feature = "delivery")]
    ExportProfile(ExportOptions),
    Scene(String),
    Asset(String),
    SchemaExample(String),
    SpatialDigest(Option<String>),
    SpatialQuery {
        scene: Option<String>,
        spec: String,
    },
}

#[derive(Debug, Default)]
pub(super) enum AssetMode {
    #[default]
    Project,
    Source,
    Cooked,
}

#[derive(Debug, Default)]
pub(super) struct RunOptions {
    pub(super) binary: Option<String>,
    pub(super) features: Vec<String>,
    pub(super) release: bool,
    pub(super) assets: AssetMode,
    pub mode: Option<DevLaunchMode>,
    pub supervised: bool,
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
fn unknown_command(name: &str) -> String {
    let hint = match name {
        "play" => "run",
        "dev" => "run --source",
        "shot" => "capture --offline",
        "cook" => "build cook",
        "export" => "build export",
        "bake-lighting" => "build bake-lighting",
        "schema" => "inspect schema",
        "ui" => "build ui",
        "replay" => "verify replay",
        "migrate-spatial" => "migrate spatial",
        "migrate-camera" => "migrate camera",
        _ => super::help::COMMANDS
            .iter()
            .map(|(verb, _)| *verb)
            .min_by_key(|verb| distance(name, verb))
            .unwrap_or("--help"),
    };
    format!("unknown command '{name}' — did you mean 'nara {hint}'?")
}
fn wants_help(arguments: &[OsString]) -> bool {
    arguments
        .iter()
        .take_while(|arg| *arg != "--")
        .any(|arg| arg == "--help" || arg == "-h")
}

#[derive(Debug)]
pub(super) enum ParseError {
    Usage(String),
    Trust(&'static str),
}

pub(super) fn parse_with(
    input: impl IntoIterator<Item = OsString>,
    global: &mut Global,
) -> Result<Command, ParseError> {
    let command = parse_command(input, global).map_err(ParseError::Usage)?;
    if !global.trusted {
        let action = match &command {
            Command::Run { .. } => Some("run"),
            Command::Schema { refresh: true, .. } => Some("schema refresh"),
            Command::Mcp { options, .. } if options.editor_ipc => Some("--editor-ipc"),
            #[cfg(feature = "delivery")]
            Command::Export { .. } => Some("build export"),
            _ => None,
        };
        if let Some(action) = action {
            return Err(ParseError::Trust(action));
        }
    }
    Ok(command)
}
fn parse_command(
    input: impl IntoIterator<Item = OsString>,
    global: &mut Global,
) -> Result<Command, String> {
    let mut a = global.split(input)?;
    let Some(verb) = a.next() else {
        return Ok(Command::Help);
    };
    let command = verb.to_str().ok_or("expected a command")?;
    let rest = a.tokens.as_slice();
    match command {
        "-h" | "--help" | "help" if rest.is_empty() => return Ok(Command::Help),
        "-V" | "--version" if rest.is_empty() => return Ok(Command::Version),
        "help" => {
            let topic = rest[0].to_str().ok_or("invalid topic")?;
            let usage = super::help::subcommand(topic).ok_or_else(|| unknown_command(topic))?;
            if rest.len() > 1
                && !usage.contains(&format!(
                    "nara {}",
                    rest.join(OsStr::new(" ")).to_string_lossy()
                ))
            {
                return Err("unknown help topic".into());
            }
            return Ok(Command::SubcommandHelp(usage));
        }
        _ => {}
    }
    let help = super::help::subcommand(command).ok_or_else(|| unknown_command(command))?;
    if command == "verify" && a.peek() == Some("replay") {
        a.next();
        return replay::parse_replay(a, help);
    }
    if wants_help(rest) {
        return Ok(Command::SubcommandHelp(help));
    }
    match command {
        "new" => parse_new(a),
        "check" => parse_check(a),
        "clean" => parse_clean(a),
        "run" => parse_run(a, false),
        "inspect" => parse_inspect(a),
        "verify" => verify::parse_verify(a),
        "mcp" => mcp::parse_mcp(a),
        "find" => tools::find(a),
        "explain" => {
            let code = text_arg(&mut a, "diagnostic code")?;
            a.end()?;
            Ok(Command::Explain(code))
        }
        "codegen" => tools::codegen(a),
        "session" => tools::session(a),
        "asset" => tools::asset(a),
        #[cfg(feature = "delivery")]
        "capture" => shot::parse_capture(a),
        #[cfg(feature = "delivery")]
        "migrate" => match a.next().as_deref().and_then(OsStr::to_str) {
            Some("camera") => parse_migration(a, true),
            Some("spatial") => parse_migration(a, false),
            _ => Err("expected migrate spatial or camera".into()),
        },
        "build" => match a.peek() {
            Some("ui") => {
                a.next();
                parse_ui(a)
            }
            Some("codegen") => {
                a.next();
                tools::codegen(a)
            }
            #[cfg(feature = "delivery")]
            Some("bake-lighting") => {
                a.next();
                bake_lighting::parse(a)
            }
            #[cfg(feature = "delivery")]
            Some("export") => {
                a.next();
                parse_export(a)
            }
            #[cfg(feature = "delivery")]
            _ => {
                if a.peek() == Some("cook") {
                    a.next();
                }
                parse_cook(a)
            }
            #[cfg(not(feature = "delivery"))]
            _ => Err("build requires the delivery feature".into()),
        },
        _ => Err(format!("{command} requires the delivery feature")),
    }
}
struct Arguments {
    tokens: std::vec::IntoIter<OsString>,
    inline_value: Option<(String, OsString)>,
    project: Option<PathBuf>,
    trusted: bool,
}

impl Arguments {
    fn peek(&self) -> Option<&str> {
        self.tokens.as_slice().first()?.to_str()
    }
    fn end(&mut self) -> Result<(), String> {
        if let Some(arg) = self.next_option()? {
            return Err(unknown_option(&arg));
        }
        Ok(())
    }
    fn trust(&self) -> ProjectTrust {
        if self.trusted {
            ProjectTrust::Trusted
        } else {
            ProjectTrust::Untrusted
        }
    }
    fn next_option(&mut self) -> Result<Option<OsString>, String> {
        if let Some((flag, _)) = &self.inline_value {
            return Err(format!("{flag:?} does not take a value"));
        }
        Ok(self.tokens.next().map(|token| {
            if let Some(flag) = inline_flag(&token) {
                self.inline_value = Some((flag.to_owned(), inline_value(&token, flag)));
                flag.into()
            } else {
                token
            }
        }))
    }

    fn next_project_option(&mut self) -> Result<Option<OsString>, String> {
        while let Some(option) = self.next_option()? {
            let project = if is_positional(&option) {
                option.into()
            } else {
                return Ok(Some(option));
            };
            if self.project.replace(project).is_some() {
                return Err(
                    "specify the project once, either positionally or with --project".into(),
                );
            }
        }
        Ok(None)
    }

    fn project(&mut self) -> PathBuf {
        self.project.take().unwrap_or_else(|| PathBuf::from("."))
    }
}

impl Iterator for Arguments {
    type Item = OsString;

    // Values and trailing game arguments use the original token spelling.
    fn next(&mut self) -> Option<Self::Item> {
        self.inline_value
            .take()
            .map(|(_, value)| value)
            .or_else(|| self.tokens.next())
    }
}

fn inline_flag(token: &OsStr) -> Option<&str> {
    let bytes = token.as_encoded_bytes();
    if !bytes.starts_with(b"--") {
        return None;
    }
    let equals = bytes
        .iter()
        .position(|&byte| byte == b'=')
        .filter(|&index| index > 2)?;
    std::str::from_utf8(&bytes[..equals]).ok()
}

#[cfg(unix)]
fn inline_value(token: &OsStr, flag: &str) -> OsString {
    use std::os::unix::ffi::OsStrExt;

    OsStr::from_bytes(&token.as_bytes()[flag.len() + 1..]).to_owned()
}

#[cfg(windows)]
fn inline_value(token: &OsStr, flag: &str) -> OsString {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};

    let value = token
        .encode_wide()
        .skip(flag.encode_utf16().count() + 1)
        .collect::<Vec<_>>();
    OsString::from_wide(&value)
}

fn is_positional(token: &OsStr) -> bool {
    !token.is_empty() && !token.as_encoded_bytes().starts_with(b"-")
}

fn parse_ui(mut arguments: Arguments) -> Result<Command, String> {
    let (mut input, mut output, mut check) = (None, None, false);
    while let Some(option) = arguments.next_option()? {
        match option.to_str() {
            Some("--out") if output.is_none() => {
                output = Some(value_path(&mut arguments, "--out")?);
            }
            Some("--check") if !check => check = true,
            _ if input.is_none() && is_positional(&option) => input = Some(PathBuf::from(option)),
            _ => return Err(unknown_option(&option)),
        }
    }
    let input = input.ok_or("build ui requires an input .fret file")?;
    let output = output.ok_or("build ui requires --out <out.fretb>")?;
    if input == output {
        return Err("build ui requires different input and output paths".into());
    }
    Ok(Command::UiCompile {
        input,
        output,
        check,
    })
}

fn parse_clean(mut a: Arguments) -> Result<Command, String> {
    let mut options = CleanOptions::default();
    while let Some(option) = a.next_project_option()? {
        match option.to_str() {
            Some("--cache") if !options.cache => options.cache = true,
            Some("--cook") if !options.cook => options.cook = true,
            Some("--rebuild") if !options.rebuild => options.rebuild = true,
            Some("--run") if !options.run => options.run = true,
            Some("--trash") if !options.trash => options.trash = true,
            Some("--local") if !options.local => options.local = true,
            Some("--all") if !options.all => options.all = true,
            Some("--shared-cache") if !options.shared_cache => options.shared_cache = true,
            Some("--gpu-cache") if !options.gpu_cache => options.gpu_cache = true,
            Some("--dry-run") if !options.dry_run => options.dry_run = true,
            _ => return Err(unknown_option(&option)),
        }
    }
    Ok(Command::Clean {
        project: a.project(),
        options,
    })
}

fn parse_check(mut a: Arguments) -> Result<Command, String> {
    let mut options = CheckOptions::default();
    while let Some(option) = a.next_project_option()? {
        match option.to_str() {
            Some(
                scope @ ("--all" | "--assets" | "--scenes" | "--schemas" | "--ui" | "--shaders"),
            ) if options.scope.is_none() => options.scope = Some(scope[2..].into()),
            Some("--fix") if !options.fix => options.fix = true,
            Some("--dry-run") if !options.dry_run => options.dry_run = true,
            Some("--scene") if options.scene.is_none() => {
                options.scene = Some(text_arg(&mut a, "--scene")?)
            }
            Some("--max-diagnostics") if options.max.is_none() => {
                options.max = Some(
                    text_arg(&mut a, "--max-diagnostics")?
                        .parse()
                        .map_err(|_| "expected a nonnegative diagnostic limit")?,
                )
            }
            _ => return Err(unknown_option(&option)),
        }
    }
    if options.dry_run && !options.fix {
        return Err("--dry-run requires --fix".into());
    }
    if options.fix && !matches!(options.scope.as_deref(), None | Some("all" | "assets")) {
        return Err("--fix requires --assets or --all".into());
    }
    Ok(Command::Check {
        project: a.project(),
        options,
    })
}
fn parse_inspect(mut a: Arguments) -> Result<Command, String> {
    let action = text_arg(&mut a, "inspection target")?;
    let target = match action.as_str() {
        "project" => {
            if let Some(opt) = a.next_project_option()? {
                return Err(unknown_option(&opt));
            }
            InspectTarget::Project
        }
        "asset" | "scene" | "schema" => {
            let schema = action == "schema";
            let len = a.tokens.len();
            if a.project.is_none()
                && ((schema && !matches!(a.peek(), None | Some("refresh" | "status" | "example")))
                    || (!schema && len == 2))
            {
                a.project = Some(value_path(&mut a, "project")?);
            }
            if schema {
                match a.peek() {
                    Some("example") => {
                        a.next();
                        InspectTarget::SchemaExample(text_arg(&mut a, "component type")?)
                    }
                    None | Some("refresh" | "status") => {
                        let refresh = a.peek() == Some("refresh");
                        a.next();
                        a.end()?;

                        return Ok(Command::Schema {
                            project: a.project(),
                            refresh,
                        });
                    }
                    _ => return Err("expected schema status, refresh or example".into()),
                }
            } else {
                let name = text_arg(&mut a, &action)?;
                if action == "asset" {
                    InspectTarget::Asset(name)
                } else {
                    InspectTarget::Scene(name)
                }
            }
        }
        "space" => {
            let (mut scene, mut digest, mut query) = (None, false, None);
            while let Some(opt) = a.next_project_option()? {
                match opt.to_str() {
                    Some("--scene") if scene.is_none() => {
                        scene = Some(text_arg(&mut a, "--scene")?)
                    }
                    Some("--query") if query.is_none() => {
                        query = Some(text_arg(&mut a, "--query")?)
                    }
                    Some("--digest") if !digest => digest = true,
                    _ => return Err(unknown_option(&opt)),
                }
            }
            match (digest, query) {
                (true, None) => InspectTarget::SpatialDigest(scene),
                (false, Some(spec)) => InspectTarget::SpatialQuery { scene, spec },
                _ => return Err("inspect space requires either --digest or --query".into()),
            }
        }
        #[cfg(feature = "delivery")]
        "export-profile" => {
            let mut options = ExportOptions::default();
            while let Some(opt) = a.next_project_option()? {
                parse_export_selection(&mut a, &opt, &mut options)?;
            }
            InspectTarget::ExportProfile(options)
        }
        _ => return Err(format!("unknown inspection target '{action}'")),
    };
    a.end()?;
    Ok(Command::Inspect {
        project: a.project(),
        target,
    })
}

#[cfg(feature = "delivery")]
fn parse_migration(mut arguments: Arguments, camera: bool) -> Result<Command, String> {
    let mut output = None;
    let mut depth_targets = std::collections::BTreeSet::new();
    while let Some(option) = arguments.next_project_option()? {
        match option.to_str() {
            Some("--out") if output.is_none() => {
                output = Some(value_path(&mut arguments, "--out")?)
            }
            Some("--depth-target") if !camera => {
                let target = arguments
                    .next()
                    .ok_or("--depth-target requires a source entity UUID")?;
                let target = target
                    .to_str()
                    .and_then(|text| text.parse().ok())
                    .ok_or("--depth-target requires a source entity UUID")?;
                depth_targets.insert(target);
            }
            _ => return Err(format!("unexpected migration option {option:?}")),
        }
    }
    Ok(Command::MigrateSources {
        camera,
        project: arguments.project(),
        output: output.ok_or("migration requires --out <new directory>")?,
        depth_targets,
    })
}

#[cfg(feature = "delivery")]
fn parse_cook(mut arguments: Arguments) -> Result<Command, String> {
    let trusted = arguments.trusted;
    if let Some(opt) = arguments.next_project_option()? {
        return Err(unknown_option(&opt));
    }
    Ok(Command::Cook {
        project: arguments.project(),
        trusted,
    })
}

#[cfg(feature = "delivery")]
fn parse_export(mut arguments: Arguments) -> Result<Command, String> {
    use nara_cook::cargo::LockfilePolicy;

    let mut output = None;
    let mut options = ExportOptions {
        lockfile: LockfilePolicy::Locked,
        ..Default::default()
    };
    while let Some(option) = arguments.next_project_option()? {
        match option.to_str() {
            Some("--force") if !options.force => options.force = true,
            Some("--unlocked") if options.lockfile == LockfilePolicy::Locked => {
                options.lockfile = LockfilePolicy::Unlocked
            }
            Some("--out") if output.is_none() => {
                output = Some(value_path(&mut arguments, "--out")?);
            }
            _ => parse_export_selection(&mut arguments, &option, &mut options)?,
        }
    }
    Ok(Command::Export {
        project: arguments.project(),
        output,
        options,
    })
}

#[cfg(feature = "delivery")]
fn parse_export_selection(
    arguments: &mut Arguments,
    option: &OsStr,
    options: &mut ExportOptions,
) -> Result<(), String> {
    match option.to_str() {
        Some("--preset") if options.preset.is_none() => {
            options.preset = Some(text_arg(arguments, "--preset")?)
        }
        Some("--target") if options.target.is_none() => {
            options.target = Some(match text_arg(arguments, "--target")?.as_str() {
                "host" => ExportTarget::Host,
                "web" => ExportTarget::Web,
                other => return Err(format!("unknown export target {other:?}. Use host or web")),
            });
        }
        _ => return Err(unknown_option(option)),
    }
    Ok(())
}

fn parse_new(mut arguments: Arguments) -> Result<Command, String> {
    let mut destination = None;
    let mut package = None;
    let mut checkout = None;
    let mut template = None;
    while let Some(option) = arguments.next_option()? {
        match option.to_str() {
            Some("--package") if package.is_none() => {
                package = Some(text_arg(&mut arguments, "--package")?)
            }
            Some("--nara-checkout") if checkout.is_none() => {
                checkout = Some(value_path(&mut arguments, "--nara-checkout")?)
            }
            Some("--template") if template.is_none() => {
                template = Some(match text_arg(&mut arguments, "--template")?.as_str() {
                    "2d" => StarterTemplate::TwoD,
                    "3d" => StarterTemplate::ThreeD,
                    other => {
                        return Err(format!("unknown starter template {other:?}. Use 2d or 3d"));
                    }
                });
            }
            _ if destination.is_none() && is_positional(&option) => {
                destination = Some(PathBuf::from(option));
            }
            _ => return Err(unknown_option(&option)),
        }
    }
    let destination = destination.ok_or("missing destination")?;
    let package = package.map_or_else(|| infer_package(&destination), Ok)?;
    Ok(Command::New {
        destination,
        package,
        checkout: checkout.ok_or("new requires --nara-checkout <path>")?,
        template: template.unwrap_or_default(),
    })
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

fn parse_run(mut arguments: Arguments, supervised: bool) -> Result<Command, String> {
    let mut options = RunOptions {
        supervised,
        ..Default::default()
    };
    let mut game_args = Vec::new();
    while let Some(option) = arguments.next_project_option()? {
        match option.to_str() {
            Some("--source" | "--cooked") if matches!(options.assets, AssetMode::Project) => {
                options.assets = if option == "--source" {
                    AssetMode::Source
                } else {
                    AssetMode::Cooked
                }
            }
            Some("--supervised") if !options.supervised => options.supervised = true,
            Some("--mode") if options.mode.is_none() => {
                options.mode = Some(match text_arg(&mut arguments, "--mode")?.as_str() {
                    "windowed" => DevLaunchMode::Windowed,
                    "offscreen" => DevLaunchMode::Offscreen,
                    "headless" => DevLaunchMode::Headless,
                    _ => return Err("expected windowed, offscreen or headless".into()),
                })
            }
            Some("--release") if !options.release => options.release = true,
            Some("--bin") if options.binary.is_none() => {
                options.binary = Some(text_arg(&mut arguments, "--bin")?)
            }
            Some("--features") => {
                push_features(&mut options.features, &mut arguments)?;
            }
            Some("--") => {
                game_args = arguments.by_ref().collect();
                break;
            }
            _ => return Err(unknown_option(&option)),
        }
    }
    if matches!(options.assets, AssetMode::Cooked)
        && options
            .features
            .iter()
            .any(|name| matches!(name.as_str(), "source" | "hot-reload"))
    {
        return Err("--cooked conflicts with source and hot-reload features".into());
    }
    Ok(Command::Run {
        project: arguments.project(),
        options,
        game_args,
    })
}

fn push_features(
    features: &mut Vec<String>,
    arguments: &mut impl Iterator<Item = OsString>,
) -> Result<(), String> {
    for feature in text_arg(arguments, "--features")?.split(',').map(str::trim) {
        if feature.is_empty() {
            return Err("--features requires a comma-separated list of feature names".into());
        }
        features.push(feature.to_owned());
    }
    Ok(())
}

fn path_arg(
    arguments: &mut impl Iterator<Item = OsString>,
    label: &str,
) -> Result<PathBuf, String> {
    arguments
        .next()
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| format!("missing {label}"))
}

fn text_arg(arguments: &mut impl Iterator<Item = OsString>, label: &str) -> Result<String, String> {
    arguments
        .next()
        .and_then(|value| value.into_string().ok())
        .filter(|value| !value.is_empty() && !value.starts_with('-'))
        .ok_or_else(|| format!("missing or invalid value for {label}"))
}

fn value_path(
    arguments: &mut impl Iterator<Item = OsString>,
    label: &str,
) -> Result<PathBuf, String> {
    path_arg(arguments, label).and_then(|path| {
        if path.as_os_str().as_encoded_bytes().starts_with(b"--") {
            Err(format!("missing value for {label}"))
        } else {
            Ok(path)
        }
    })
}

fn unknown_option(option: &OsStr) -> String {
    format!("unexpected or repeated argument {option:?}")
}

#[cfg(test)]
mod tests;
