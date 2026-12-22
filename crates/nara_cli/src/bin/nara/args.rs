use std::{
    ffi::{OsStr, OsString},
    path::PathBuf,
};

#[cfg(feature = "delivery")]
use nara_bake_lighting::BakeLightingOptions;
use nara_cook::{check::CheckOptions, process::ProjectTrust};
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

#[derive(Debug)]
pub(super) enum Command {
    Help,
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
        json: bool,
    },
    Check {
        project: PathBuf,
        options: CheckOptions,
        json: bool,
    },
    Inspect {
        project: PathBuf,
        target: InspectTarget,
        json: bool,
    },
    Schema {
        project: PathBuf,
        refresh: bool,
        json: bool,
    },
    Play {
        project: PathBuf,
        options: PlayOptions,
        game_args: Vec<OsString>,
    },
    ReplayCompare {
        expected: PathBuf,
        actual: PathBuf,
        verification: ReplayVerification,
        json: bool,
    },
    Replay {
        project: PathBuf,
        log: PathBuf,
        options: ReplayRunOptions,
        trust: ProjectTrust,
        json: bool,
    },
    Verify {
        project: PathBuf,
        options: Box<VerifyOptions>,
        json: bool,
    },
    Mcp {
        project: PathBuf,
        options: McpOptions,
    },
    #[cfg(feature = "delivery")]
    Shot {
        project: PathBuf,
        options: ShotOptions,
        json: bool,
    },
    #[cfg(feature = "delivery")]
    BakeLighting {
        project: PathBuf,
        options: BakeLightingOptions,
        json: bool,
    },
    #[cfg(feature = "delivery")]
    Cook {
        project: PathBuf,
        trusted: bool,
        json: bool,
    },
    #[cfg(feature = "delivery")]
    MigrateSources {
        camera: bool,
        project: PathBuf,
        output: PathBuf,
        depth_targets: std::collections::BTreeSet<nara_core::EntityUuid>,
        json: bool,
    },
    #[cfg(feature = "delivery")]
    Export {
        project: PathBuf,
        output: PathBuf,
        options: ExportOptions,
        json: bool,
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
pub(super) struct PlayOptions {
    pub(super) binary: Option<String>,
    pub(super) features: Vec<String>,
    pub(super) release: bool,
    pub(super) source: bool,
}

fn supports_json(command: &str) -> bool {
    matches!(
        command,
        "new" | "check" | "inspect" | "schema" | "replay" | "verify"
    ) || cfg!(feature = "delivery")
        && matches!(
            command,
            "bake-lighting" | "cook" | "export" | "migrate-spatial" | "migrate-camera" | "shot"
        )
}

pub(super) fn requests_json(arguments: &[OsString]) -> bool {
    let Some((command, options)) = arguments.split_first() else {
        return false;
    };
    command.to_str().is_some_and(supports_json)
        && options
            .iter()
            .take_while(|option| *option != "--")
            .any(|option| {
                let flag = inline_flag(option).map_or(option.as_os_str(), OsStr::new);
                option == "--json"
                    || command == "inspect"
                        && (flag == "--spatial-query" || flag == "--spatial-digest")
            })
}

fn wants_help(arguments: &[OsString]) -> bool {
    arguments
        .iter()
        .take_while(|arg| *arg != "--")
        .any(|arg| arg == "--help" || arg == "-h")
}

pub(super) fn parse(arguments: impl IntoIterator<Item = OsString>) -> Result<Command, String> {
    let mut arguments = arguments.into_iter();
    let Some(command) = arguments.next() else {
        return Ok(Command::Help);
    };
    let command = command.to_str().ok_or("expected a command")?;
    let arguments: Vec<_> = arguments.collect();
    match command {
        "-h" | "--help" | "help" if arguments.is_empty() => return Ok(Command::Help),
        "-V" | "--version" if arguments.is_empty() => return Ok(Command::Version),
        "help" => return parse_help(&arguments),
        _ => {}
    }
    if command == "replay" {
        return replay::parse_replay(Arguments::new(arguments));
    }
    let help =
        super::help::subcommand(command).ok_or_else(|| format!("unknown command {command:?}"))?;
    if wants_help(&arguments) {
        return Ok(Command::SubcommandHelp(help));
    }
    let arguments = Arguments::new(arguments);
    match command {
        "new" => parse_new(arguments),
        "ui" => parse_ui(arguments),
        "mcp" => mcp::parse_mcp(arguments),
        "check" => parse_check(arguments),
        "inspect" => parse_inspect(arguments),
        "schema" => parse_schema(arguments),
        "play" | "dev" => parse_play(arguments, command == "dev"),
        "verify" => verify::parse_verify(arguments),
        #[cfg(feature = "delivery")]
        "shot" => shot::parse_shot(arguments),
        #[cfg(feature = "delivery")]
        "cook" => parse_cook(arguments),
        #[cfg(feature = "delivery")]
        "migrate-spatial" | "migrate-camera" => {
            parse_migration(arguments, command == "migrate-camera")
        }
        #[cfg(feature = "delivery")]
        "export" => parse_export(arguments),
        #[cfg(feature = "delivery")]
        "bake-lighting" => bake_lighting::parse(arguments),
        _ => Err(format!("unknown command {command:?}")),
    }
}

fn parse_help(arguments: &[OsString]) -> Result<Command, String> {
    let help = match arguments {
        [command] => command.to_str().and_then(super::help::subcommand),
        [command, subcommand] => match (command.to_str(), subcommand.to_str()) {
            (Some("mcp"), Some("serve")) => super::help::subcommand("mcp"),
            (Some("replay"), Some("compare" | "run")) => super::help::subcommand("replay"),
            (Some("ui"), Some("compile")) => super::help::subcommand("ui"),
            _ => None,
        },
        _ => None,
    };
    help.map(Command::SubcommandHelp)
        .ok_or_else(|| format!("unknown help topic {arguments:?}"))
}

struct Arguments {
    tokens: std::vec::IntoIter<OsString>,
    inline_value: Option<(String, OsString)>,
    project: Option<PathBuf>,
}

impl Arguments {
    fn new(tokens: Vec<OsString>) -> Self {
        Self {
            tokens: tokens.into_iter(),
            inline_value: None,
            project: None,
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
            let project = if option == "--project" {
                value_path(self, "--project")?
            } else if is_positional(&option) {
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
    if !arguments.next().is_some_and(|action| action == "compile") {
        return Err("ui requires the compile subcommand".into());
    }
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
    let input = input.ok_or("ui compile requires an input .fret file")?;
    let output = output.ok_or("ui compile requires --out <out.fretb>")?;
    if input == output {
        return Err("ui compile requires different input and output paths".into());
    }
    Ok(Command::UiCompile {
        input,
        output,
        check,
    })
}

fn parse_schema(mut arguments: Arguments) -> Result<Command, String> {
    let (mut refresh, mut json) = (false, false);
    while let Some(option) = arguments.next_project_option()? {
        match option.to_str() {
            Some("--trusted") if !refresh => refresh = true,
            Some("--json") if !json => json = true,
            _ => return Err(unknown_option(&option)),
        }
    }
    Ok(Command::Schema {
        project: arguments.project(),
        refresh,
        json,
    })
}

fn parse_check(mut arguments: Arguments) -> Result<Command, String> {
    let mut options = CheckOptions::default();
    let mut json = false;
    while let Some(option) = arguments.next_project_option()? {
        match option.to_str() {
            Some("--fix-sidecars") if !options.fix_sidecars => options.fix_sidecars = true,
            Some("--json") if !json => json = true,
            _ => return Err(unknown_option(&option)),
        }
    }
    Ok(Command::Check {
        project: arguments.project(),
        options,
        json,
    })
}

fn parse_inspect(mut arguments: Arguments) -> Result<Command, String> {
    #[cfg(feature = "delivery")]
    if arguments
        .tokens
        .as_slice()
        .first()
        .is_some_and(|s| s == "export-profile")
    {
        arguments.next();
        let mut options = ExportOptions::default();
        let mut json = false;
        while let Some(option) = arguments.next_project_option()? {
            match option.to_str() {
                Some("--json") if !json => json = true,
                _ => parse_export_selection(&mut arguments, &option, &mut options)?,
            }
        }
        return Ok(Command::Inspect {
            project: arguments.project(),
            target: InspectTarget::ExportProfile(options),
            json,
        });
    }
    let mut scene = None;
    let mut asset = None;
    let mut schema = None;
    let mut digest = false;
    let mut query = None;
    let mut json = false;
    while let Some(option) = arguments.next_project_option()? {
        match option.to_str() {
            Some("--json") if !json => json = true,
            Some("--scene") if scene.is_none() => {
                scene = Some(text_arg(&mut arguments, "--scene")?)
            }
            Some("--asset") if asset.is_none() => {
                asset = Some(text_arg(&mut arguments, "--asset")?)
            }
            Some("--schema-example") if schema.is_none() => {
                schema = Some(text_arg(&mut arguments, "--schema-example")?)
            }
            Some("--spatial-digest") if !digest => digest = true,
            Some("--spatial-query") if query.is_none() => {
                query = Some(text_arg(&mut arguments, "--spatial-query")?)
            }
            _ => return Err(unknown_option(&option)),
        }
    }
    let target = match (scene, asset, schema, digest, query) {
        (None, Some(asset), None, false, None) => InspectTarget::Asset(asset),
        (None, None, Some(schema), false, None) => InspectTarget::SchemaExample(schema),
        (scene, None, None, true, None) => InspectTarget::SpatialDigest(scene),
        (scene, None, None, false, Some(spec)) => InspectTarget::SpatialQuery { scene, spec },
        (Some(scene), None, None, false, None) => InspectTarget::Scene(scene),
        (None, None, None, false, None) => InspectTarget::Project,
        _ => return Err("inspect accepts one asset, schema, spatial digest, or spatial query report. --scene can select a spatial report's scene".into()),
    };
    Ok(Command::Inspect {
        project: arguments.project(),
        target,
        json,
    })
}

#[cfg(feature = "delivery")]
fn parse_migration(mut arguments: Arguments, camera: bool) -> Result<Command, String> {
    let mut output = None;
    let mut depth_targets = std::collections::BTreeSet::new();
    let mut json = false;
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
            Some("--json") => json = true,
            _ => return Err(format!("unexpected migration option {option:?}")),
        }
    }
    Ok(Command::MigrateSources {
        camera,
        project: arguments.project(),
        output: output.ok_or("migration requires --out <new directory>")?,
        depth_targets,
        json,
    })
}

#[cfg(feature = "delivery")]
fn parse_cook(mut arguments: Arguments) -> Result<Command, String> {
    let mut trusted = false;
    let mut json = false;
    while let Some(option) = arguments.next_project_option()? {
        match option.to_str() {
            Some("--trusted") if !trusted => trusted = true,
            Some("--json") if !json => json = true,
            _ => return Err(unknown_option(&option)),
        }
    }
    Ok(Command::Cook {
        project: arguments.project(),
        trusted,
        json,
    })
}

#[cfg(feature = "delivery")]
fn parse_export(mut arguments: Arguments) -> Result<Command, String> {
    use nara_cook::cargo::LockfilePolicy;

    let mut trusted = false;
    let mut output = None;
    let mut options = ExportOptions {
        lockfile: LockfilePolicy::Locked,
        ..Default::default()
    };
    let mut json = false;
    while let Some(option) = arguments.next_project_option()? {
        match option.to_str() {
            Some("--trusted") if !trusted => trusted = true,
            Some("--force") if !options.force => options.force = true,
            Some("--unlocked") if options.lockfile == LockfilePolicy::Locked => {
                options.lockfile = LockfilePolicy::Unlocked
            }
            Some("--json") if !json => json = true,
            Some("--out") if output.is_none() => {
                output = Some(value_path(&mut arguments, "--out")?);
            }
            _ => parse_export_selection(&mut arguments, &option, &mut options)?,
        }
    }
    if !trusted {
        return Err("export requires --trusted to build the game".into());
    }
    Ok(Command::Export {
        project: arguments.project(),
        output: output.ok_or("export requires --out <directory>")?,
        options,
        json,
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
    let mut json = false;
    while let Some(option) = arguments.next_option()? {
        match option.to_str() {
            Some("--json") if !json => json = true,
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
        json,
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

fn parse_play(mut arguments: Arguments, source: bool) -> Result<Command, String> {
    let mut trusted = false;
    let mut options = PlayOptions {
        source,
        ..PlayOptions::default()
    };
    let mut game_args = Vec::new();
    while let Some(option) = arguments.next_project_option()? {
        match option.to_str() {
            Some("--trusted") if !trusted => trusted = true,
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
    if !trusted {
        let command = if source { "dev" } else { "play" };
        return Err(format!(
            "{command} requires --trusted to execute project code"
        ));
    }
    Ok(Command::Play {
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
