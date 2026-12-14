use std::{collections::BTreeSet, ffi::OsString, path::PathBuf};

use nara_bake_lighting::BakeLightingMode;

use super::{BakeLightingOptions, Command, text_arg, unknown_option, value_path};

pub(super) fn parse(args: impl Iterator<Item = OsString>) -> Result<Command, String> {
    let mut args = args.peekable();
    let mut project = args
        .peek()
        .is_some_and(|arg| !arg.as_encoded_bytes().starts_with(b"-"))
        .then(|| args.next().map(PathBuf::from))
        .flatten();
    let mut options = BakeLightingOptions::default();
    let mut json = false;
    let mut seen = BTreeSet::new();
    while let Some(arg) = args.next() {
        if !seen.insert(arg.clone()) {
            return Err(format!("duplicate option {arg:?}"));
        }
        match arg.to_str() {
            Some("--project") if project.is_none() => {
                project = Some(value_path(&mut args, "--project")?)
            }
            Some("--project") => {
                return Err("specify the project positionally or with --project, not both".into());
            }
            Some("--scene") => options.scene = Some(text_arg(&mut args, "--scene")?),
            Some("--samples") => options.samples = number(&mut args, "--samples")?,
            Some("--bounces") => options.bounces = number(&mut args, "--bounces")?,
            Some("--atlas-size") => options.atlas_size = number(&mut args, "--atlas-size")?,
            Some("--output-dir") => {
                options.output_dir = Some(value_path(&mut args, "--output-dir")?)
            }
            Some("--mode") => {
                options.mode = match text_arg(&mut args, "--mode")?.as_str() {
                    "indirect" => BakeLightingMode::Indirect,
                    "static" => BakeLightingMode::Static,
                    "mixed-shadowmask" => BakeLightingMode::MixedShadowmask,
                    _ => return Err("--mode requires indirect, static, or mixed-shadowmask".into()),
                };
            }
            Some("--directional") => options.directional_lightmaps = true,
            Some("--include-direct") => options.include_direct = true,
            Some("--pin-baked") => options.pin_baked = true,
            Some("--dry-run") => options.dry_run = true,
            Some("--json") => json = true,
            _ => return Err(unknown_option(&arg)),
        }
    }
    if options.include_direct
        && seen.contains(std::ffi::OsStr::new("--mode"))
        && options.mode != BakeLightingMode::Static
    {
        return Err("--include-direct requires --mode static when --mode is specified".into());
    }
    if options.samples == 0 {
        return Err("--samples must be positive".into());
    }
    Ok(Command::BakeLighting {
        project: project.unwrap_or_else(|| PathBuf::from(".")),
        options,
        json,
    })
}

fn number(args: &mut impl Iterator<Item = OsString>, label: &str) -> Result<u32, String> {
    text_arg(args, label)?
        .parse()
        .map_err(|_| format!("{label} requires an unsigned 32-bit integer"))
}
