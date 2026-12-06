use std::{
    ffi::{OsStr, OsString},
    path::PathBuf,
};

#[cfg(feature = "delivery")]
use nara_core::visual_verification::CaptureSettings;
use nara_project::workflow::{
    ProjectTrust, StarterTemplate,
    replay::{ReplayRunOptions, ReplayTolerancePolicy, ReplayVerification},
};
#[cfg(feature = "delivery")]
use nara_project::workflow::{
    delivery::ExportTarget,
    shot::{ArchiveSelection, ShotOptions},
};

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
    #[cfg(feature = "delivery")]
    Shot {
        project: PathBuf,
        options: ShotOptions,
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
}

#[derive(Debug, Default)]
pub(super) struct PlayOptions {
    pub(super) binary: Option<String>,
    pub(super) features: Vec<String>,
    pub(super) release: bool,
}

fn supports_json(command: &str) -> bool {
    matches!(command, "check" | "inspect" | "replay")
        || cfg!(feature = "delivery") && matches!(command, "cook" | "export" | "shot")
}

pub(super) fn requests_json(arguments: &[OsString]) -> bool {
    let Some((command, options)) = arguments.split_first() else {
        return false;
    };
    command.to_str().is_some_and(supports_json)
        && options
            .iter()
            .take_while(|option| *option != "--")
            .any(|option| option == "--json")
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
        "new" | "check" | "inspect" | "schema" | "play" | "replay" => {}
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
        "check" => Ok(Command::Check {
            project: path,
            json: optional_flag(arguments, "--json")?,
        }),
        "inspect" => parse_inspect(path, arguments),
        "schema" => Ok(Command::Schema {
            project: path,
            refresh: optional_flag(arguments, "--trusted")?,
        }),
        "play" => parse_play(path, arguments),
        "replay" => parse_replay(path, arguments),
        #[cfg(feature = "delivery")]
        "shot" => parse_shot(path, arguments),
        #[cfg(feature = "delivery")]
        "cook" => parse_cook(path, arguments),
        #[cfg(feature = "delivery")]
        "export" => parse_export(path, arguments),
        _ => Err(format!("unknown command {command:?}")),
    }
}

fn parse_replay(
    project: PathBuf,
    mut arguments: impl Iterator<Item = OsString>,
) -> Result<Command, String> {
    let mut rules = ReplayRules::default();
    let mut json = false;
    if project.as_os_str() == "compare" {
        let expected = value_path(&mut arguments, "expected replay log")?;
        let actual = value_path(&mut arguments, "actual replay log")?;
        while let Some(option) = arguments.next() {
            if option == "--json" && !json {
                json = true;
            } else {
                rules.parse(&option, &mut arguments)?;
            }
        }
        return Ok(Command::ReplayCompare {
            expected,
            actual,
            verification: rules.finish()?,
            json,
        });
    }
    let project = if project.as_os_str() == "run" {
        value_path(&mut arguments, "project directory")?
    } else {
        project
    };
    let mut trust = ProjectTrust::Untrusted;
    let mut log = None;
    let mut options = ReplayRunOptions::default();
    while let Some(option) = arguments.next() {
        match option.to_str() {
            Some("--trusted") if trust == ProjectTrust::Untrusted => trust = ProjectTrust::Trusted,
            Some("--json") if !json => json = true,
            Some("--log") if log.is_none() => log = Some(value_path(&mut arguments, "--log")?),
            Some("--wasm") if options.wasm.is_none() => {
                options.wasm = Some(value_path(&mut arguments, "--wasm")?)
            }
            Some("--release") if !options.release => options.release = true,
            Some("--bin") if options.binary.is_none() => {
                options.binary = Some(text_arg(&mut arguments, "--bin")?)
            }
            Some("--features") => push_features(&mut options.features, &mut arguments)?,
            Some("--") => {
                options.arguments = arguments.collect();
                break;
            }
            _ => rules.parse(&option, &mut arguments)?,
        }
    }
    if options.wasm.is_some()
        && (options.binary.is_some()
            || options.release
            || !options.features.is_empty()
            || !options.arguments.is_empty())
    {
        return Err(
            "--wasm executes a prebuilt module and accepts no Cargo or game arguments".into(),
        );
    }
    options.verification = rules.finish()?;
    Ok(Command::Replay {
        project,
        log: log.ok_or("replay requires --log <expected.json>")?,
        options,
        trust,
        json,
    })
}

#[derive(Default)]
struct ReplayRules {
    tolerance: Option<bool>,
    has_default: bool,
    has_window: bool,
    has_quantity: bool,
    policy: ReplayTolerancePolicy,
}

impl ReplayRules {
    fn parse(
        &mut self,
        option: &OsStr,
        arguments: &mut impl Iterator<Item = OsString>,
    ) -> Result<(), String> {
        match option.to_str() {
            Some("--tier") if self.tolerance.is_none() => {
                self.tolerance = Some(match text_arg(arguments, "--tier")?.as_str() {
                    "bit-exact" => false,
                    "tolerance" => true,
                    _ => return Err("--tier requires bit-exact or tolerance".into()),
                });
            }
            Some("--tolerance") => {
                let value = text_arg(arguments, "--tolerance")?;
                let (name, epsilon) = value
                    .split_once('=')
                    .ok_or("--tolerance requires name=eps or name[unit]=eps")?;
                let (name, unit) = match name.split_once('[') {
                    Some((name, unit)) => (
                        name,
                        Some(
                            unit.strip_suffix(']')
                                .ok_or("expected a closing ] after the unit")?
                                .to_owned(),
                        ),
                    ),
                    None => (name, None),
                };
                self.policy
                    .add_quantity(name.into(), unit, parse_epsilon(epsilon)?)
                    .map_err(|error| error.to_string())?;
                self.has_quantity = true;
            }
            Some("--default-tolerance") if !self.has_default => {
                self.policy
                    .set_default(parse_epsilon(&text_arg(arguments, "--default-tolerance")?)?)
                    .map_err(|error| error.to_string())?;
                self.has_default = true;
            }
            Some("--event-tick-window") if !self.has_window => {
                let window = text_arg(arguments, "--event-tick-window")?
                    .parse()
                    .map_err(|_| "--event-tick-window requires a nonnegative integer")?;
                self.policy
                    .set_event_tick_window(window)
                    .map_err(|error| error.to_string())?;
                self.has_window = true;
            }
            _ => return Err(unknown_option(option)),
        }
        Ok(())
    }

    fn finish(self) -> Result<ReplayVerification, String> {
        if self.tolerance == Some(true) {
            Ok(ReplayVerification::CrossIsaTolerance(self.policy))
        } else if self.has_default || self.has_window || self.has_quantity {
            Err("tolerance options require --tier tolerance".into())
        } else {
            Ok(ReplayVerification::BitExact)
        }
    }
}

fn parse_epsilon(value: &str) -> Result<f64, String> {
    value
        .parse()
        .map_err(|_| "expected a numeric absolute tolerance".into())
}

#[cfg(feature = "delivery")]
fn parse_shot(
    project: PathBuf,
    mut arguments: impl Iterator<Item = OsString>,
) -> Result<Command, String> {
    let mut seen = std::collections::BTreeSet::new();
    let (mut scene, mut out, mut archive, mut helper) = (None, None, None, None);
    let mut settings = CaptureSettings::default();
    let mut timeout_secs = 120;
    while let Some(option) = arguments.next() {
        let flag = option.to_str().ok_or_else(|| unknown_option(&option))?;
        if !seen.insert(flag.to_owned()) {
            return Err(unknown_option(&option));
        }
        match flag {
            "--cook" | "--trusted" | "--json" => {}
            "--scene" => scene = Some(text_arg(&mut arguments, flag)?),
            "--out" => out = Some(value_path(&mut arguments, flag)?),
            "--archive" => archive = Some(value_path(&mut arguments, flag)?),
            "--helper" => helper = Some(value_path(&mut arguments, flag)?),
            "--timeout-secs" => {
                timeout_secs = text_arg(&mut arguments, flag)?
                    .parse::<u64>()
                    .ok()
                    .filter(|seconds| (1..=3600).contains(seconds))
                    .ok_or("--timeout-secs requires an integer in 1..=3600")?;
            }
            _ => settings.parse_option(flag, &mut arguments)?,
        }
    }
    let cook = seen.contains("--cook");
    let trusted = seen.contains("--trusted");
    if cook && archive.is_some() {
        return Err("--archive and --cook are mutually exclusive".into());
    }
    if trusted && !cook {
        return Err("--trusted requires --cook for nara shot".into());
    }
    settings.validate()?;
    let archive = match archive {
        Some(path) => ArchiveSelection::Explicit(path),
        None if cook => ArchiveSelection::Cook(if trusted {
            ProjectTrust::Trusted
        } else {
            ProjectTrust::Untrusted
        }),
        None => ArchiveSelection::Existing,
    };
    Ok(Command::Shot {
        project,
        options: ShotOptions {
            scene,
            out: out.ok_or("shot requires --out <image.png>")?,
            archive,
            helper,
            settings,
            timeout: std::time::Duration::from_secs(timeout_secs),
        },
        json: seen.contains("--json"),
    })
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

fn parse_inspect(
    project: PathBuf,
    mut arguments: impl Iterator<Item = OsString>,
) -> Result<Command, String> {
    let mut target = InspectTarget::Project;
    let mut json = false;
    while let Some(option) = arguments.next() {
        match option.to_str() {
            Some("--json") if !json => json = true,
            Some("--scene") if matches!(target, InspectTarget::Project) => {
                target = InspectTarget::Scene(text_arg(&mut arguments, "--scene")?);
            }
            Some("--asset") if matches!(target, InspectTarget::Project) => {
                target = InspectTarget::Asset(text_arg(&mut arguments, "--asset")?);
            }
            Some("--asset" | "--scene") => {
                return Err("inspect accepts only one --scene or --asset selector".into());
            }
            _ => return Err(unknown_option(&option)),
        }
    }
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
mod tests {
    #[cfg(feature = "delivery")]
    use super::ExportTarget;
    use super::{Command, InspectTarget, StarterTemplate, parse};

    fn parse_starter(options: &[&str]) -> Result<Command, String> {
        parse(
            [
                "new",
                "demo",
                "--package",
                "demo",
                "--nara-checkout",
                "engine",
            ]
            .into_iter()
            .chain(options.iter().copied())
            .map(Into::into),
        )
    }

    #[test]
    fn new_defaults_to_2d_and_selects_an_explicit_template() {
        for (options, expected) in [
            ([].as_slice(), StarterTemplate::TwoD),
            (["--template", "2d"].as_slice(), StarterTemplate::TwoD),
            (["--template", "3d"].as_slice(), StarterTemplate::ThreeD),
        ] {
            assert!(matches!(
                parse_starter(options).unwrap(),
                Command::New { template, .. } if template == expected
            ));
        }
    }

    #[test]
    fn new_rejects_repeated_or_unknown_templates() {
        assert_eq!(
            parse_starter(&["--template", "2d", "--template", "3d"]).unwrap_err(),
            "unexpected or repeated argument \"--template\""
        );
        assert_eq!(
            parse_starter(&["--template", "4d"]).unwrap_err(),
            "unknown starter template \"4d\". Use 2d or 3d"
        );
        assert_eq!(
            parse_starter(&["--template"]).unwrap_err(),
            "missing or invalid value for --template"
        );
        assert_eq!(
            parse_starter(&["--template", "--package"]).unwrap_err(),
            "missing or invalid value for --template"
        );
    }

    #[test]
    fn only_explicit_trust_enables_execution() {
        assert!(parse(["play", "."].map(Into::into)).is_err());
        assert!(parse(["play", ".", "--trusted"].map(Into::into)).is_ok());
        assert!(parse(["play", ".", "--", "--trusted"].map(Into::into)).is_err());
        assert!(matches!(
            parse(["schema", "."].map(Into::into)).unwrap(),
            Command::Schema { refresh: false, .. }
        ));
        assert!(matches!(
            parse(["schema", ".", "--trusted"].map(Into::into)).unwrap(),
            Command::Schema { refresh: true, .. }
        ));
    }

    #[test]
    fn inspect_parses_each_selector_and_the_json_flag() {
        assert!(matches!(
            parse(["inspect", "."].map(Into::into)).unwrap(),
            Command::Inspect {
                target: InspectTarget::Project,
                json: false,
                ..
            }
        ));
        assert!(matches!(
            parse(["inspect", "game folder", "--scene", "main.scene.ron", "--json"].map(Into::into)).unwrap(),
            Command::Inspect { project, target: InspectTarget::Scene(target), json: true }
                if project.to_str() == Some("game folder") && target == "main.scene.ron"
        ));
        assert!(matches!(
            parse(["inspect", ".", "--json", "--asset", "assets/model.glb"].map(Into::into)).unwrap(),
            Command::Inspect { target: InspectTarget::Asset(target), json: true, .. }
                if target == "assets/model.glb"
        ));
        for options in [
            &["--asset", "model", "--scene", "level"][..],
            &["--scene", "level", "--scene", "other"],
            &["--asset", "--json"],
            &["--json", "--json"],
            &["--trusted"],
        ] {
            assert!(
                parse(
                    ["inspect", "."]
                        .into_iter()
                        .chain(options.iter().copied())
                        .map(Into::into)
                )
                .is_err()
            );
        }
    }

    #[test]
    fn check_accepts_json_once_and_schema_keeps_its_options() {
        assert!(matches!(
            parse(["check", ".", "--json"].map(Into::into)).unwrap(),
            Command::Check { json: true, .. }
        ));
        assert!(parse(["check", ".", "--json", "--json"].map(Into::into)).is_err());
        assert!(parse(["schema", ".", "--json"].map(Into::into)).is_err());
    }

    #[cfg(feature = "delivery")]
    #[test]
    fn cooking_can_use_the_cache_and_export_requires_build_trust() {
        assert!(matches!(
            parse(["cook", "."].map(Into::into)).unwrap(),
            Command::Cook {
                trusted: false,
                json: false,
                ..
            }
        ));
        assert!(matches!(
            parse(["cook", ".", "--json", "--trusted"].map(Into::into)).unwrap(),
            Command::Cook {
                trusted: true,
                json: true,
                ..
            }
        ));
        assert!(parse(["export", ".", "--out", "dist"].map(Into::into)).is_err());
        assert!(matches!(
            parse(["export", ".", "--trusted", "--out", "dist", "--json"].map(Into::into)).unwrap(),
            Command::Export { output, target: ExportTarget::Host, json: true, .. }
                if output.to_str() == Some("dist")
        ));
        assert!(parse(["export", ".", "--trusted", "--out", "--json"].map(Into::into)).is_err());
    }

    #[cfg(feature = "delivery")]
    #[test]
    fn export_accepts_only_host_or_web_as_an_explicit_target() {
        let parse_target = |target| {
            parse(
                [
                    "export",
                    ".",
                    "--target",
                    target,
                    "--out",
                    "dist",
                    "--trusted",
                ]
                .map(Into::into),
            )
        };
        assert!(matches!(
            parse_target("host").unwrap(),
            Command::Export {
                target: ExportTarget::Host,
                ..
            }
        ));
        assert!(matches!(
            parse_target("web").unwrap(),
            Command::Export {
                target: ExportTarget::Web,
                ..
            }
        ));
        assert!(parse_target("wasm32-unknown-unknown").is_err());
        assert!(
            parse(["export", ".", "--target", "web", "--out", "dist"].map(Into::into)).is_err()
        );
        assert!(
            parse(
                [
                    "export",
                    ".",
                    "--target",
                    "web",
                    "--target",
                    "host",
                    "--out",
                    "dist",
                    "--trusted"
                ]
                .map(Into::into),
            )
            .is_err()
        );
    }

    #[test]
    fn play_keeps_game_arguments_separate_from_cargo_options() {
        let command = parse(
            [
                "play",
                "game folder",
                "--trusted",
                "--release",
                "--bin",
                "demo",
                "--features",
                "one,two",
                "--",
                "--release",
                "two words",
            ]
            .map(Into::into),
        )
        .unwrap();
        let Command::Play {
            project,
            options,
            game_args,
        } = command
        else {
            panic!("expected a Play command");
        };
        assert_eq!(project.to_str(), Some("game folder"));
        assert_eq!(options.binary.as_deref(), Some("demo"));
        assert_eq!(options.features, ["one", "two"]);
        assert!(options.release);
        assert_eq!(game_args, ["--release", "two words"]);
    }
}
