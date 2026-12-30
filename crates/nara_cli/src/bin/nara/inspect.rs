use super::*;
use nara_cook::{
    project::AuthoringSession,
    source::{self, IndexedAsset, InspectionMode},
};

pub(super) fn schema(project: &Path, refresh: bool, g: &Global) -> Outcome {
    let mut diagnostics = vec![];
    let catalog = if refresh {
        let package = CargoPackage::read(project)?;
        let features: Vec<_> = package
            .required_features(SCHEMA_BINARY)
            .iter()
            .map(String::as_str)
            .collect();
        let request = BuildRequest {
            features: &features,
            ..BuildRequest::new(project, package.name(), SCHEMA_BINARY)
        };
        let interrupted = watch_interrupt()?;
        let console = WorkflowConsole::start(g)?;
        let result = refresh_schema_interruptible(
            &request,
            ProjectTrust::Trusted,
            || interrupted.load(Ordering::Relaxed),
            |event| {
                if let BuildEvent::Diagnostic { diagnostic, .. } = &event {
                    collect_build_diagnostics(diagnostic, &mut diagnostics);
                }
                console.build(event)
            },
        );
        console.finish(&interrupted, g);
        match result {
            Ok(c) => c,
            Err(e) => {
                diagnostics.push(Diagnostic::from(&e));
                return Ok(Report::new(json!({})).with(diagnostics));
            }
        }
    } else {
        read_schema_cache(project)?.ok_or_else(||format!("no Schema cache at {SCHEMA_CACHE_PATH}. Create it with nara asset schema-refresh --trusted"))?
    };
    let raw = catalog.to_json_string()?;
    Ok(
        Report::new(json!({"catalog":serde_json::from_str::<Value>(&raw)?}))
            .with(diagnostics)
            .text(raw)
            .executed(Execution::known(refresh)),
    )
}

fn metadata(project: &Path) -> Outcome {
    let session = AuthoringSession::open_metadata_only(project)?;
    let index = session.inspect()?;
    let m = session.manifest();
    let package = CargoPackage::read(project)?;
    let mut diagnostics = index.diagnostics();
    let cache = source::cached_schema(project, &mut diagnostics);
    let catalog = source::inspection_catalog_with_cache(cache.as_ref());
    let closure = index.inspect_dependencies(
        m.delivery.as_ref(),
        &[],
        catalog.as_deref().ok(),
        InspectionMode::MetadataOnly,
        &mut || false,
    )?;
    source::DeliveryDependencyReport::retain_inventory_diagnostics(
        &closure.scenes,
        &mut diagnostics,
    );
    diagnostics.extend(closure.diagnostics);
    let assets: Vec<_> = index
        .scan_report()
        .database
        .records()
        .filter_map(IndexedAsset::new)
        .map(|a| {
            json!({
                "asset_id": a.id(), "path": a.path(), "importer": a.meta().importer(),
                "source_kind": a.record().source_kind().to_string(),
                "byte_size": index.scan_report().byte_size(a.record().path())
            })
        })
        .collect();
    let summary = format!(
        "{} {} ({}). {} assets under {}.\n{}",
        m.project.name,
        m.project.version,
        package.default_binary(),
        assets.len(),
        m.paths.assets,
        scene_text(&closure.scenes)?
    );
    Ok(Report::new(json!({
        "name": m.project.name, "version": m.project.version,
        "cargo_package": package.name(), "default_binary": package.default_binary(),
        "assets_root": m.paths.assets, "assets": assets, "editor": m.editor,
        "delivery": m.delivery, "delivery_scenes": closure.scenes,
        "plugin_ids": m.plugins.keys().collect::<Vec<_>>(),
        "external_importers_skipped": m.plugins.contains_key("external_importers"),
        "schema_cache": {
            "available": cache.is_some(), "path": SCHEMA_CACHE_PATH,
            "component_count": cache.as_ref().map_or(0, |c| c.components().len())
        }
    }))
    .with(diagnostics)
    .text(summary))
}

fn asset(project: &Path, name: &str) -> Outcome {
    let index = source::Inspection::open_metadata_only(project)?;
    let a = index.resolve(name)?;
    if matches!(a.meta().importer(), "nara.shader-graph" | "nara.vfx-graph") {
        return Report::from_output(&nara_project::workflow::inspect::inspect_asset_with_index(
            &index,
            name,
            &mut || false,
        )?);
    }
    let probe = asset::probe_asset(project, a.path(), None, false, None)?;
    let mut r = if a.meta().importer() == "nara.heightfield" && probe.failure.is_none() {
        Report::from_output(&nara_project::workflow::inspect::inspect_asset_with_index(
            &index,
            name,
            &mut || false,
        )?)?
    } else {
        Report::new(
            json!({"path":a.path(),"asset_id":a.id(),"sidecar_path":a.record().path().meta_path(),"importer":a.meta().importer(),"source_kind":a.record().source_kind().to_string(),"byte_size":index.scan_report().byte_size(a.record().path())}),
        )
    };
    r.data["probe"] = probe.data;
    r.failure = probe.failure;
    r.diagnostics.extend(probe.diagnostics);
    Ok(r)
}
pub(super) fn show(project: &Path, target: InspectTarget, trusted: bool) -> Outcome {
    match target {
        InspectTarget::Project if !trusted => metadata(project),
        InspectTarget::Project => Report::from_output(&inspect_project(project)?),
        InspectTarget::Prefab(scene, entity) => {
            let selector = match scene {
                Some(name) => name,
                None => nara_cook::project::read_manifest_config(project)?
                    .delivery
                    .and_then(|d| d.entry_scene().cloned())
                    .ok_or("specify --scene when there is no delivery entry")?
                    .to_string(),
            };
            let scene = inspect_scene(project, &selector)?;
            mcp::prefab_provenance(project, scene.document_id, entity).map(Into::into)
        }
        InspectTarget::Scene(name) => {
            let r = inspect_scene(project, &name)?;
            let msg = format!(
                "{} ({}). {} authored entities, {} declared assets.\n{}",
                r.path,
                r.document_id,
                r.entities.len(),
                r.declared_assets.len(),
                scene_text(r.delivery_scene.as_slice())?
            );
            Ok(Report::from_output(&r)?.text(msg))
        }
        InspectTarget::Asset(name) if !trusted => asset(project, &name),
        InspectTarget::Asset(name) => Report::from_output(&inspect_asset(project, &name)?),
        InspectTarget::SchemaExample(name) => {
            let r = inspect_schema_example(project, &name)?;
            Ok(Report::from_output(&r)?.text(r.example_ron.unwrap_or_default()))
        }
        InspectTarget::SpatialDigest(scene) => {
            Report::from_output(&inspect_spatial_digest(project, scene.as_deref())?)
        }
        InspectTarget::SpatialQuery { scene, spec } => Report::from_output(&inspect_spatial_query(
            project,
            scene.as_deref(),
            &load_spatial_query_spec(project, &spec)?,
        )?),
        #[cfg(feature = "delivery")]
        InspectTarget::ExportProfile(options) => Report::from_output(&resolve_export_profile(
            project,
            options.preset.as_deref(),
            options.target,
        )?),
    }
}
