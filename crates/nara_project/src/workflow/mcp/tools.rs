mod inspect;
mod verify;
use super::arguments::project_path;
pub(super) use super::arguments::{take, with_args};
pub(super) use super::output::ToolOutput;
use super::output::workflow_output;
#[cfg(test)]
pub(super) use inspect::inspect_with_worker;
use inspect::{find, inspect, plan, probe_media};
use verify::{VerifyArgs, checkpoint, verify_dispatch};
#[cfg(feature = "delivery")]
mod assets;
#[cfg(feature = "delivery")]
mod delivery;
mod schema;

use crate::workflow::operation::Execution;
use std::{
    io::{self, Write as _},
    path::{Path, PathBuf},
};

use nara_asset::{
    ANIMATION_GRAPH_IMPORTER, ASEPRITE_IMPORTER, AUDIO_IMPORTER, HDR_IMAGE_IMPORTER,
    IMAGE_IMPORTER, MODEL_IMPORTER, PROPERTY_ANIMATION_IMPORTER, SPRITE_ANIMATION_IMPORTER,
    SuffixClassification, TIMELINE_IMPORTER, classify_authoring_filename,
};
use nara_cook::{
    cargo::{BuildEvent, BuildRequest},
    process::{OutputLine, ProjectTrust},
    source::{Inspection, InspectionMode},
};
use nara_manifest::BudgetLimits;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{McpOptions, ToolControl, editor};
use crate::workflow::{
    AuthoringSession, CargoPackage, CheckOptions, SCHEMA_BINARY, SCHEMA_CACHE_PATH,
    catalog::{FindQuery, FindTopic, explain_code, query_catalog},
    diagnostics::Diagnostic,
    inspect::{
        InspectError, InspectionContext, SpatialQuerySpec, digest_interruptible,
        inspect_asset_with_index, inspect_scene_with_context, inspect_schema_example,
        inspect_schema_list, query_interruptible,
    },
    probe::{self, ProbeRequest, ProbeStatus},
    refresh_schema_interruptible,
    replay::{self, ReplayRunOptions},
    verify::{BudgetOptions, PerfBudgets, VerifyOptions, VerifySuite, verify_project},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Tool {
    Find,
    Inspect,
    Session,
    Observe,
    Run,
    Patch,
    Sync,
    Capture,
    Events,
    Read,
    Edit,
    Asset,
    Verify,
    Checkpoint,
}

impl Tool {
    pub(super) const ALL: [Self; 14] = [
        Self::Find,
        Self::Inspect,
        Self::Session,
        Self::Observe,
        Self::Run,
        Self::Patch,
        Self::Sync,
        Self::Capture,
        Self::Events,
        Self::Read,
        Self::Edit,
        Self::Asset,
        Self::Verify,
        Self::Checkpoint,
    ];

    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::Find => "nara_find",
            Self::Inspect => "nara_inspect",
            Self::Session => "nara_session",
            Self::Observe => "nara_observe",
            Self::Run => "nara_run",
            Self::Patch => "nara_patch",
            Self::Sync => "nara_sync",
            Self::Capture => "nara_capture",
            Self::Events => "nara_events",
            Self::Read => "nara_read",
            Self::Edit => "nara_edit",
            Self::Asset => "nara_asset",
            Self::Verify => "nara_verify",
            Self::Checkpoint => "nara_checkpoint",
        }
    }

    pub(super) fn definition(self, options: &McpOptions) -> Value {
        schema::definition(self, options)
    }

    pub(super) fn access_denial(self, options: &McpOptions, args: &Value) -> Option<ToolOutput> {
        let op = args["op"].as_str();
        let editor = match self {
            Self::Edit => true,
            Self::Read => args.get("proposal_id").is_some(),
            Self::Patch => args.get("proposal").is_some(),
            Self::Inspect => args["kind"] == "prefab_provenance",
            Self::Observe => {
                options.editor_ipc
                    || args.as_object().is_some_and(|fields| {
                        fields.keys().any(|key| key.starts_with("expected_editor_"))
                    })
            }
            _ => false,
        };
        let trusted = editor
            || match self {
                Self::Run => {
                    use nara_dev_protocol::session_rpc::{
                        DevelopmentActionClass, classify_dev_action,
                    };
                    let fault = |call: &Value| {
                        call["action_id"].as_str().is_some_and(|id| {
                            classify_dev_action(id) == DevelopmentActionClass::LifecycleFault
                        })
                    };
                    fault(args)
                        || fault(&args["action"])
                        || args["actions"]
                            .as_array()
                            .is_some_and(|calls| calls.iter().any(fault))
                }
                Self::Capture | Self::Checkpoint | Self::Patch => true,
                Self::Session => matches!(
                    op,
                    Some("start" | "pause" | "resume" | "restart" | "rebuild")
                ),
                Self::Asset => matches!(
                    op,
                    Some(
                        "apply"
                            | "sprite_slice"
                            | "aseprite_slices"
                            | "sprite_atlas"
                            | "shader_check"
                            | "cook"
                            | "bake_lighting"
                            | "schema_refresh"
                    )
                ),
                Self::Verify => {
                    args["fix_sidecars"] == true
                        || args["suite"] == "replay_compare"
                        || serde_json::from_value::<VerifyArgs>(args.clone())
                            .is_ok_and(|args| args.requires_trust())
                }
                _ => false,
            };
        if trusted && !options.trusted {
            Some(self.trust_denial())
        } else if editor && !options.editor_ipc {
            Some(ToolOutput::error(
                "nara.mcp.editor_ipc_disabled",
                "Editor controls require --trusted --editor-ipc.",
            ))
        } else {
            None
        }
    }

    fn trust_denial(self) -> ToolOutput {
        ToolOutput::error(
            "nara.mcp.trust_required",
            format!("{} requires --trusted for this operation.", self.name()),
        )
    }

    pub(super) fn execute(
        self,
        project: &Path,
        options: &McpOptions,
        editor_dir: Option<&Path>,
        mut args: Value,
        control: &ToolControl<'_>,
    ) -> ToolOutput {
        if let Some(interrupted) = control.stop_before_tool(self) {
            return interrupted;
        }
        let result = match self {
            Self::Find => with_args(args, find),
            Self::Inspect => with_args(args, |args| inspect(project, editor_dir, args, control)),
            Self::Asset => with_args(args, |args: AssetArgs| {
                let mutation = matches!(
                    args.op,
                    AssetOp::Apply
                        | AssetOp::SpriteSlice
                        | AssetOp::SpriteAtlas
                        | AssetOp::BakeLighting
                        | AssetOp::Cook
                        | AssetOp::SchemaRefresh
                );
                let output = asset(project, editor_dir, args, control);
                if mutation && output.execution.is_none() {
                    output.executed(Execution::known(false))
                } else {
                    output
                }
            }),
            Self::Verify => verify_dispatch(project, args, options.trusted, control),
            Self::Checkpoint => with_args(args, |args| checkpoint(project, args, control)),
            #[cfg(feature = "delivery")]
            // Both capture modes validate their protocol timeout before finishing
            // the call. Do not finish it again against the default tool deadline.
            Self::Capture => {
                return match take(&mut args, "mode").as_str() {
                    Some("offline") => {
                        with_args(args, |args| delivery::shot(project, args, control))
                    }
                    Some("ui_preview") => {
                        with_args(args, |args| delivery::ui_preview(project, args, control))
                    }
                    Some("live") => ToolOutput::unsupported(
                        "Live capture has no provider. Use offline or ui_preview.",
                    ),
                    _ => ToolOutput::unsupported("Expected offline or ui_preview capture."),
                };
            }
            #[cfg(not(feature = "delivery"))]
            Self::Capture => ToolOutput::unsupported("Capture requires the delivery feature."),
            Self::Observe => {
                let view = take(&mut args, "view");
                let mode = match view.as_str() {
                    Some("status") => "status",
                    Some("ai") => {
                        return ToolOutput::unsupported(
                            "AI observation requires a managed session.",
                        );
                    }
                    Some(
                        "snapshot" | "entities" | "components" | "camera" | "ui" | "audio"
                        | "animation" | "physics" | "materials" | "pick" | "perf" | "why",
                    ) => "snapshot",
                    None if view.is_null() => "snapshot",
                    _ => return ToolOutput::invalid("Unknown observation view"),
                };
                args["mode"] = json!(mode);
                with_args(args, |args| {
                    editor::live(project, editor_dir, args, view.as_str())
                })
            }
            Self::Read => with_args(args, |args| editor::status(project, editor_dir, args)),
            Self::Patch | Self::Edit => {
                let op = take(&mut args, "op");
                if op == "status" && args.get("proposal_id").is_some() {
                    with_args(args, |args| editor::status(project, editor_dir, args))
                } else if op == "submit_proposal"
                    || (self == Self::Patch && args.get("proposal").is_some())
                {
                    with_args(args, |args| editor::submit(project, editor_dir, args))
                } else {
                    ToolOutput::unsupported("This authoring operation has no host provider.")
                }
            }
            _ => ToolOutput::unsupported("This operation requires the session control plane."),
        };
        control.finish(self, result)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AssetArgs {
    #[serde(default, deserialize_with = "preset_argument")]
    preset: Option<String>,
    op: AssetOp,
    path: Option<String>,
    scene: Option<String>,
    #[serde(default)]
    options: serde_json::Map<String, Value>,
}

fn preset_argument<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    String::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum AssetOp {
    Probe,
    Plan,
    Apply,
    SpriteSlice,
    AsepriteSlices,
    SpriteAtlas,
    ShaderCheck,
    Cook,
    BakeLighting,
    SchemaRefresh,
}

fn asset(
    project: &Path,
    editor_dir: Option<&Path>,
    args: AssetArgs,
    control: &ToolControl<'_>,
) -> ToolOutput {
    if args.preset.is_some() && !matches!(args.op, AssetOp::Cook) {
        return ToolOutput::invalid("Only cook accepts preset");
    }
    if !args.options.is_empty()
        && !matches!(
            args.op,
            AssetOp::BakeLighting | AssetOp::SpriteAtlas | AssetOp::SpriteSlice | AssetOp::Apply
        )
    {
        return ToolOutput::invalid("This asset operation does not accept options");
    }
    match args.op {
        AssetOp::Probe => match args.path {
            Some(path) => probe_media(project, &path, control),
            None => ToolOutput::invalid("Specify the asset path"),
        },
        AssetOp::Plan => plan(
            project,
            args.scene.as_deref().or(args.path.as_deref()),
            control,
        ),
        AssetOp::SchemaRefresh => refresh_schema(project, control),
        #[cfg(feature = "delivery")]
        AssetOp::AsepriteSlices | AssetOp::ShaderCheck => {
            let Some(path) = args.path else {
                return ToolOutput::invalid("Specify the asset path");
            };
            if matches!(args.op, AssetOp::AsepriteSlices) {
                assets::aseprite_slices(project, &path)
            } else {
                workflow_output(Ok(crate::workflow::asset::shader_check(
                    project,
                    &path,
                    || control.stop(),
                )))
            }
        }
        AssetOp::Apply | AssetOp::SpriteSlice => {
            use crate::workflow::asset;
            let Some(path) = args.path else {
                return ToolOutput::invalid("Specify the asset path");
            };
            let mut fields = args.options;
            if fields.contains_key("paths") || fields.contains_key("editor_ipc") {
                return ToolOutput::invalid("Use path and the server's editor IPC grant");
            }
            fields.insert("paths".into(), json!([path]));
            if matches!(args.op, AssetOp::Apply) {
                with_args(
                    Value::Object(fields),
                    |mut options: asset::TransactionOptions| {
                        options.editor_ipc = editor_dir.map(Path::to_owned);
                        if options
                            .target_height
                            .is_some_and(|h| !h.is_finite() || h <= 0.)
                        {
                            return ToolOutput::invalid("Expected positive target_height");
                        }
                        workflow_output(asset::transaction_controlled(
                            project,
                            "apply",
                            options,
                            &|| control.stop(),
                        ))
                    },
                )
            } else {
                if let Some(out) = fields.remove("out") {
                    fields.insert("output".into(), out);
                }
                with_args(
                    Value::Object(fields),
                    |mut options: asset::SpriteOptions| {
                        options.output = options.output.map(|p| project_path(project, p));
                        workflow_output(asset::sprite_controlled(
                            project,
                            "sprite-slice",
                            options,
                            &|| control.stop(),
                        ))
                    },
                )
            }
        }
        #[cfg(feature = "delivery")]
        AssetOp::SpriteAtlas => with_args(Value::Object(args.options), |options| {
            assets::sprite_atlas(project, options, control)
        }),
        #[cfg(feature = "delivery")]
        AssetOp::Cook => {
            if args.path.is_some()
                || args.scene.is_some()
                || args.preset.as_ref().is_some_and(|s| s.trim().is_empty())
            {
                return ToolOutput::invalid("Cook accepts only an optional nonempty preset");
            }
            delivery::cook_with_options(
                project,
                nara_cook::delivery::CookOptions {
                    preset: args.preset,
                    ..Default::default()
                }
                .with_env_shared_ddc(),
                control,
            )
        }
        #[cfg(feature = "delivery")]
        AssetOp::BakeLighting => {
            let mut options = args.options;
            if let Some(scene) = args.scene {
                options.insert("scene".into(), json!(scene));
            }
            with_args(Value::Object(options), |args| {
                delivery::bake_lighting(project, args, control)
            })
        }
        #[cfg(not(feature = "delivery"))]
        AssetOp::Cook
        | AssetOp::BakeLighting
        | AssetOp::AsepriteSlices
        | AssetOp::SpriteAtlas
        | AssetOp::ShaderCheck => {
            ToolOutput::unsupported("This operation requires the delivery feature.")
        }
    }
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
        |event| build_event(control, event),
    ) {
        Ok(catalog) => ToolOutput::report(
            &json!({
                "cache_path": SCHEMA_CACHE_PATH,
                "components": catalog.components().len(),
            }),
            &[],
        )
        .executed(Execution::known(true)),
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

pub(super) fn build_event(control: &ToolControl<'_>, event: BuildEvent) {
    use super::{EventChannel, EventLevel};
    match &event {
        BuildEvent::Output(line) => {
            control.event(EventChannel::BuildStage, EventLevel::Debug, &line.text)
        }
        BuildEvent::Diagnostic { diagnostic, .. } => {
            let level = match diagnostic.level.as_str() {
                "error" => EventLevel::Error,
                "warning" => EventLevel::Warning,
                _ => EventLevel::Info,
            };
            control.event(EventChannel::Compiler, level, &diagnostic.message);
        }
    }
    log_build(event);
}

fn log_output(line: OutputLine) {
    let _ = writeln!(io::stderr().lock(), "{}", line.text);
}
