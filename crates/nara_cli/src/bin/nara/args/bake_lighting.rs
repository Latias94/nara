use std::{collections::BTreeSet, ffi::OsString};

use nara_bake_lighting::BakeLightingMode;

use super::{Arguments, BakeLightingOptions, Command, text_arg, unknown_option, value_path};

pub(super) fn parse(mut args: Arguments) -> Result<Command, String> {
    let mut options = BakeLightingOptions::default();
    let mut json = false;
    let mut seen = BTreeSet::new();
    while let Some(arg) = args.next_project_option()? {
        if !seen.insert(arg.clone()) {
            return Err(format!("duplicate option {arg:?}"));
        }
        match arg.to_str() {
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
    options.validate_mode(seen.contains(std::ffi::OsStr::new("--mode")))?;
    if options.samples == 0 {
        return Err("--samples must be positive".into());
    }
    Ok(Command::BakeLighting {
        project: args.project(),
        options,
        json,
    })
}

fn number(args: &mut impl Iterator<Item = OsString>, label: &str) -> Result<u32, String> {
    text_arg(args, label)?
        .parse()
        .map_err(|_| format!("{label} requires an unsigned 32-bit integer"))
}
