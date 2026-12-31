//! Turns the headless checks into deterministic CI results with a stable exit contract.

mod budget;
mod perf;

use std::{
    borrow::Cow,
    io,
    path::{Path, PathBuf},
    str::FromStr,
};

use nara_asset::{AssetId, SCENE_IMPORTER};
use nara_cook::{baked_scene::DeliveryScene, source::InspectionMode};
use nara_dev_protocol::editor_ipc::VerifyBadgesWire;
use nara_manifest::ProjectManifest;
use serde::{Deserialize, Serialize};

pub use budget::{BudgetCheck, BudgetOptions, BudgetReport, BudgetSnapshot, BudgetValue};
pub use perf::{PerfBudgets, PerfReport};

use nara_cook::{
    cargo::BuildEvent,
    process::{OutputLine, ProjectTrust},
};

use super::{
    ProjectCheckError,
    diagnostics::{
        DIAGNOSTICS_SCHEMA_VERSION, Diagnostic, DiagnosticSeverity, FailureKind, diagnostics_ok,
    },
    inspect::{
        InspectionContext, ProjectInspection, StaticSpatialVerification,
        verify_static_spatial_with_context,
    },
    read_manifest_config,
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
    /// Optional limits file shared by the perf and runtime budget gates.
    pub budget_file: Option<PathBuf>,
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
        let shared = PerfBudgets {
            health: (self.suite == VerifySuite::Budget)
                .then_some(self.budgets.health)
                .flatten(),
            ..Default::default()
        };
        if (perf_helper.is_some() || self.budgets != shared)
            && !self.suite.includes(VerifySuite::Perf)
        {
            return Err("performance options require the perf or all suite".into());
        }
        Ok(())
    }

    fn budget_file(&self) -> Option<&Path> {
        self.budget_file
            .as_deref()
            .or_else(|| self.budget.as_ref()?.config_file.as_deref())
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

    fn protected_inputs<'a>(
        &'a self,
        manifest: &'a Path,
        evidence: Option<&'a Path>,
        gameplay_log: Option<&'a Path>,
    ) -> impl Iterator<Item = &'a Path> {
        // Replay opens explicit paths relative to the caller, including the Wasm module.
        [
            Some(manifest),
            self.budget_file(),
            evidence,
            self.helper.as_deref(),
            gameplay_log,
            self.replay.wasm.as_deref(),
        ]
        .into_iter()
        .flatten()
    }
}

#[derive(Debug, Serialize)]
pub struct VerifyReport {
    pub schema_version: u32,
    pub suite: VerifySuite,
    pub ok: bool,
    pub diagnostics: Vec<Diagnostic>,
    pub badges: VerifyBadgesWire,
    pub delivery_scenes: Vec<DeliveryScene>,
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
    stop_requested: impl FnMut() -> bool,
    mut build: impl FnMut(BuildEvent),
    mut output: impl FnMut(OutputLine),
) -> VerifyReport {
    let mut report = VerifyReport {
        schema_version: DIAGNOSTICS_SCHEMA_VERSION,
        suite: options.suite,
        ok: false,
        diagnostics: Vec::new(),
        badges: VerifyBadgesWire::default(),
        delivery_scenes: Vec::new(),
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
    let mut stop = crate::workflow::sticky_cancellation(stop_requested);
    if stop() {
        report.error("nara.verify.interrupted", "Verification was interrupted");
        return report.finish();
    }
    let gameplay_log = options.gameplay_log(project);
    let manifest = verify_manifest(project, options, run_static || run_perf);
    if let Err(error) = &manifest {
        report.diagnostics.push(Diagnostic::from(error));
    }
    let limits = manifest.as_ref().ok().map(|manifest| {
        budget::resolve_limits(
            manifest.as_ref(),
            options.budget_file(),
            options.budget.as_ref(),
            options.budgets.health,
        )
    });
    let perf_health = run_perf
        && options.budget.is_none()
        && matches!(&limits, Some(Ok(l)) if l.health.is_some());
    let budget_inputs =
        budget::prepare_inputs(project, options, gameplay_log.as_deref(), perf_health);
    if (run_static || run_perf)
        && let Ok(Some(manifest)) = &manifest
    {
        let inspection =
            InspectionContext::from_manifest(project, manifest.clone()).and_then(|mut context| {
                context.pin_scene_documents(&mut stop)?;
                let mode = if run_static {
                    InspectionMode::Validate
                } else {
                    InspectionMode::MetadataOnly
                };
                let inventory =
                    context.inventory(project, options.scene.as_deref(), mode, &mut stop)?;
                Ok((context, inventory))
            });
        match inspection {
            Ok((context, inventory)) => {
                report
                    .delivery_scenes
                    .clone_from(&inventory.delivery_scenes);
                if run_static {
                    match context.check(project, &mut stop) {
                        Err(ProjectCheckError::Cancelled(_)) => {}
                        Ok(mut diagnostics) => {
                            nara_cook::source::DeliveryDependencyReport::retain_inventory_diagnostics(&inventory.delivery_scenes, &mut diagnostics);
                            report.diagnostics.extend(diagnostics);
                        }
                        Err(error) => report.diagnostics.push(Diagnostic::from(&error)),
                    }
                }
                let check_failed = report.failure_kind() == Some(FailureKind::Tool);
                report
                    .diagnostics
                    .extend(inventory.diagnostics.iter().cloned());
                if !check_failed && !stop() {
                    let scenes = scene_selectors(&context, &inventory, options.scene.as_deref());
                    if run_static {
                        static_suite(&context, &scenes, &mut report, &mut stop);
                    }
                    if run_perf
                        && !stop()
                        && let Some(Ok(limits)) = &limits
                    {
                        perf::run(
                            project,
                            (options, limits),
                            &context,
                            &inventory,
                            &scenes,
                            &mut report,
                            (&mut stop, &mut build, &mut output),
                        );
                    }
                }
            }
            Err(error) if error.is_cancelled() => {}
            Err(error) => {
                report.diagnostics.extend_from_slice(error.diagnostics());
            }
        }
    } else if let Ok(Some(manifest)) = &manifest
        && (manifest.delivery.as_ref().is_some_and(|delivery| {
            nara_cook::project::delivery_entries(delivery)
                .next()
                .is_some()
        }) || options.scene.is_some())
    {
        match InspectionContext::from_manifest(project, manifest.clone()) {
            Ok(context) => {
                if let Ok(closure) = context.delivery_dependencies(
                    options.scene.as_deref(),
                    InspectionMode::MetadataOnly,
                    &mut stop,
                ) {
                    report.delivery_scenes = closure.scenes;
                    report.diagnostics.extend(closure.diagnostics);
                }
            }
            Err(error) => report.diagnostics.extend_from_slice(error.diagnostics()),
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
    if let (Some(inputs), Some(Ok(limits)), Ok(manifest)) = (budget_inputs, &limits, &manifest)
        && (!perf_health || report.perf.as_ref().is_some_and(|p| !p.capture_failed))
        && !stop()
    {
        budget::run(
            project,
            options,
            inputs,
            (manifest.as_ref(), limits),
            &mut report,
            &mut stop,
            &mut output,
        );
    }
    if let Some(Err(error)) = limits {
        report
            .diagnostics
            .push(error.diagnostic(options.budget_file()));
    }
    if stop() {
        report.error("nara.verify.interrupted", "Verification was interrupted");
    }
    report.finish()
}

fn verify_manifest(
    project: &Path,
    options: &VerifyOptions,
    needs_inspection: bool,
) -> Result<Option<ProjectManifest>, ProjectCheckError> {
    match read_manifest_config(project) {
        Ok(manifest) => Ok(Some(manifest)),
        Err(ProjectCheckError::Read { source, .. })
            if !needs_inspection
                && options.budget.is_none()
                && source.kind() == io::ErrorKind::NotFound =>
        {
            Ok(None)
        }
        Err(ProjectCheckError::Read { source, .. })
            if !needs_inspection
                && options
                    .budget
                    .as_ref()
                    .is_some_and(|budget| budget.report_file.is_some())
                && source.kind() == io::ErrorKind::NotFound
                && project.is_dir()
                && options
                    .scene
                    .as_deref()
                    .is_none_or(|scene| scene.parse::<AssetId>().is_ok()) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn scene_selectors(
    context: &InspectionContext,
    inventory: &ProjectInspection,
    scene: Option<&str>,
) -> Vec<String> {
    if let Some(scene) = scene {
        return vec![scene.into()];
    }
    if let Some(entries) = context.entry_scene_selectors() {
        return entries;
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
        if let Some(pinned) = context.pinned_scene_without_source(scene, &report.delivery_scenes) {
            report
                .diagnostics
                .push(super::inspect::authored_scene_unavailable(pinned));
            continue;
        }
        match verify_static_spatial_with_context(context, Some(scene), stop) {
            Err(error) if error.is_cancelled() => return,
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
