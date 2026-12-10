use std::{collections::BTreeSet, ffi::OsString, path::PathBuf};

use super::{BakeLightingOptions, Command, require_end, text_arg, unknown_option, value_path};

pub(super) fn parse(mut args: impl Iterator<Item = OsString>) -> Result<Command, String> {
    let mut project = PathBuf::from(".");
    let mut options = BakeLightingOptions::default();
    let mut json = false;
    let mut seen = BTreeSet::new();
    while let Some(arg) = args.next() {
        if !seen.insert(arg.clone()) {
            return Err(format!("duplicate option {arg:?}"));
        }
        match arg.to_str() {
            Some("-h" | "--help") => {
                require_end(args)?;
                return Ok(Command::Help);
            }
            Some("--project") => project = value_path(&mut args, "--project")?,
            Some("--scene") => options.scene = Some(text_arg(&mut args, "--scene")?),
            Some("--samples") => options.samples = number(&mut args, "--samples")?,
            Some("--bounces") => options.bounces = number(&mut args, "--bounces")?,
            Some("--atlas-size") => options.atlas_size = number(&mut args, "--atlas-size")?,
            Some("--output-dir") => {
                options.output_dir = Some(value_path(&mut args, "--output-dir")?)
            }
            Some("--include-direct") => options.include_direct = true,
            Some("--dry-run") => options.dry_run = true,
            Some("--json") => json = true,
            _ => return Err(unknown_option(&arg)),
        }
    }
    if options.samples == 0 {
        return Err("--samples must be positive".into());
    }
    Ok(Command::BakeLighting {
        project,
        options,
        json,
    })
}

fn number(args: &mut impl Iterator<Item = OsString>, label: &str) -> Result<u32, String> {
    text_arg(args, label)?
        .parse()
        .map_err(|_| format!("{label} requires an unsigned 32-bit integer"))
}
