//! Turns the headless checks into deterministic CI results with a stable exit contract.

mod budget;
mod perf;

use std::{
    borrow::Cow,
    path::{Path, PathBuf},
    str::FromStr,
};

use nara_asset::SCENE_IMPORTER;
use nara_core::editor_ipc::VerifyBadgesWire;
use serde::{Deserialize, Serialize};

pub use budget::{BudgetCheck, BudgetOptions, BudgetReport, BudgetSnapshot, BudgetValue};
pub use perf::{PerfBudgets, PerfReport};

use crate::play::{BuildEvent, OutputLine, ProjectTrust};

use super::{
    check_project,
    diagnostics::{DIAGNOSTICS_SCHEMA_VERSION, Diagnostic, DiagnosticSeverity, diagnostics_ok},
    inspect::{
        ProjectInspection, StaticSpatialVerification, inspect_project, verify_static_spatial,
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
        if self.budgets.requires_capture() && perf_helper.is_none() {
            return Err("draw-call and frame-time budgets require --helper".into());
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
    #[serde(skip)]
    tool_error: bool,
}

impl VerifyReport {
    #[must_use]
    pub fn exit_code(&self) -> u8 {
        if self.ok {
            0
        } else if self.tool_error {
            1
        } else {
            2
        }
    }

    fn error(&mut self, code: &str, message: impl Into<String>) {
        self.tool_failure(Diagnostic::error(code, "verify", message));
    }

    fn tool_failure(&mut self, diagnostic: Diagnostic) {
        self.tool_error = true;
        self.diagnostics.push(diagnostic);
    }

    fn extend(&mut self, entries: impl IntoIterator<Item = Diagnostic>) {
        for entry in entries {
            self.tool_error |= entry.severity == DiagnosticSeverity::Error
                && matches!(
                    entry.code.as_str(),
                    "nara.manifest.read"
                        | "nara.manifest.parse"
                        | "nara.assets.io"
                        | "nara.scene.read"
                        | "nara.spatial.navmesh_read"
                        | "nara.spatial.navmesh_dependency_read"
                        | "nara.spatial.collision_asset_read"
                        | "nara.import.baozi_unavailable"
                        | "nara.import.unknown_importer"
                        | "nara.import.dependency_unavailable"
                        | "nara.import.dependency_io"
                        | "nara.import.read_dependency"
                        | "nara.import.read_source"
                        | "nara.schema.cache_io"
                        | "nara.inspect.asset_not_found"
                        | "nara.inspect.invalid_target"
                        | "nara.scene.wrong_importer"
                );
            self.diagnostics.push(entry);
        }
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
        tool_error: false,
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
    let trace = budget::prepare_trace(project, options, gameplay_log.as_deref());
    if run_static {
        match check_project(project) {
            Ok(diagnostics) => report.extend(diagnostics),
            Err(error) => {
                report.tool_error = true;
                report.extend([Diagnostic::from(&error)]);
            }
        }
    }
    if (run_static || run_perf) && !report.tool_error {
        match inspect_project(project) {
            Ok(inventory) => {
                let scenes = scene_selectors(&inventory, options.scene.as_deref());
                report.extend(inventory.diagnostics.iter().cloned());
                if run_static {
                    static_suite(project, &scenes, &mut report, &mut stop);
                }
                if run_perf && !stop() {
                    perf::run(
                        project,
                        options,
                        &inventory,
                        &scenes,
                        &mut report,
                        (&mut stop, &mut build, &mut output),
                    );
                }
            }
            Err(error) => {
                report.tool_error = true;
                report.extend(error.diagnostics().iter().cloned());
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
            report.tool_error |= !outcome.ok && !outcome.is_regression();
            report.extend(outcome.diagnostics.iter().cloned());
            report.gameplay = Some(outcome);
        }
    }
    if options.budget.is_some() && !stop() {
        budget::run(project, options, trace, &mut report, &mut stop, &mut output);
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
    project: &Path,
    scenes: &[String],
    report: &mut VerifyReport,
    stop: &mut impl FnMut() -> bool,
) {
    let mut results = Vec::new();
    for scene in scenes {
        if stop() {
            return;
        }
        match verify_static_spatial(project, Some(scene)) {
            Ok(result) => {
                report.extend(result.diagnostics.iter().cloned());
                results.push(result);
            }
            Err(error) => report.extend(error.diagnostics().iter().cloned()),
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
