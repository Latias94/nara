//! Turns the headless checks into deterministic CI results with a stable exit contract.

mod budget;
mod perf;

use std::{
    borrow::Cow,
    path::{Path, PathBuf},
    str::FromStr,
};

use nara_asset::SCENE_IMPORTER;
use nara_dev_protocol::editor_ipc::VerifyBadgesWire;
use serde::{Deserialize, Serialize};

pub use budget::{BudgetCheck, BudgetOptions, BudgetReport, BudgetSnapshot, BudgetValue};
pub use perf::{PerfBudgets, PerfReport};

use crate::play::{BuildEvent, OutputLine, ProjectTrust};

use super::{
    diagnostics::{
        DIAGNOSTICS_SCHEMA_VERSION, Diagnostic, DiagnosticSeverity, FailureKind, diagnostics_ok,
    },
    inspect::{
        InspectionContext, ProjectInspection, StaticSpatialVerification,
        verify_static_spatial_with_context,
    },
    replay::{ReplayOutcome, ReplayRunOptions, run_project},
};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerifySuite {
    #[default]
    Static,
    Gameplay,
    Perf,
    All,
    Budget,
}

impl VerifySuite {
    fn includes(self, suite: Self) -> bool {
        self == suite || self == Self::All
    }
}

impl FromStr for VerifySuite {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "static" => Ok(Self::Static),
            "gameplay" => Ok(Self::Gameplay),
            "perf" => Ok(Self::Perf),
            "all" => Ok(Self::All),
            "budget" => Ok(Self::Budget),
            _ => Err("--suite requires static, gameplay, perf, all, or budget".into()),
        }
    }
}

#[derive(Debug, Default)]
pub struct VerifyOptions {
    pub suite: VerifySuite,
    pub scene: Option<String>,
    pub trust: ProjectTrust,
    pub replay_log: Option<PathBuf>,
    pub replay: ReplayRunOptions,
    /// Capture helper. With live budgeting and capture limits, it must support both protocols.
    pub helper: Option<PathBuf>,
    pub budgets: PerfBudgets,
    /// Runs the runtime budget gate. Use `VerifySuite::Budget` for a budget-only run.
    pub budget: Option<BudgetOptions>,
}

impl VerifyOptions {
    pub fn validate(&self) -> Result<(), String> {
        if self.suite == VerifySuite::Budget && self.budget.is_none() {
            return Err("the budget suite requires --budget".into());
        }
        if self.replay_log.is_some() && !self.suite.includes(VerifySuite::Gameplay) {
            return Err("--log requires the gameplay or all suite".into());
        }
        let perf_helper = self.perf_helper();
        if (perf_helper.is_some() || self.budgets != PerfBudgets::default())
            && !self.suite.includes(VerifySuite::Perf)
        {
            return Err("performance options require the perf or all suite".into());
        }
        Ok(())
    }

    fn perf_helper(&self) -> Option<&Path> {
        if self
            .budget
            .as_ref()
            .is_some_and(|budget| budget.report_file.is_none())
            && !self.budgets.requires_capture()
        {
            None
        } else {
            self.helper.as_deref()
        }
    }

    fn gameplay_log(&self, project: &Path) -> Option<Cow<'_, Path>> {
        self.suite.includes(VerifySuite::Gameplay).then(|| {
            self.replay_log
                .as_deref()
                .map_or_else(|| Cow::Owned(project.join("replay.json")), Cow::Borrowed)
        })
    }
}

#[derive(Debug, Serialize)]
pub struct VerifyReport {
    pub schema_version: u32,
    pub suite: VerifySuite,
    pub ok: bool,
    pub diagnostics: Vec<Diagnostic>,
    pub badges: VerifyBadgesWire,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub static_scenes: Option<Vec<StaticSpatialVerification>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gameplay: Option<ReplayOutcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub perf: Option<PerfReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget: Option<BudgetReport>,
}

impl VerifyReport {
    #[must_use]
    pub fn exit_code(&self) -> u8 {
        self.failure_kind().map_or(0, FailureKind::exit_code)
    }

    pub fn failure_kind(&self) -> Option<FailureKind> {
        FailureKind::from_diagnostics(&self.diagnostics)
    }

    fn error(&mut self, code: &str, message: impl Into<String>) {
        self.diagnostics
            .push(Diagnostic::error(code, "verify", message));
    }

    fn finish(mut self) -> Self {
        self.diagnostics.sort_unstable();
        self.diagnostics.dedup();
        self.ok = diagnostics_ok(&self.diagnostics);
        self
    }
}

pub fn verify_project(
    project: &Path,
    options: &VerifyOptions,
    mut stop_requested: impl FnMut() -> bool,
    mut build: impl FnMut(BuildEvent),
    mut output: impl FnMut(OutputLine),
) -> VerifyReport {
    let mut report = VerifyReport {
        schema_version: DIAGNOSTICS_SCHEMA_VERSION,
        suite: options.suite,
        ok: false,
        diagnostics: Vec::new(),
        badges: VerifyBadgesWire::default(),
        static_scenes: None,
        gameplay: None,
        perf: None,
        budget: None,
    };
    if let Err(error) = options.validate() {
        report.error("nara.verify.invalid_arguments", error);
        return report.finish();
    }
    let run_static = options.suite.includes(VerifySuite::Static);
    let run_perf = options.suite.includes(VerifySuite::Perf);
    let mut interrupted = false;
    let mut stop = || {
        interrupted = interrupted || stop_requested();
        interrupted
    };
    if stop() {
        report.error("nara.verify.interrupted", "Verification was interrupted");
        return report.finish();
    }
    let gameplay_log = options.gameplay_log(project);
    let budget_inputs = budget::prepare_inputs(project, options, gameplay_log.as_deref());
    if run_static || run_perf {
        let inspection = InspectionContext::open(project).and_then(|context| {
            let inventory = context.inventory(project)?;
            Ok((context, inventory))
        });
        match inspection {
            Ok((context, inventory)) => {
                if run_static {
                    match context.check(project) {
                        Ok(diagnostics) => report.diagnostics.extend(diagnostics),
                        Err(error) => report.diagnostics.push(Diagnostic::from(&error)),
                    }
                }
                if report.failure_kind() != Some(FailureKind::Tool) {
                    let scenes = scene_selectors(&inventory, options.scene.as_deref());
                    report
                        .diagnostics
                        .extend(inventory.diagnostics.iter().cloned());
                    if run_static {
                        static_suite(&context, &scenes, &mut report, &mut stop);
                    }
                    if run_perf && !stop() {
                        perf::run(
                            project,
                            options,
                            &context,
                            &inventory,
                            &scenes,
                            &mut report,
                            (&mut stop, &mut build, &mut output),
                        );
                    }
                }
            }
            Err(error) => {
                report.diagnostics.extend_from_slice(error.diagnostics());
            }
        }
    }
    if let Some(baseline) = gameplay_log.as_deref()
        && !stop()
    {
        if options.trust != ProjectTrust::Trusted {
            report.error(
                "nara.verify.gameplay_untrusted",
                "Gameplay verification was skipped. Pass --trusted to run the game replay probe.",
            );
        } else {
            let outcome = run_project(
                project,
                baseline,
                &options.replay,
                options.trust,
                &mut stop,
                &mut build,
                &mut output,
            );
            report.diagnostics.extend_from_slice(&outcome.diagnostics);
            report.gameplay = Some(outcome);
        }
    }
    if let Some(inputs) = budget_inputs
        && !stop()
    {
        budget::run(
            project,
            options,
            inputs,
            &mut report,
            &mut stop,
            &mut output,
        );
    }
    if stop() {
        report.error("nara.verify.interrupted", "Verification was interrupted");
    }
    report.finish()
}

fn scene_selectors(inventory: &ProjectInspection, scene: Option<&str>) -> Vec<String> {
    if let Some(scene) = scene {
        return vec![scene.into()];
    }
    if let Some(profile) = &inventory.delivery
        && !profile.scenes.is_empty()
    {
        return profile.scenes.iter().map(ToString::to_string).collect();
    }
    inventory
        .assets
        .iter()
        .filter(|asset| asset.importer == SCENE_IMPORTER)
        .map(|asset| asset.asset_id.to_string())
        .collect()
}

fn static_suite(
    context: &InspectionContext,
    scenes: &[String],
    report: &mut VerifyReport,
    stop: &mut impl FnMut() -> bool,
) {
    let mut results = Vec::new();
    for scene in scenes {
        if stop() {
            return;
        }
        match verify_static_spatial_with_context(context, Some(scene)) {
            Ok(result) => {
                report.diagnostics.extend_from_slice(&result.diagnostics);
                results.push(result);
            }
            Err(error) => report.diagnostics.extend_from_slice(error.diagnostics()),
        }
    }
    if scenes.is_empty() {
        report.diagnostics.push(Diagnostic::new(
            "nara.verify.no_scenes",
            DiagnosticSeverity::Info,
            "verify",
            "No authored scenes were available for spatial verification",
        ));
    }
    if let [scene] = results.as_slice()
        && scenes.len() == 1
    {
        report.badges.verified_scene_rev = scene.verified_scene_rev.clone();
        report.badges.floating_count = scene.floating_count;
        report.badges.penetration_count = scene.penetration_count;
        report.badges.navmesh_reachable = scene.navmesh_reachable;
    }
    report.static_scenes = Some(results);
}
