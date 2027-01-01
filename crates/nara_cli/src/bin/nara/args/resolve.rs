use super::{CliColor, CliFormat, Format, Global, GlobalArgs, ParseError, discovery};
use std::{env, ffi::OsStr, path::PathBuf, time::Duration};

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

pub(super) fn absolute(p: PathBuf) -> PathBuf {
    if p.is_absolute() {
        p
    } else {
        env::current_dir().unwrap_or_default().join(p)
    }
}

pub(super) fn infer_package(destination: &std::path::Path) -> Result<String, String> {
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

pub(super) fn make_global(a: GlobalArgs, uses_project: bool) -> Result<Global, ParseError> {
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

pub(super) fn project(g: &Global) -> PathBuf {
    g.project.clone().unwrap_or_else(|| PathBuf::from("."))
}

// Inspect clap's typed paths, including nested subcommands and environment defaults.
// Game arguments are opaque OsStrings and need not be Unicode.
pub(super) fn validate_paths(matches: &clap::ArgMatches, command: &str) -> Result<(), ParseError> {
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
