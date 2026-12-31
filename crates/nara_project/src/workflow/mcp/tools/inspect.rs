use super::*;

pub(super) fn find(args: FindQuery) -> ToolOutput {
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
pub(super) struct InspectArgs {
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

pub(super) fn inspect(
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

pub(super) fn probe_media(project: &Path, path: &str, control: &ToolControl<'_>) -> ToolOutput {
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

pub(in crate::workflow::mcp) fn inspect_with_worker(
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
    ToolOutput::structured(value, ok)
}

pub(super) fn plan(project: &Path, target: Option<&str>, control: &ToolControl<'_>) -> ToolOutput {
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
