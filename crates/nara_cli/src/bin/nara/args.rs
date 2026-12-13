use std::{
    ffi::{OsStr, OsString},
    path::PathBuf,
};

#[cfg(feature = "delivery")]
use nara_bake_lighting::BakeLightingOptions;
#[cfg(feature = "delivery")]
use nara_cook::delivery::{ExportOptions, ExportTarget};
use nara_cook::{check::CheckOptions, process::ProjectTrust};
#[cfg(feature = "delivery")]
use nara_project::workflow::shot::ShotOptions;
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
    Scene(String),
    Asset(String),
    SchemaExample(String),
    SpatialDigest(Option<String>),
    SpatialQuery { scene: Option<String>, spec: String },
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
        && matches!(command, "bake-lighting" | "cook" | "export" | "shot")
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
                option == "--json"
                    || command == "inspect"
                        && (option == "--spatial-query" || option == "--spatial-digest")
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
        _ => {}
    }
    if command == "replay" {
        return replay::parse_replay(arguments);
    }
    let help =
        super::help::subcommand(command).ok_or_else(|| format!("unknown command {command:?}"))?;
    if wants_help(&arguments) {
        return Ok(Command::SubcommandHelp(help));
    }
    let mut arguments = arguments.into_iter().peekable();
    #[cfg(feature = "delivery")]
    if command == "bake-lighting" {
        return bake_lighting::parse(arguments);
    }
    if command == "new" {
        let destination = value_path(&mut arguments, "destination")?;
        return parse_new(destination, arguments);
    }
    if command == "mcp" {
        return mcp::parse_mcp(arguments);
    }
    let path = project_arg(&mut arguments);
    match command {
        "check" => parse_check(path, arguments),
        "inspect" => parse_inspect(path, arguments),
        "schema" => parse_schema(path, arguments),
        "play" | "dev" => parse_play(path, arguments, command == "dev"),
        "verify" => verify::parse_verify(path, arguments),
        #[cfg(feature = "delivery")]
        "shot" => shot::parse_shot(path, arguments),
        #[cfg(feature = "delivery")]
        "cook" => parse_cook(path, arguments),
        #[cfg(feature = "delivery")]
        "export" => parse_export(path, arguments),
        _ => Err(format!("unknown command {command:?}")),
    }
}

fn project_arg(arguments: &mut std::iter::Peekable<impl Iterator<Item = OsString>>) -> PathBuf {
    if arguments
        .peek()
        .is_some_and(|value| !value.as_encoded_bytes().starts_with(b"-"))
    {
        arguments
            .next()
            .map_or_else(|| PathBuf::from("."), PathBuf::from)
    } else {
        PathBuf::from(".")
    }
}

fn parse_schema(
    project: PathBuf,
    arguments: impl Iterator<Item = OsString>,
) -> Result<Command, String> {
    let (mut refresh, mut json) = (false, false);
    for option in arguments {
        match option.to_str() {
            Some("--trusted") if !refresh => refresh = true,
            Some("--json") if !json => json = true,
            _ => return Err(unknown_option(&option)),
        }
    }
    Ok(Command::Schema {
        project,
        refresh,
        json,
    })
}

fn parse_check(
    project: PathBuf,
    arguments: impl Iterator<Item = OsString>,
) -> Result<Command, String> {
    let mut options = CheckOptions::default();
    let mut json = false;
    for option in arguments {
        match option.to_str() {
            Some("--fix-sidecars") if !options.fix_sidecars => options.fix_sidecars = true,
            Some("--json") if !json => json = true,
            _ => return Err(unknown_option(&option)),
        }
    }
    Ok(Command::Check {
        project,
        options,
        json,
    })
}

fn parse_inspect(
    project: PathBuf,
    mut arguments: impl Iterator<Item = OsString>,
) -> Result<Command, String> {
    let mut scene = None;
    let mut asset = None;
    let mut schema = None;
    let mut digest = false;
    let mut query = None;
    let mut json = false;
    while let Some(option) = arguments.next() {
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
        project,
        target,
        json,
    })
}

#[cfg(feature = "delivery")]
fn parse_cook(
    project: PathBuf,
    arguments: impl Iterator<Item = OsString>,
) -> Result<Command, String> {
    let mut trusted = false;
    let mut json = false;
    for option in arguments {
        match option.to_str() {
            Some("--trusted") if !trusted => trusted = true,
            Some("--json") if !json => json = true,
            _ => return Err(unknown_option(&option)),
        }
    }
    Ok(Command::Cook {
        project,
        trusted,
        json,
    })
}

#[cfg(feature = "delivery")]
fn parse_export(
    project: PathBuf,
    mut arguments: impl Iterator<Item = OsString>,
) -> Result<Command, String> {
    use nara_cook::cargo::LockfilePolicy;

    let mut trusted = false;
    let mut output = None;
    let mut target = None;
    let mut force = false;
    let mut lockfile = LockfilePolicy::Locked;
    let mut json = false;
    while let Some(option) = arguments.next() {
        match option.to_str() {
            Some("--trusted") if !trusted => trusted = true,
            Some("--force") if !force => force = true,
            Some("--unlocked") if lockfile == LockfilePolicy::Locked => {
                lockfile = LockfilePolicy::Unlocked
            }
            Some("--json") if !json => json = true,
            Some("--out") if output.is_none() => {
                let path = path_arg(&mut arguments, "--out")?;
                if path.as_os_str().as_encoded_bytes().starts_with(b"--") {
                    return Err("missing directory for --out".into());
                }
                output = Some(path);
            }
            Some("--target") if target.is_none() => {
                target = Some(match text_arg(&mut arguments, "--target")?.as_str() {
                    "host" => ExportTarget::Host,
                    "web" => ExportTarget::Web,
                    other => {
                        return Err(format!("unknown export target {other:?}. Use host or web"));
                    }
                });
            }
            _ => return Err(unknown_option(&option)),
        }
    }
    if !trusted {
        return Err("export requires --trusted to build the game".into());
    }
    Ok(Command::Export {
        project,
        output: output.ok_or("export requires --out <directory>")?,
        options: ExportOptions {
            target: target.unwrap_or_default(),
            force,
            lockfile,
        },
        json,
    })
}

fn parse_new(
    destination: PathBuf,
    mut arguments: impl Iterator<Item = OsString>,
) -> Result<Command, String> {
    let mut package = None;
    let mut checkout = None;
    let mut template = None;
    let mut json = false;
    while let Some(option) = arguments.next() {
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
            _ => return Err(unknown_option(&option)),
        }
    }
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

fn parse_play(
    project: PathBuf,
    mut arguments: impl Iterator<Item = OsString>,
    source: bool,
) -> Result<Command, String> {
    let mut trusted = false;
    let mut options = PlayOptions {
        source,
        ..PlayOptions::default()
    };
    let mut game_args = Vec::new();
    while let Some(option) = arguments.next() {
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
                game_args = arguments.collect();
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
        project,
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
