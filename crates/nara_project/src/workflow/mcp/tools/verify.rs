use super::*;
use crate::workflow::mcp::arguments;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CheckpointArgs {
    op: String,
    mode: Option<String>,
    log: Option<PathBuf>,
    wasm: Option<PathBuf>,
}

pub(super) fn checkpoint(
    project: &Path,
    args: CheckpointArgs,
    control: &ToolControl<'_>,
) -> ToolOutput {
    match args.op.as_str() {
        "replay" => {
            match args.mode.as_deref() {
                Some("reconstruction") => {
                    return ToolOutput::unsupported("Replay reconstruction is unavailable.");
                }
                Some("regression") | None => {}
                _ => return ToolOutput::invalid("Unknown replay mode"),
            }
            let Some(log) = args.log else {
                return ToolOutput::invalid("Specify a replay log");
            };
            let result = replay::run_project(
                project,
                &project_path(project, log),
                &ReplayRunOptions {
                    wasm: args.wasm.map(|path| project_path(project, path)),
                    ..ReplayRunOptions::default()
                },
                ProjectTrust::Trusted,
                || control.stop(),
                log_build,
                log_output,
            );
            ToolOutput::report(&result, &result.diagnostics)
        }
        _ => ToolOutput::invalid("Unknown checkpoint operation"),
    }
}

pub(super) fn verify_dispatch(
    project: &Path,
    args: Value,
    trusted: bool,
    control: &ToolControl<'_>,
) -> ToolOutput {
    match args["suite"].as_str() {
        Some("check") => {
            let fix = match arguments::optional_bool(&args, "fix_sidecars") {
                Ok(fix) => fix.unwrap_or_default(),
                Err(e) => return e,
            };
            if fix {
                let mut execution = Execution::known(false);
                match nara_cook::check::check_project_with_observer(
                    project,
                    CheckOptions { fix_sidecars: true },
                    &mut || control.stop(),
                    |report| {
                        execution =
                            Execution::transaction(report.applied, report.transaction_id.clone())
                    },
                ) {
                    Ok(mut diagnostics) => {
                        match AuthoringSession::open_metadata_only(project) {
                            Ok(session) => match session.inspect() {
                                Ok(index) => {
                                    match nara_cook::check::check_project_sources_interruptible(
                                        &session,
                                        &index,
                                        true,
                                        true,
                                        &mut || control.stop(),
                                    ) {
                                        Ok(ds) => diagnostics.extend(ds),
                                        Err(e) => diagnostics.push(Diagnostic::from(&e)),
                                    }
                                }
                                Err(e) => diagnostics.extend_from_slice(e.diagnostics()),
                            },
                            Err(e) => diagnostics.push(Diagnostic::from(&e)),
                        }
                        ToolOutput::from_diagnostics(&diagnostics).executed(execution)
                    }
                    Err(error) => {
                        if let Some(tx) = nara_cook::check::fix_transaction_error(&error)
                            && let Some(report) =
                                crate::workflow::operation::transaction_failure(json!({}), tx, None)
                        {
                            return workflow_output(Ok(report));
                        }
                        ToolOutput::failed(Diagnostic::from(&error)).executed(execution)
                    }
                }
            } else {
                match InspectionContext::open_metadata_only(project).and_then(|context| {
                    context
                        .check_with_sources(project, &mut || control.stop())
                        .map_err(|error| Diagnostic::from(&error).into())
                }) {
                    Ok(diagnostics) => ToolOutput::from_diagnostics(&diagnostics),
                    Err(error) => ToolOutput::from_diagnostics(error.diagnostics()),
                }
            }
        }
        Some("replay_compare") => {
            let (expected, actual) = match (
                arguments::require_str(&args, "replay_log"),
                arguments::require_str(&args, "actual_log"),
            ) {
                (Ok(expected), Ok(actual)) => (expected, actual),
                (Err(e), _) | (_, Err(e)) => return e,
            };
            let result = replay::compare_logs(
                &project_path(project, expected),
                &project_path(project, actual),
                &Default::default(),
            );
            ToolOutput::report(&result, &result.diagnostics)
        }
        _ => with_args(args, |args: VerifyArgs| {
            if !trusted && args.requires_trust() {
                return Tool::Verify.trust_denial();
            }
            let trust = if trusted {
                ProjectTrust::Trusted
            } else {
                ProjectTrust::Untrusted
            };
            verify(project, args, trust, control)
        }),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct VerifyArgs {
    #[serde(default)]
    suite: VerifySuite,
    scene: Option<String>,
    replay_log: Option<PathBuf>,
    helper: Option<PathBuf>,
    #[serde(default)]
    budgets: PerfBudgets,
    #[serde(default)]
    budget_limits: BudgetLimits,
    budget_report: Option<PathBuf>,
    budget_file: Option<PathBuf>,
    strict: Option<bool>,
    trace_out: Option<PathBuf>,
}

impl VerifyArgs {
    pub(super) fn requires_trust(&self) -> bool {
        self.suite != VerifySuite::Static
            || self.budget_limits != BudgetLimits::default()
            || self.budget_report.is_some()
            || self.budget_file.is_some()
            || self.strict.unwrap_or_default()
            || self.trace_out.is_some()
    }
}

fn verify(
    project: &Path,
    args: VerifyArgs,
    trust: ProjectTrust,
    control: &ToolControl<'_>,
) -> ToolOutput {
    let budget_file = args.budget_file.map(|path| project_path(project, path));
    let budget = BudgetOptions {
        limits: args.budget_limits,
        report_file: args.budget_report.map(|path| project_path(project, path)),
        config_file: None,
        trace_out: args.trace_out.map(|path| project_path(project, path)),
        strict: args.strict.unwrap_or_default(),
    };
    let budget = if args.suite == VerifySuite::Budget
        || budget != BudgetOptions::default()
        || (args.suite != VerifySuite::Perf && budget_file.is_some())
    {
        Some(budget)
    } else {
        None
    };
    let report = verify_project(
        project,
        &VerifyOptions {
            suite: args.suite,
            scene: args.scene,
            trust,
            replay_log: args.replay_log.map(|path| project_path(project, path)),
            helper: args.helper.map(|path| project_path(project, path)),
            budgets: args.budgets,
            budget_file,
            budget,
            ..VerifyOptions::default()
        },
        || control.stop(),
        |event| build_event(control, event),
        log_output,
    );
    let mut output = ToolOutput::report(&report, &report.diagnostics);
    output.value["exit_code"] = json!(report.exit_code());
    output
}
