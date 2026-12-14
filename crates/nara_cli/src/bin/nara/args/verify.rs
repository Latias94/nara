use std::{collections::BTreeSet, ffi::OsString, path::PathBuf};

use nara_cook::process::ProjectTrust;
use nara_project::workflow::verify::{BudgetOptions, VerifyOptions, VerifySuite};

use super::{Command, text_arg, unknown_option, value_path};

pub(super) fn parse_verify(
    project: PathBuf,
    mut arguments: impl Iterator<Item = OsString>,
) -> Result<Command, String> {
    let mut options = VerifyOptions::default();
    let mut budget = BudgetOptions::default();
    let mut seen = BTreeSet::new();
    while let Some(option) = arguments.next() {
        let flag = option.to_str().ok_or_else(|| unknown_option(&option))?;
        if !seen.insert(flag.to_owned()) {
            return Err(unknown_option(&option));
        }
        match flag {
            "--json" | "--budget" => {}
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
            "--budget-file" => options.budget_file = Some(value_path(&mut arguments, flag)?),
            "--budget-report" => budget.report_file = Some(value_path(&mut arguments, flag)?),
            "--strict" => budget.strict = true,
            "--max-vram-mb" => budget.limits.max_vram_mb = Some(float_limit(&mut arguments, flag)?),
            "--max-steady-gpu-allocs" => {
                budget.limits.max_steady_gpu_allocs = Some(limit(&mut arguments, flag)?)
            }
            "--max-frame-p95-ms" => {
                budget.limits.max_frame_p95_ms = Some(float_limit(&mut arguments, flag)?)
            }
            "--max-resident-assets" => {
                budget.limits.max_resident_assets = Some(limit(&mut arguments, flag)?)
            }
            "--trace-out" => budget.trace_out = Some(value_path(&mut arguments, flag)?),
            _ => return Err(unknown_option(&option)),
        }
    }
    if seen.contains("--budget") || options.suite == VerifySuite::Budget {
        if !seen.contains("--suite") {
            options.suite = VerifySuite::Budget;
        }
        budget.limits.max_entities = options.budgets.max_entities;
        if !matches!(options.suite, VerifySuite::Perf | VerifySuite::All) {
            options.budgets.max_entities = None;
        }
        options.budget = Some(budget);
    } else if budget != BudgetOptions::default()
        || (options.budget_file.is_some() && options.suite != VerifySuite::Perf)
    {
        return Err("runtime budget options require --budget or --suite budget".into());
    }
    options.validate()?;
    Ok(Command::Verify {
        project,
        options: Box::new(options),
        json: seen.contains("--json"),
    })
}

fn float_limit(arguments: &mut impl Iterator<Item = OsString>, flag: &str) -> Result<f64, String> {
    text_arg(arguments, flag)?
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite() && *value >= 0.0)
        .ok_or_else(|| format!("{flag} requires a finite nonnegative number"))
}

fn limit<T: std::str::FromStr>(
    arguments: &mut impl Iterator<Item = OsString>,
    flag: &str,
) -> Result<T, String> {
    text_arg(arguments, flag)?
        .parse()
        .map_err(|_| format!("{flag} requires a nonnegative integer"))
}
