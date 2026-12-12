use std::{collections::BTreeSet, ffi::OsString, path::PathBuf, time::Duration};

use nara_cook::process::ProjectTrust;
use nara_dev_protocol::visual_verification::CaptureSettings;
use nara_project::workflow::shot::{ArchiveSelection, ShotOptions};

use super::{Command, text_arg, unknown_option, value_path};

pub(super) fn parse_shot(
    project: PathBuf,
    mut arguments: impl Iterator<Item = OsString>,
) -> Result<Command, String> {
    let mut seen = BTreeSet::new();
    let (mut scene, mut out, mut archive, mut helper) = (None, None, None, None);
    let mut settings = CaptureSettings::default();
    let mut timeout_secs = 120;
    while let Some(option) = arguments.next() {
        let flag = option.to_str().ok_or_else(|| unknown_option(&option))?;
        if !seen.insert(flag.to_owned()) && !CaptureSettings::is_repeatable(flag) {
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
            timeout: Duration::from_secs(timeout_secs),
        },
        json: seen.contains("--json"),
    })
}
