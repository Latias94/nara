use std::{collections::BTreeSet, time::Duration};

use nara_cook::process::ProjectTrust;
use nara_dev_protocol::visual_verification::CaptureSettings;
use nara_project::workflow::shot::{ArchiveSelection, ShotOptions, UiPreviewShotOptions};

use super::{Arguments, Command, text_arg, unknown_option, value_path};

pub(super) fn parse_capture(mut arguments: Arguments) -> Result<Command, String> {
    let mut seen = BTreeSet::new();
    let (mut scene, mut out, mut archive, mut helper) = (None, None, None, None);
    let (mut preview, mut scale) = (None, None);
    let mut session = None;
    let mut settings = CaptureSettings::default();
    let mut timeout_secs = 120;
    while let Some(option) = arguments.next_project_option()? {
        let flag = option.to_str().ok_or_else(|| unknown_option(&option))?;
        if !seen.insert(flag.to_owned()) && !CaptureSettings::is_repeatable(flag) {
            return Err(unknown_option(&option));
        }
        match flag {
            "--cook" | "--offline" => {}
            "--ui-preview" => preview = Some(value_path(&mut arguments, flag)?),
            "--scale" => {
                scale = Some(
                    text_arg(&mut arguments, flag)?
                        .parse()
                        .map_err(|_| "invalid --scale")?,
                )
            }
            "--session" => session = Some(text_arg(&mut arguments, flag)?),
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
    if let Some(fret_file) = preview {
        if let Some(flag) = seen.iter().find(|flag| {
            !matches!(
                flag.as_str(),
                "--ui-preview"
                    | "--out"
                    | "--helper"
                    | "--timeout-secs"
                    | "--width"
                    | "--height"
                    | "--scale"
            )
        }) {
            return Err(format!("--ui-preview and {flag} are mutually exclusive"));
        }
        let options = UiPreviewShotOptions {
            fret_file,
            out: out.ok_or("capture requires --out <image.png>")?,
            helper,
            width: seen.contains("--width").then_some(settings.width),
            height: seen.contains("--height").then_some(settings.height),
            scale,
            timeout_secs: Some(timeout_secs),
        };
        options.validate()?;
        return Ok(Command::UiPreview {
            project: arguments.project,
            options,
        });
    }
    if scale.is_some() {
        return Err("--scale requires --ui-preview".into());
    }
    let cook = seen.contains("--cook");
    let trusted = arguments.trusted;
    if cook && archive.is_some() {
        return Err("--archive and --cook are mutually exclusive".into());
    }
    if seen.contains("--offline") == session.is_some() {
        return Err("capture requires --offline, --session or --ui-preview".into());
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
    Ok(Command::Capture {
        session,
        project: arguments.project(),
        options: ShotOptions {
            scene,
            out: out.ok_or("capture requires --out <image.png>")?,
            archive,
            helper,
            settings,
            timeout: Duration::from_secs(timeout_secs),
        },
    })
}
