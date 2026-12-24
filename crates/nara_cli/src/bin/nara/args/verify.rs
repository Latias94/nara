use std::{collections::BTreeSet, ffi::OsString};

use nara_project::workflow::verify::{BudgetOptions, VerifyOptions, VerifySuite};

use super::{Arguments, Command, text_arg, unknown_option, value_path};

pub(super) fn parse_verify(mut arguments: Arguments) -> Result<Command, String> {
    let suite = match text_arg(&mut arguments, "suite")?.as_str() {
        "gameplay" => VerifySuite::Gameplay,
        "perf" => VerifySuite::Perf,
        "budget" => VerifySuite::Budget,
        "all" => VerifySuite::All,
        _ => return Err("expected verify gameplay, perf, budget, replay or all".into()),
    };
    let mut options = VerifyOptions {
        suite,
        trust: arguments.trust(),
        ..Default::default()
    };
    let mut budget = BudgetOptions::default();
    let mut seen = BTreeSet::new();
    while let Some(option) = arguments.next_project_option()? {
        let flag = option.to_str().ok_or_else(|| unknown_option(&option))?;
        if !seen.insert(flag.to_owned()) {
            return Err(unknown_option(&option));
        }
        match flag {
            "--budget" if suite != VerifySuite::Budget => {}
            "--bin" | "--features" | "--release"
                if matches!(suite, VerifySuite::Gameplay | VerifySuite::All) =>
            {
                match flag {
                    "--bin" => options.replay.binary = Some(text_arg(&mut arguments, flag)?),
                    "--features" => {
                        super::push_features(&mut options.replay.features, &mut arguments)?
                    }
                    _ => options.replay.release = true,
                }
            }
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
    if suite == VerifySuite::Budget && budget.report_file.is_some() && options.helper.is_some() {
        return Err("--budget-report and --helper are mutually exclusive".into());
    }
    if seen.contains("--budget")
        || options.suite == VerifySuite::Budget
        || (suite == VerifySuite::All && budget != BudgetOptions::default())
    {
        budget.limits.max_entities = options.budgets.max_entities;
        if !matches!(options.suite, VerifySuite::Perf | VerifySuite::All) {
            options.budgets.max_entities = None;
        }
        options.budget = Some(budget);
    } else if budget != BudgetOptions::default()
        || (options.budget_file.is_some() && options.suite != VerifySuite::Perf)
    {
        return Err("runtime budget options require verify budget or --budget".into());
    }
    options.validate()?;
    Ok(Command::Verify {
        project: arguments.project(),
        options: Box::new(options),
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
