use std::{
    ffi::{OsStr, OsString},
    path::PathBuf,
};

use nara_project::workflow::{
    CheckOptions, ProjectTrust, StarterTemplate,
    mcp::McpOptions,
    replay::{ReplayRunOptions, ReplayVerification},
    verify::VerifyOptions,
};
#[cfg(feature = "delivery")]
use nara_project::workflow::{
    bake_lighting::BakeLightingOptions, delivery::ExportTarget, shot::ShotOptions,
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
    Version,
    New {
        destination: PathBuf,
        package: String,
        checkout: PathBuf,
        template: StarterTemplate,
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
        target: ExportTarget,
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
}

fn supports_json(command: &str) -> bool {
    matches!(command, "check" | "inspect" | "replay" | "verify")
        || cfg!(feature = "delivery")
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

pub(super) fn parse(arguments: impl IntoIterator<Item = OsString>) -> Result<Command, String> {
    let mut arguments = arguments.into_iter();
    let Some(command) = arguments.next() else {
        return Ok(Command::Help);
    };
    let command = command.to_str().ok_or("expected a command")?;
    match command {
        "-h" | "--help" | "help" if arguments.next().is_none() => return Ok(Command::Help),
        "-V" | "--version" if arguments.next().is_none() => return Ok(Command::Version),
        "new" | "check" | "inspect" | "schema" | "play" | "replay" | "verify" | "mcp" => {}
        #[cfg(feature = "delivery")]
        "bake-lighting" => return bake_lighting::parse(arguments),
        #[cfg(feature = "delivery")]
        "cook" | "export" | "shot" => {}
        _ => return Err(format!("unknown command {command:?}")),
    }
    let path = path_arg(
        &mut arguments,
        if command == "new" {
            "destination"
        } else {
            "project directory"
        },
    )?;
    if matches!(path.to_str(), Some("--help" | "-h")) {
        require_end(arguments)?;
        return Ok(Command::Help);
    }
    if path.as_os_str().as_encoded_bytes().starts_with(b"--") {
        let label = if command == "new" {
            "destination"
        } else {
            "project directory"
        };
        return Err(format!("missing {label}"));
    }
    match command {
        "new" => parse_new(path, arguments),
        "check" => parse_check(path, arguments),
        "inspect" => parse_inspect(path, arguments),
        "schema" => Ok(Command::Schema {
            project: path,
            refresh: optional_flag(arguments, "--trusted")?,
        }),
        "play" => parse_play(path, arguments),
        "replay" => replay::parse_replay(path, arguments),
        "verify" => verify::parse_verify(path, arguments),
        "mcp" => mcp::parse_mcp(path, arguments),
        #[cfg(feature = "delivery")]
        "shot" => shot::parse_shot(path, arguments),
        #[cfg(feature = "delivery")]
        "cook" => parse_cook(path, arguments),
        #[cfg(feature = "delivery")]
        "export" => parse_export(path, arguments),
        _ => Err(format!("unknown command {command:?}")),
    }
}

fn optional_flag(
    mut arguments: impl Iterator<Item = OsString>,
    flag: &str,
) -> Result<bool, String> {
    match arguments.next() {
        None => Ok(false),
        Some(option) if option == flag => {
            require_end(arguments)?;
            Ok(true)
        }
        Some(option) => Err(unknown_option(&option)),
    }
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
    let mut trusted = false;
    let mut output = None;
    let mut target = None;
    let mut json = false;
    while let Some(option) = arguments.next() {
        match option.to_str() {
            Some("--trusted") if !trusted => trusted = true,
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
        target: target.unwrap_or_default(),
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
    while let Some(option) = arguments.next() {
        match option.to_str() {
            Some("--package") if package.is_none() => {
                package = Some(text_arg(&mut arguments, "--package")?)
            }
            Some("--nara-checkout") if checkout.is_none() => {
                checkout = Some(path_arg(&mut arguments, "--nara-checkout")?)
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
    Ok(Command::New {
        destination,
        package: package.ok_or("new requires --package <name>")?,
        checkout: checkout.ok_or("new requires --nara-checkout <path>")?,
        template: template.unwrap_or_default(),
    })
}

fn parse_play(
    project: PathBuf,
    mut arguments: impl Iterator<Item = OsString>,
) -> Result<Command, String> {
    let mut trusted = false;
    let mut options = PlayOptions::default();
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
        return Err("play requires --trusted to execute project code".into());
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

fn require_end(mut arguments: impl Iterator<Item = OsString>) -> Result<(), String> {
    arguments
        .next()
        .map_or(Ok(()), |option| Err(unknown_option(&option)))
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
