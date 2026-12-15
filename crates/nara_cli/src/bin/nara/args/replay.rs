use std::{
    ffi::{OsStr, OsString},
    path::PathBuf,
};

use nara_cook::process::ProjectTrust;
use nara_project::workflow::replay::{ReplayRunOptions, ReplayTolerancePolicy, ReplayVerification};

use super::super::help;
use super::{
    Arguments, Command, is_positional, push_features, text_arg, unknown_option, value_path,
    wants_help,
};

pub(super) fn parse_replay(mut arguments: Arguments) -> Result<Command, String> {
    let subcommand = arguments
        .next()
        .ok_or("replay requires a subcommand. Use run or compare")?;
    let remaining = arguments.tokens.as_slice();
    match subcommand.to_str() {
        Some("-h" | "--help") if remaining.is_empty() => Ok(Command::SubcommandHelp(help::REPLAY)),
        Some("run" | "compare") if wants_help(remaining) => {
            Ok(Command::SubcommandHelp(help::REPLAY))
        }
        Some("run") => parse_run(arguments),
        Some("compare") => parse_compare(arguments),
        _ => Err(format!(
            "unknown replay subcommand {subcommand:?}. Use run or compare"
        )),
    }
}

fn parse_compare(mut arguments: Arguments) -> Result<Command, String> {
    let (mut expected, mut actual) = (None, None);
    let mut rules = ReplayRules::default();
    let mut json = false;
    while let Some(option) = arguments.next_option()? {
        match option.to_str() {
            Some("--json") if !json => json = true,
            _ if expected.is_none() && is_positional(&option) => {
                expected = Some(PathBuf::from(option));
            }
            _ if actual.is_none() && is_positional(&option) => {
                actual = Some(PathBuf::from(option));
            }
            _ => rules.parse(&option, &mut arguments)?,
        }
    }
    Ok(Command::ReplayCompare {
        expected: expected.ok_or("missing expected replay log")?,
        actual: actual.ok_or("missing actual replay log")?,
        verification: rules.finish()?,
        json,
    })
}

fn parse_run(mut arguments: Arguments) -> Result<Command, String> {
    let mut rules = ReplayRules::default();
    let mut json = false;
    let mut trust = ProjectTrust::Untrusted;
    let mut log = None;
    let mut options = ReplayRunOptions::default();
    while let Some(option) = arguments.next_project_option()? {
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
                options.arguments = arguments.by_ref().collect();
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
        project: arguments.project(),
        log: log.ok_or("replay run requires --log <expected.json>")?,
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
