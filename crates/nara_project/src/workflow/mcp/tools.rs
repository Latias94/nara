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
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

use super::{McpOptions, ToolControl, editor};
use crate::workflow::{
    AuthoringSession, CargoPackage, CheckOptions, SCHEMA_BINARY, SCHEMA_CACHE_PATH,
    catalog::{FindQuery, FindTopic, explain_code, query_catalog},
    diagnostics::{DIAGNOSTICS_SCHEMA_VERSION, Diagnostic, diagnostics_ok},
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
            Self::Capture => match take(&mut args, "mode").as_str() {
                Some("offline") => with_args(args, |args| delivery::shot(project, args, control)),
                Some("ui_preview") => {
                    with_args(args, |args| delivery::ui_preview(project, args, control))
                }
                Some("live") => ToolOutput::unsupported(
                    "Live capture has no provider. Use offline or ui_preview.",
                ),
                _ => ToolOutput::unsupported("Expected offline or ui_preview capture."),
            },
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

pub(super) fn take(args: &mut Value, key: &str) -> Value {
    args.as_object_mut()
        .and_then(|fields| fields.remove(key))
        .unwrap_or_default()
}

pub(super) fn with_args<T: DeserializeOwned>(
    args: Value,
    run: impl FnOnce(T) -> ToolOutput,
) -> ToolOutput {
    if !args.is_object() {
        return ToolOutput::invalid("Tool arguments must be a JSON object");
    }
    match serde_json::from_value(args) {
        Ok(args) => run(args),
        Err(error) => ToolOutput::invalid(error.to_string()),
    }
}

fn find(args: FindQuery) -> ToolOutput {
    if args.topic == Some(FindTopic::Explain)
        && let Some(code) = args.query.as_deref()
    {
        return match explain_code(code) {
            Some(entry) => ToolOutput::report(&entry, &[]),
            None => ToolOutput::error("nara.mcp.unknown_diagnostic", "Unknown diagnostic code"),
        };
    }
    ToolOutput::report(&query_catalog(&args), &[])
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InspectArgs {
    kind: InspectKind,
    target: Option<String>,
    scene: Option<String>,
    prefix: Option<String>,
    query: Option<Value>,
    #[serde(default)]
    spatial_digest: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum InspectKind {
    Project,
    Scene,
    Asset,
    Space,
    Schema,
    Probe,
    Plan,
    PrefabProvenance,
}

fn inspect(
    project: &Path,
    editor_dir: Option<&Path>,
    args: InspectArgs,
    control: &ToolControl<'_>,
) -> ToolOutput {
    let mut stop = || control.stop();
    let scene = args.scene.as_deref().or(args.target.as_deref());
    match args.kind {
        InspectKind::Project => inspected(
            InspectionContext::open_metadata_only(project)
                .and_then(|context| {
                    context.inventory(project, scene, InspectionMode::MetadataOnly, &mut stop)
                })
                .map(|mut report| {
                    if let Some(prefix) = args.prefix {
                        report
                            .assets
                            .retain(|asset| asset.path.starts_with(&prefix));
                    }
                    report
                }),
            |report| &report.diagnostics,
        ),
        InspectKind::Scene if args.spatial_digest => {
            inspected(digest_interruptible(project, scene, &mut stop), |report| {
                &report.diagnostics
            })
        }
        InspectKind::Scene => match scene {
            Some(scene) => inspected(
                InspectionContext::open_metadata_only(project)
                    .and_then(|context| inspect_scene_with_context(&context, scene, &mut stop)),
                |report| &report.diagnostics,
            ),
            None => ToolOutput::invalid("Specify a scene or request spatial_digest"),
        },
        InspectKind::Space => match args.query {
            Some(raw_query) => match serde_json::from_value::<SpatialQuerySpec>(raw_query) {
                Ok(query) => inspected(
                    query_interruptible(project, scene, &query, &mut stop),
                    |report| &report.diagnostics,
                ),
                Err(error) => ToolOutput::invalid(error.to_string()),
            },
            None => ToolOutput::invalid("Specify a spatial query"),
        },
        InspectKind::Schema => match AuthoringSession::open_metadata_only(project) {
            Err(error) => ToolOutput::failed(Diagnostic::from(&error)),
            Ok(_) => match args.target {
                Some(target) => inspected(inspect_schema_example(project, &target), |report| {
                    &report.diagnostics
                }),
                None => inspected(
                    inspect_schema_list(project, args.prefix.as_deref()),
                    |report| &report.diagnostics,
                ),
            },
        },
        InspectKind::Asset | InspectKind::Probe => match args.target.as_deref() {
            Some(target) if matches!(args.kind, InspectKind::Asset) => {
                inspect_asset(project, target, control)
            }
            Some(target) => probe_media(project, target, control),
            None => ToolOutput::invalid("Specify the asset target"),
        },
        InspectKind::Plan => plan(project, scene, control),
        InspectKind::PrefabProvenance => match args.query {
            Some(raw_query) => with_args(raw_query, |args| {
                editor::prefab_provenance(project, editor_dir, args)
            }),
            None => ToolOutput::invalid("Specify a prefab_provenance query object"),
        },
    }
}

fn inspect_asset(project: &Path, target: &str, control: &ToolControl<'_>) -> ToolOutput {
    let index = match Inspection::open_metadata_only(project) {
        Ok(index) => index,
        Err(error) => return ToolOutput::from_diagnostics(error.diagnostics()),
    };
    // Preserve paths containing a literal '#' when they match the catalogue exactly.
    let (target, selector) = match target.rsplit_once('#') {
        Some((path, name)) if index.resolve(target).is_err() => (path, Some(name)),
        _ => (target, None),
    };
    let asset = match index.resolve(target) {
        Ok(asset) => asset,
        Err(error)
            if error
                .diagnostics()
                .first()
                .is_some_and(|d| d.code == "nara.inspect.asset_not_found")
                && (probe::is_probable_media_path(target)
                    || matches!(classify_authoring_filename(target), Some(SuffixClassification::Importer { importer, .. }) if media_importer(importer))) =>
        {
            return probe_media(project, target, control);
        }
        Err(error) => return ToolOutput::from_diagnostics(error.diagnostics()),
    };
    let path = asset.path();
    let kind = asset.record().source_kind();
    if nara_cook::import_2d::HAS_SOURCE_IMPORTERS
        && matches!(
            asset.meta().importer(),
            ASEPRITE_IMPORTER | nara_asset::TILED_IMPORTER | nara_asset::LDTK_IMPORTER
        )
    {
        return inspect_2d(&index, asset, selector)
            .unwrap_or_else(|error| ToolOutput::error("nara.inspect.product", error));
    }
    if selector.is_some() {
        return ToolOutput::invalid("Named products are unavailable for this importer");
    }
    if media_importer(asset.meta().importer()) {
        let mut result = probe_media(project, path, control);
        result.value["asset_id"] = json!(asset.id());
        result.value["importer"] = json!(asset.meta().importer());
        result
    } else if matches!(
        asset.meta().importer(),
        nara_asset::HEIGHTFIELD_IMPORTER
            | nara_asset::SHADER_GRAPH_IMPORTER
            | nara_asset::VFX_GRAPH_IMPORTER
    ) {
        inspected(
            inspect_asset_with_index(&index, target, &mut || control.stop()),
            |report| &report.diagnostics,
        )
    } else {
        ToolOutput::report(
            &json!({
                "asset_id": asset.id(), "path": path, "sidecar_path": asset.record().path().meta_path(),
                "importer": asset.meta().importer(), "source_kind": kind,
                "byte_size": index.scan_report().byte_size(asset.record().path()),
                "settings_ron": asset.meta().settings_ron(),
            }),
            &index.path_diagnostics(asset.record().path()),
        )
    }
}

fn inspect_2d(
    index: &Inspection,
    asset: nara_cook::source::IndexedAsset<'_>,
    selector: Option<&str>,
) -> Result<ToolOutput, String> {
    use nara_asset::{AssetPathScope, AssetProductRef, ImportContext, ResolveProduct};
    let source = index.source();
    let ctx = ImportContext::new(asset.meta(), "host")
        .with_project_source(&source, AssetPathScope::under(index.asset_root().clone()));
    let limit = if asset.meta().importer() == ASEPRITE_IMPORTER {
        nara_asset::MAX_SPRITE_ANIMATION_SOURCE_BYTES
    } else {
        nara_cook::import_2d::MAX_SOURCE_BYTES
    };
    let bytes = asset
        .read(&source, limit as u64)
        .map_err(|e| e.to_string())?;
    let products = nara_cook::import_2d::preview_products(
        &bytes,
        &ctx,
        nara_cook::import_2d::PreviewSelection::All,
    )
    .map_err(|e| e.to_string())?;
    let (key, expected) = match selector {
        None | Some("primary") => (
            AssetProductRef::primary(asset.id()),
            nara_asset::authoring_importer_primary_kind(asset.meta().importer())
                .ok_or("unknown primary kind")?,
        ),
        Some(name) => {
            let key = AssetProductRef::named(asset.id(), name).ok_or("empty product name")?;
            let expected = products
                .named_kind(name)
                .ok_or_else(|| format!("unknown product '{name}'"))?;
            (key, expected)
        }
    };
    let product = products
        .bundle
        .resolve_product(key, expected)
        .map_err(|e| e.to_string())?;
    let describe = |p: &nara_asset::ImportedProduct| {
        json!({
            "name":products.names.get(&p.reference).map_or("primary",String::as_str),
            "reference":p.reference,"kind":format!("{:?}",p.kind),"byte_size":p.bytes.len(),"dependencies":p.dependencies
        })
    };
    Ok(ToolOutput::report(
        &json!({
            "asset_id":asset.id(),"path":asset.path(),"importer":asset.meta().importer(),
            "sidecar_path":asset.record().path().meta_path(),"source_kind":asset.record().source_kind(),
            "settings_ron":asset.meta().settings_ron(),"byte_size":bytes.len(),"product":describe(product),
            "products":products.bundle.products().map(describe).collect::<Vec<_>>()
        }),
        &index.path_diagnostics(asset.record().path()),
    ))
}

fn media_importer(importer: &str) -> bool {
    matches!(
        importer,
        IMAGE_IMPORTER
            | HDR_IMAGE_IMPORTER
            | AUDIO_IMPORTER
            | MODEL_IMPORTER
            | ASEPRITE_IMPORTER
            | SPRITE_ANIMATION_IMPORTER
            | PROPERTY_ANIMATION_IMPORTER
            | ANIMATION_GRAPH_IMPORTER
            | TIMELINE_IMPORTER
    )
}

fn probe_media(project: &Path, path: &str, control: &ToolControl<'_>) -> ToolOutput {
    inspect_media(project, path, control, false)
}

fn inspect_media(project: &Path, path: &str, control: &ToolControl<'_>, plan: bool) -> ToolOutput {
    let Ok(root) = nara_core::fs::CanonicalPath::resolve_existing(project) else {
        return ToolOutput::invalid("Project root is unavailable");
    };
    let assets_dir = crate::workflow::read_manifest_config(project)
        .ok()
        .map(|manifest| manifest.paths.assets);
    let target = probe::resolve_probe_target(root.as_path(), path, assets_dir.as_deref());
    let resolved_target = nara_core::fs::CanonicalPath::resolve_existing(&target)
        .map(nara_core::fs::CanonicalPath::into_path_buf)
        .unwrap_or(target);
    let request = ProbeRequest {
        protocol_version: probe::PROBE_PROTOCOL_VERSION,
        path: resolved_target.to_string_lossy().into_owned(),
        project_root: Some(root.as_path().to_string_lossy().into_owned()),
        limits: probe::ProbeLimits::DEFAULT,
    };
    inspect_with_worker(
        probe::resolve_probe_worker_executable(None).as_deref(),
        &request,
        control,
        plan,
    )
}

pub(super) fn inspect_with_worker(
    worker: Option<&Path>,
    request: &ProbeRequest,
    control: &ToolControl<'_>,
    plan: bool,
) -> ToolOutput {
    let Some(executable) = worker else {
        return ToolOutput::error(
            "nara.probe.worker_unavailable",
            "Install the nara CLI alongside the host or set NARA_PROBE_BIN to run isolated media inspection.",
        );
    };
    let report = probe::run_isolated_probe(
        executable,
        &[probe::PROBE_WORKER_SUBCOMMAND.into()],
        request,
        || control.stop(),
    );
    let mut value = json!(report);
    if plan {
        value["plan"] = probe::build_asset_plan(&report, None);
    }
    let ok = report.status == ProbeStatus::Ok;
    value["ok"] = json!(ok);
    ToolOutput {
        ok,
        value,
        execution: None,
    }
}

fn plan(project: &Path, target: Option<&str>, control: &ToolControl<'_>) -> ToolOutput {
    if let Some(target) = target
        && (probe::is_probable_media_path(target)
            || matches!(classify_authoring_filename(target), Some(SuffixClassification::Importer { importer, .. }) if media_importer(importer)))
    {
        return inspect_media(project, target, control, true);
    }
    let report = InspectionContext::open_metadata_only(project).and_then(|context| {
        Ok(context
            .delivery_dependencies(target, InspectionMode::MetadataOnly, &mut || control.stop())?)
    });
    match report {
        Ok(report) => ToolOutput::report(
            &json!({"delivery_scenes": report.scenes}),
            &report.diagnostics,
        ),
        Err(error) => ToolOutput::from_diagnostics(error.diagnostics()),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AssetArgs {
    op: AssetOp,
    path: Option<String>,
    scene: Option<String>,
    #[serde(default)]
    options: serde_json::Map<String, Value>,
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

fn workflow_output(result: crate::workflow::operation::Outcome) -> ToolOutput {
    match result {
        Ok(r) => {
            let mut result = ToolOutput::report(&r.data, &r.diagnostics);
            if r.failure.is_some() {
                result.ok = false;
                result.value["ok"] = false.into();
            }
            if let Some(execution) = r.execution {
                result = result.executed(execution);
            }
            result
        }
        Err(e) => ToolOutput::error("nara.asset.failed", e.to_string()),
    }
}
fn asset(
    project: &Path,
    editor_dir: Option<&Path>,
    args: AssetArgs,
    control: &ToolControl<'_>,
) -> ToolOutput {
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
                        options.output = options.output.map(|p| project.join(p));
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
        AssetOp::Cook => delivery::cook(project, control),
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckpointArgs {
    op: String,
    mode: Option<String>,
    log: Option<PathBuf>,
    wasm: Option<PathBuf>,
}

fn checkpoint(project: &Path, args: CheckpointArgs, control: &ToolControl<'_>) -> ToolOutput {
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
                &project.join(log),
                &ReplayRunOptions {
                    wasm: args.wasm.map(|path| project.join(path)),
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

fn verify_dispatch(
    project: &Path,
    mut args: Value,
    trusted: bool,
    control: &ToolControl<'_>,
) -> ToolOutput {
    match args["suite"].as_str() {
        Some("check") => {
            let fix = take(&mut args, "fix_sidecars");
            if !fix.is_null() && !fix.is_boolean() {
                return ToolOutput::invalid("fix_sidecars must be a boolean");
            }
            if fix == true {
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
            let (Some(expected), Some(actual)) =
                (args["replay_log"].as_str(), args["actual_log"].as_str())
            else {
                return ToolOutput::invalid("Specify replay_log and actual_log");
            };
            let result = replay::compare_logs(
                &project.join(expected),
                &project.join(actual),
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
        |event| build_event(control, event),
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

pub(super) struct ToolOutput {
    pub(super) execution: Option<Box<Execution>>,
    pub(super) ok: bool,
    pub(super) value: Value,
}

impl ToolOutput {
    pub(super) fn executed(mut self, execution: Execution) -> Self {
        execution.attach(&mut self.value, !self.ok, None);
        self.execution = Some(Box::new(execution));
        self
    }
    pub(super) fn summary(&self, tool: Tool) -> String {
        let state = if self.ok { "completed" } else { "failed" };
        format!("{} {state}.", tool.name())
    }

    pub(super) fn error(code: &str, message: impl Into<String>) -> Self {
        Self::failed(Diagnostic::error(code, "mcp", message))
    }

    pub(super) fn unsupported(message: &str) -> Self {
        Self::error("unsupported", message)
    }

    pub(super) fn preview(&self) -> Vec<Value> {
        self.value["diagnostics"].as_array().into_iter().flatten().take(1).map(|entry| {
            let text = |key| entry[key].as_str().unwrap_or_default().chars().take(80).collect::<String>();
            json!({"code": text("code"), "severity": text("severity"), "message": text("message")})
        }).collect()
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
                                    | "nara.shot.gpu_failed"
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
            execution: None,
        }
    }

    fn from_diagnostics(diagnostics: &[Diagnostic]) -> Self {
        Self::report(&json!({}), diagnostics)
    }

    pub(super) fn failed(diagnostic: Diagnostic) -> Self {
        Self::from_diagnostics(&[diagnostic])
    }

    pub(super) fn invalid(message: impl Into<String>) -> Self {
        Self::failed(Diagnostic::error(
            "nara.mcp.invalid_arguments",
            "mcp",
            message,
        ))
    }
}
