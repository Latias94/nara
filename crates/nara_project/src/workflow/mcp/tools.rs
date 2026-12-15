#[cfg(feature = "delivery")]
mod delivery;
mod schema;

use std::{
    io::{self, Write as _},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

use super::{McpOptions, ToolControl, editor};
use nara_manifest::BudgetLimits;

use crate::{
    play::{BuildEvent, BuildRequest, OutputLine, ProjectTrust},
    workflow::{
        CargoPackage, CheckOptions, SCHEMA_BINARY, SCHEMA_CACHE_PATH,
        diagnostics::{DIAGNOSTICS_SCHEMA_VERSION, Diagnostic, diagnostics_ok},
        inspect::{
            InspectError, InspectionContext, digest_interruptible, inspect_asset_interruptible,
            inspect_scene_with_context, inspect_schema_example, inspect_schema_list,
            query_interruptible,
        },
        refresh_schema_interruptible,
        verify::{BudgetOptions, PerfBudgets, VerifyOptions, VerifySuite, verify_project},
    },
};

#[derive(Clone, Copy)]
pub(super) enum Tool {
    InspectProject,
    InspectAsset,
    InspectScene,
    SpatialQuery,
    SchemaExample,
    SchemaList,
    SchemaRefresh,
    Check,
    Verify,
    Shot,
    Cook,
    BakeLighting,
    SubmitProposal,
    ProposalStatus,
    LiveSnapshot,
}

impl Tool {
    pub(super) const ALL: [Self; 15] = [
        Self::InspectProject,
        Self::InspectAsset,
        Self::InspectScene,
        Self::SpatialQuery,
        Self::SchemaExample,
        Self::SchemaList,
        Self::SchemaRefresh,
        Self::Check,
        Self::Verify,
        Self::Shot,
        Self::Cook,
        Self::BakeLighting,
        Self::SubmitProposal,
        Self::ProposalStatus,
        Self::LiveSnapshot,
    ];

    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::InspectProject => "nara_inspect_project",
            Self::InspectAsset => "nara_inspect_asset",
            Self::InspectScene => "nara_inspect_scene",
            Self::SpatialQuery => "nara_spatial_query",
            Self::SchemaExample => "nara_schema_example",
            Self::SchemaList => "nara_schema_list",
            Self::SchemaRefresh => "nara_schema_refresh",
            Self::Check => "nara_check",
            Self::Verify => "nara_verify",
            Self::Shot => "nara_shot",
            Self::Cook => "nara_cook",
            Self::BakeLighting => "nara_bake_lighting",
            Self::SubmitProposal => "nara_editor_submit_proposal",
            Self::ProposalStatus => "nara_editor_proposal_status",
            Self::LiveSnapshot => "nara_editor_live_snapshot",
        }
    }

    pub(super) const fn available(self) -> bool {
        !matches!(self, Self::Shot | Self::Cook | Self::BakeLighting) || cfg!(feature = "delivery")
    }

    pub(super) fn definition(self, options: &McpOptions) -> Option<Value> {
        self.available().then(|| schema::definition(self, options))
    }

    pub(super) const fn narrowing_hint(self) -> &'static str {
        match self {
            Self::InspectProject => {
                "Specify an asset_prefix to narrow the inventory, or use `nara inspect --json` for the full report."
            }
            Self::InspectScene => {
                "Select a scene or prefab by path or UUID, or use `nara inspect --json` for the full report."
            }
            Self::InspectAsset => {
                "Use `nara inspect --asset <path|uuid> --json` for the full report."
            }
            Self::SpatialQuery => {
                "Use `nara inspect <project> --spatial-query <spec> --json` for the full result and spatial revisions."
            }
            Self::Verify => {
                "Choose one suite or scene, or use `nara verify --json` for the full report."
            }
            Self::Shot => {
                "Select one camera or probe, or use `nara shot --json` for the full report."
            }
            Self::LiveSnapshot => {
                "Request mode=status to retrieve the Play fence without the full snapshot."
            }
            Self::SchemaExample => {
                "Use `nara inspect --schema-example --json` for the full schema and example."
            }
            Self::SchemaList => {
                "Specify a component_prefix, or use `nara schema` for cached schemas."
            }
            Self::SchemaRefresh => "Use `nara schema --trusted` for the full refresh output.",
            Self::Check => "Use `nara check --json` for all diagnostics.",
            Self::Cook => "Use `nara cook --json` for the full report.",
            Self::BakeLighting => {
                "Select one scene or use `nara bake-lighting --json` for the full report."
            }
            Self::SubmitProposal | Self::ProposalStatus => {
                "Use nara_editor_proposal_status with the proposal ID to confirm its recorded state."
            }
        }
    }

    const fn is_editor(self) -> bool {
        matches!(
            self,
            Self::SubmitProposal | Self::ProposalStatus | Self::LiveSnapshot
        )
    }

    const fn requires_trust(self) -> bool {
        self.is_editor()
            || matches!(
                self,
                Self::SchemaRefresh | Self::Shot | Self::Cook | Self::BakeLighting
            )
    }

    pub(super) fn access_denial(self, options: &McpOptions) -> Option<ToolOutput> {
        if self.requires_trust() && !options.trusted {
            return Some(self.trust_denial());
        }
        if self.is_editor() && !options.editor_ipc {
            return Some(ToolOutput::failed(Diagnostic::error(
                "nara.mcp.editor_ipc_disabled",
                "mcp",
                "Restart `nara mcp serve` with --trusted --editor-ipc to use editor tools.",
            )));
        }
        None
    }

    fn trust_denial(self) -> ToolOutput {
        ToolOutput::failed(Diagnostic::error(
            "nara.mcp.trust_required",
            "mcp",
            format!(
                "{} requires a session started with --trusted for this operation.",
                self.name()
            ),
        ))
    }

    pub(super) fn execute(
        self,
        project: &Path,
        editor_ipc_dir: Option<&Path>,
        trusted: bool,
        args: Value,
        control: &ToolControl<'_>,
    ) -> ToolOutput {
        if let Some(interrupted) = control.stop_before_tool(self) {
            return interrupted;
        }
        let result = match self {
            Self::InspectProject => {
                with_args(args, |args| inspect_inventory(project, args, control))
            }
            Self::InspectAsset => with_args(args, |args: AssetArgs| {
                inspected(
                    inspect_asset_interruptible(project, &args.asset, &mut || control.stop()),
                    |report| &report.diagnostics,
                )
            }),
            Self::InspectScene => {
                with_args(args, |args| inspect_selected_scene(project, args, control))
            }
            Self::SpatialQuery => with_args(args, |args: QueryArgs| {
                inspected(
                    query_interruptible(project, args.scene.as_deref(), &args.query, &mut || {
                        control.stop()
                    }),
                    |report| &report.diagnostics,
                )
            }),
            Self::SchemaExample => with_args(args, |args: SchemaArgs| {
                inspected(
                    inspect_schema_example(project, &args.component_type),
                    |report| &report.diagnostics,
                )
            }),
            Self::SchemaList => with_args(args, |args: SchemaListArgs| {
                inspected(
                    inspect_schema_list(project, args.component_prefix.as_deref()),
                    |report| &report.diagnostics,
                )
            }),
            Self::SchemaRefresh => with_args(args, |_: EmptyArgs| refresh_schema(project, control)),
            Self::Check => with_args(args, |args: CheckArgs| {
                if args.fix_sidecars && !trusted {
                    return self.trust_denial();
                }
                if control.stop() {
                    return ToolOutput::from_diagnostics(&[]);
                }
                match nara_cook::check::check_project_interruptible(
                    project,
                    CheckOptions {
                        fix_sidecars: args.fix_sidecars,
                    },
                    &mut || control.stop(),
                ) {
                    Err(nara_cook::project::ProjectCheckError::Cancelled(_)) => {
                        ToolOutput::from_diagnostics(&[])
                    }
                    Ok(diagnostics) => ToolOutput::from_diagnostics(&diagnostics),
                    Err(error) => ToolOutput::failed(Diagnostic::from(&error)),
                }
            }),
            Self::Verify => with_args(args, |args: VerifyArgs| {
                if !trusted && args.requires_trust() {
                    return self.trust_denial();
                }
                let trust = if trusted {
                    ProjectTrust::Trusted
                } else {
                    ProjectTrust::Untrusted
                };
                verify(project, args, trust, control)
            }),
            #[cfg(feature = "delivery")]
            Self::Shot => with_args(args, |args| delivery::shot(project, args, control)),
            #[cfg(feature = "delivery")]
            Self::Cook => with_args(args, |_: EmptyArgs| delivery::cook(project, control)),
            #[cfg(feature = "delivery")]
            Self::BakeLighting => {
                let explicit_mode = args.get("mode").is_some();
                with_args(args, |args| {
                    delivery::bake_lighting(project, args, explicit_mode, control)
                })
            }
            #[cfg(not(feature = "delivery"))]
            Self::Shot | Self::Cook | Self::BakeLighting => ToolOutput::failed(Diagnostic::error(
                "nara.mcp.feature_unavailable",
                "mcp",
                "This tool requires a Nara CLI built with the delivery feature.",
            )),
            Self::SubmitProposal => {
                with_args(args, |args| editor::submit(project, editor_ipc_dir, args))
            }
            Self::ProposalStatus => {
                with_args(args, |args| editor::status(project, editor_ipc_dir, args))
            }
            Self::LiveSnapshot => {
                with_args(args, |args| editor::live(project, editor_ipc_dir, args))
            }
        };
        control.finish(self, result)
    }
}

fn with_args<T: DeserializeOwned>(args: Value, run: impl FnOnce(T) -> ToolOutput) -> ToolOutput {
    if !args.is_object() {
        return ToolOutput::invalid("Tool arguments must be a JSON object");
    }
    match serde_json::from_value(args) {
        Ok(args) => run(args),
        Err(error) => ToolOutput::invalid(error.to_string()),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyArgs {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckArgs {
    #[serde(default)]
    fix_sidecars: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectArgs {
    asset_prefix: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AssetArgs {
    asset: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SchemaListArgs {
    component_prefix: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SceneArgs {
    scene: Option<String>,
    #[serde(default)]
    spatial_digest: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QueryArgs {
    scene: Option<String>,
    query: crate::workflow::inspect::SpatialQuerySpec,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SchemaArgs {
    component_type: String,
}

fn inspected<T: Serialize>(
    report: Result<T, InspectError>,
    diagnostics: impl FnOnce(&T) -> &[Diagnostic],
) -> ToolOutput {
    match report {
        Err(error) if error.is_cancelled() => ToolOutput::from_diagnostics(&[]),
        Ok(report) => ToolOutput::report(&report, diagnostics(&report)),
        Err(error) => ToolOutput::from_diagnostics(error.diagnostics()),
    }
}

fn inspect_inventory(project: &Path, args: ProjectArgs, control: &ToolControl<'_>) -> ToolOutput {
    let report = InspectionContext::open(project)
        .and_then(|context| {
            context.inventory(
                project,
                None,
                nara_cook::source::InspectionMode::MetadataOnly,
                &mut || control.stop(),
            )
        })
        .map(|mut report| {
            if let Some(prefix) = args.asset_prefix {
                report
                    .assets
                    .retain(|asset| asset.path.starts_with(&prefix));
            }
            report
        });
    inspected(report, |report| &report.diagnostics)
}

fn inspect_selected_scene(
    project: &Path,
    args: SceneArgs,
    control: &ToolControl<'_>,
) -> ToolOutput {
    if args.spatial_digest {
        return inspected(
            digest_interruptible(project, args.scene.as_deref(), &mut || control.stop()),
            |report| &report.diagnostics,
        );
    }
    match args.scene {
        Some(scene) => inspected(
            InspectionContext::open(project).and_then(|context| {
                inspect_scene_with_context(&context, &scene, &mut || control.stop())
            }),
            |report| &report.diagnostics,
        ),
        None => ToolOutput::invalid("Set scene to a scene path or UUID, or request spatial_digest"),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VerifyArgs {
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
    fn requires_trust(&self) -> bool {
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
    let budget_file = args
        .budget_file
        .map(|path| nara_core::vfs::join_native_path(project, path));
    let budget = BudgetOptions {
        limits: args.budget_limits,
        report_file: args.budget_report.map(|path| project.join(path)),
        config_file: None,
        trace_out: args.trace_out.map(|path| project.join(path)),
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
            replay_log: args.replay_log.map(|path| project.join(path)),
            helper: args.helper.map(|path| project.join(path)),
            budgets: args.budgets,
            budget_file,
            budget,
            ..VerifyOptions::default()
        },
        || control.stop(),
        log_build,
        log_output,
    );
    let mut output = ToolOutput::report(&report, &report.diagnostics);
    output.value["exit_code"] = json!(report.exit_code());
    output
}

fn refresh_schema(project: &Path, control: &ToolControl<'_>) -> ToolOutput {
    let package = match CargoPackage::read(project) {
        Ok(package) => package,
        Err(error) => return ToolOutput::failed(Diagnostic::from(&error)),
    };
    let features: Vec<_> = package
        .required_features(SCHEMA_BINARY)
        .iter()
        .map(String::as_str)
        .collect();
    let request = BuildRequest {
        features: &features,
        ..BuildRequest::new(project, package.name(), SCHEMA_BINARY)
    };
    match refresh_schema_interruptible(
        &request,
        ProjectTrust::Trusted,
        || control.stop(),
        log_build,
    ) {
        Ok(catalog) => ToolOutput::report(
            &json!({
                "cache_path": SCHEMA_CACHE_PATH,
                "components": catalog.components().len(),
            }),
            &[],
        ),
        Err(error) => ToolOutput::failed(Diagnostic::from(&error)),
    }
}

fn log_build(event: BuildEvent) {
    match event {
        BuildEvent::Output(line) => log_output(line),
        BuildEvent::Diagnostic { diagnostic, .. } => {
            let text = diagnostic
                .rendered
                .as_deref()
                .unwrap_or(&diagnostic.message);
            let _ = writeln!(io::stderr().lock(), "{}", text.trim_end());
        }
    }
}

fn log_output(line: OutputLine) {
    let _ = writeln!(io::stderr().lock(), "{}", line.text);
}

pub(super) struct ToolOutput {
    pub(super) ok: bool,
    pub(super) value: Value,
}

impl ToolOutput {
    pub(super) fn summary(&self, tool: Tool) -> String {
        let diagnostics = self.value["diagnostics"]
            .as_array()
            .map_or(&[][..], Vec::as_slice);
        let outcome = if self.ok { "completed" } else { "failed" };
        let mut summary = format!(
            "{} {outcome} with {} diagnostics.",
            tool.name(),
            diagnostics.len()
        );
        use std::fmt::Write as _;
        let value = &self.value;
        let count = |field: &str| value[field].as_array().map(Vec::len);
        match tool {
            Tool::InspectAsset | Tool::InspectScene => {
                if let Some(id) = value["asset_id"].as_str() {
                    let kind = value["source_kind"]
                        .as_str()
                        .or_else(|| value["importer"].as_str());
                    let _ = write!(summary, " Asset {id}");
                    if let Some(kind) = kind {
                        let _ = write!(summary, " ({}).", shorten(kind));
                    } else {
                        summary.push('.');
                    }
                }
                if let Some(entities) = count("entities") {
                    let _ = write!(summary, " {entities} entities.");
                }
            }
            Tool::SchemaList => {
                if let Some(components) = count("components") {
                    let _ = write!(summary, " {components} component schemas.");
                }
            }
            Tool::InspectProject => {
                if let (Some(name), Some(assets)) = (value["name"].as_str(), count("assets")) {
                    let _ = write!(summary, " {} has {assets} indexed assets.", shorten(name));
                }
            }
            Tool::Cook => {
                if let (Some(assets), Some(bytes)) =
                    (value["assets"].as_u64(), value["bytes"].as_u64())
                {
                    let _ = write!(summary, " {assets} products, {bytes} bytes.");
                }
            }
            Tool::Verify => {
                if let Some(code) = value["exit_code"].as_i64() {
                    let _ = write!(summary, " Exit code {code}.");
                }
            }
            Tool::Shot => {
                if let Some(id) = value["scene_id"].as_str()
                    && let Some(views) = count("views")
                {
                    let _ = write!(summary, " Captured {views} views of scene {id}.");
                }
            }
            Tool::SubmitProposal | Tool::ProposalStatus => {
                if let Some(id) = value["proposal_id"].as_str() {
                    let _ = write!(summary, " Proposal {}.", shorten(id));
                }
            }
            _ => {}
        }
        let detail = diagnostics
            .iter()
            .find(|entry| entry["severity"] == "error")
            .or_else(|| diagnostics.first());
        if let Some(message) = detail.and_then(|entry| entry["message"].as_str()) {
            summary.push(' ');
            summary.push_str(&shorten(message));
        }
        summary
    }

    pub(super) fn infrastructure_failure(&self) -> bool {
        !self.ok
            && self.value["diagnostics"]
                .as_array()
                .is_some_and(|diagnostics| {
                    diagnostics.iter().any(|diagnostic| {
                        matches!(
                            diagnostic["code"].as_str(),
                            Some(
                                "nara.build.io"
                                    | "nara.editor_ipc.timeout"
                                    | "nara.mcp.cook_timeout"
                                    | "nara.mcp.timeout"
                                    | "nara.replay.probe_timeout"
                                    | "nara.replay.probe_failed"
                                    | "nara.shot.helper_failed"
                                    | "nara.shot.helper_missing"
                                    | "nara.shot.helper_timeout"
                                    | "nara.verify.budget_helper_io"
                                    | "nara.verify.budget_helper_timeout"
                            )
                        )
                    })
                })
    }

    pub(super) fn report(report: &impl Serialize, diagnostics: &[Diagnostic]) -> Self {
        let Ok(Value::Object(mut fields)) = serde_json::to_value(report) else {
            return Self::failed(Diagnostic::error(
                "nara.mcp.encode_report",
                "mcp",
                "Could not encode the workflow report",
            ));
        };
        let ok = diagnostics_ok(diagnostics);
        fields
            .entry("schema_version")
            .or_insert(json!(DIAGNOSTICS_SCHEMA_VERSION));
        fields.insert("ok".to_owned(), json!(ok));
        fields
            .entry("diagnostics")
            .or_insert_with(|| json!(diagnostics));
        Self {
            ok,
            value: Value::Object(fields),
        }
    }

    fn from_diagnostics(diagnostics: &[Diagnostic]) -> Self {
        Self::report(&json!({}), diagnostics)
    }

    pub(super) fn failed(diagnostic: Diagnostic) -> Self {
        Self::from_diagnostics(&[diagnostic])
    }

    fn invalid(message: impl Into<String>) -> Self {
        Self::failed(Diagnostic::error(
            "nara.mcp.invalid_arguments",
            "mcp",
            message,
        ))
    }

    pub(super) fn truncated(&self, total_bytes: usize, hint: &'static str) -> Value {
        let diagnostics = self.value["diagnostics"]
            .as_array()
            .map_or(&[][..], Vec::as_slice);
        let preview = diagnostics
            .iter()
            .filter(|diagnostic| diagnostic["severity"] == "error")
            .chain(
                diagnostics
                    .iter()
                    .filter(|diagnostic| diagnostic["severity"] != "error"),
            )
            .take(3)
            .map(diagnostic_preview)
            .collect::<Vec<_>>();
        let mut summary = json!({
            "schema_version": self.value["schema_version"], "ok": self.ok,
            "truncated": true, "total_bytes": total_bytes, "hint": hint,
            "diagnostics": preview, "diagnostic_count": diagnostics.len(),
        });
        for key in [
            "badges",
            "exit_code",
            "ipc_code",
            "receipt",
            "editor_boot_epoch",
            "editor_owner_nonce",
            "proposal_id",
            "state",
            "fence",
            "type",
        ] {
            if let Some(value) = self.value.get(key) {
                summary[key] = value.clone();
            }
        }
        summary
    }
}

fn diagnostic_preview(diagnostic: &Value) -> Value {
    let field = |key| shorten(diagnostic[key].as_str().unwrap_or_default());
    json!({
        "code": field("code"), "severity": diagnostic["severity"],
        "stage": field("stage"), "message": field("message"),
    })
}

fn shorten(text: &str) -> String {
    let mut chars = text.chars();
    let mut preview = chars.by_ref().take(160).collect::<String>();
    if chars.next().is_some() {
        preview.push('…');
    }
    preview
}
