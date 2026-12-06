use std::{collections::BTreeSet, ffi::OsString, path::PathBuf};

use nara_project::workflow::{ProjectTrust, verify::VerifyOptions};

use super::{Command, text_arg, unknown_option, value_path};

pub(super) fn parse_verify(
    project: PathBuf,
    mut arguments: impl Iterator<Item = OsString>,
) -> Result<Command, String> {
    let mut options = VerifyOptions::default();
    let mut seen = BTreeSet::new();
    while let Some(option) = arguments.next() {
        let flag = option.to_str().ok_or_else(|| unknown_option(&option))?;
        if !seen.insert(flag.to_owned()) {
            return Err(unknown_option(&option));
        }
        match flag {
            "--json" => {}
            "--trusted" => options.trust = ProjectTrust::Trusted,
            "--suite" => options.suite = text_arg(&mut arguments, flag)?.parse()?,
            "--scene" => options.scene = Some(text_arg(&mut arguments, flag)?),
            "--log" => options.replay_log = Some(value_path(&mut arguments, flag)?),
            "--helper" => options.helper = Some(value_path(&mut arguments, flag)?),
            "--max-entities" => options.budgets.max_entities = Some(limit(&mut arguments, flag)?),
            "--max-assets" => options.budgets.max_assets = Some(limit(&mut arguments, flag)?),
            "--max-source-bytes" => {
                options.budgets.max_source_bytes = Some(limit(&mut arguments, flag)?)
            }
            "--max-archive-bytes" => {
                options.budgets.max_archive_bytes = Some(limit(&mut arguments, flag)?)
            }
            "--max-cooked-products" => {
                options.budgets.max_cooked_products = Some(limit(&mut arguments, flag)?)
            }
            "--max-draw-calls" => {
                options.budgets.max_draw_calls = Some(limit(&mut arguments, flag)?)
            }
            "--max-frame-ns" => options.budgets.max_frame_ns = Some(limit(&mut arguments, flag)?),
            "--baseline-draw-calls" => {
                options.budgets.baseline_draw_calls = Some(limit(&mut arguments, flag)?)
            }
            _ => return Err(unknown_option(&option)),
        }
    }
    options.validate()?;
    Ok(Command::Verify {
        project,
        options: Box::new(options),
        json: seen.contains("--json"),
    })
}

fn limit<T: std::str::FromStr>(
    arguments: &mut impl Iterator<Item = OsString>,
    flag: &str,
) -> Result<T, String> {
    text_arg(arguments, flag)?
        .parse()
        .map_err(|_| format!("{flag} requires a nonnegative integer"))
}
