//! Headless diffuse lighting bake for authored scenes.

use std::{
    fs,
    path::{Path, PathBuf},
    time::Instant,
};

use nara_asset::{
    AssetProductRef, BAKED_SCENE_IMPORTER, SCENE_IMPORTER, cooked::MAX_NPAK_ENTRY_BYTES,
};
use nara_core::{AssetId, EntityUuid, vfs::write_atomic};
use nara_reflect::ComponentSchemaCatalog;
use nara_render_data::{IrradianceProbe3d, LightmapAtlas3d};
use nara_scene::{
    authoring::{SceneEntity, prefab::expand_prefabs},
    cook::cook_flattened_scene,
};
use serde::Serialize;

use super::{
    Diagnostic, IndexedAsset, InspectError, Inspection, diagnostics_ok, read_project_manifest,
    scene,
};
use crate::workflow::diagnostics::DIAGNOSTICS_SCHEMA_VERSION;

mod atlas;
mod input;
mod trace;

#[derive(Clone, Debug)]
pub struct BakeLightingOptions {
    pub scene: Option<String>,
    pub samples: u32,
    pub bounces: u32,
    pub atlas_size: u32,
    pub output_dir: Option<PathBuf>,
    pub dry_run: bool,
}

impl Default for BakeLightingOptions {
    fn default() -> Self {
        Self {
            scene: None,
            samples: 32,
            bounces: 1,
            atlas_size: 256,
            output_dir: None,
            dry_run: false,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct BakeLightingReport {
    pub schema_version: u32,
    pub ok: bool,
    pub interrupted: bool,
    pub dry_run: bool,
    pub samples: u32,
    pub bounces: u32,
    pub atlas_size: u32,
    pub elapsed_ms: u128,
    pub probe_count: usize,
    pub atlas_texel_coverage: usize,
    pub scenes: Vec<BakedLightingScene>,
    pub diagnostics: Vec<Diagnostic>,
}

#[derive(Debug, Serialize)]
pub struct BakedLightingScene {
    pub scene: String,
    pub asset_id: AssetId,
    pub baked_asset_id: AssetId,
    pub probe_count: usize,
    pub atlas_texel_coverage: usize,
    pub atlas_pages: usize,
    pub output: PathBuf,
    pub meta: PathBuf,
    pub content_hash: Option<String>,
}

#[derive(Debug, thiserror::Error)]
enum BakeError {
    #[error("lighting bake interrupted")]
    Interrupted,
    #[error("{0}")]
    Invalid(String),
    #[error(transparent)]
    Inspect(#[from] InspectError),
    #[error(transparent)]
    Component(#[from] nara_scene::authoring::SceneComponentError),
}

fn invalid(error: impl std::fmt::Display) -> BakeError {
    BakeError::Invalid(error.to_string())
}

/// Bakes scene copies with runtime `LightmapAtlas3d` and `IrradianceProbe3d` components.
/// Relative output paths are resolved against the project. Dry runs rasterize coverage without
/// tracing rays or publishing files. Successful scene outputs can be selected by UUID in Cook.
pub fn bake_project_lighting(
    project: &Path,
    options: &BakeLightingOptions,
    stop: impl Fn() -> bool,
) -> BakeLightingReport {
    let started = Instant::now();
    let mut report = BakeLightingReport {
        schema_version: DIAGNOSTICS_SCHEMA_VERSION,
        ok: false,
        interrupted: false,
        dry_run: options.dry_run,
        samples: options.samples,
        bounces: options.bounces,
        atlas_size: options.atlas_size.clamp(64, 2048).next_power_of_two(),
        elapsed_ms: 0,
        probe_count: 0,
        atlas_texel_coverage: 0,
        scenes: Vec::new(),
        diagnostics: Vec::new(),
    };
    match bake(project, options, &stop, &mut report) {
        Ok(()) => {}
        Err(BakeError::Interrupted) => {
            report.interrupted = true;
            report.diagnostics.push(Diagnostic::error(
                "nara.bake_lighting.interrupted",
                "lighting",
                "Lighting bake interrupted.",
            ));
        }
        Err(BakeError::Inspect(error)) => report.diagnostics.extend_from_slice(error.diagnostics()),
        Err(error) => report.diagnostics.push(Diagnostic::error(
            "nara.bake_lighting.failed",
            "lighting",
            error.to_string(),
        )),
    }
    report.ok = diagnostics_ok(&report.diagnostics);
    report.elapsed_ms = started.elapsed().as_millis();
    report
}

fn bake(
    project: &Path,
    options: &BakeLightingOptions,
    stop: &impl Fn() -> bool,
    report: &mut BakeLightingReport,
) -> Result<(), BakeError> {
    if options.samples == 0 {
        return Err(invalid("lighting bake requires at least one sample"));
    }
    let project = project.canonicalize().map_err(invalid)?;
    let manifest = read_project_manifest(&project)
        .map_err(|error| InspectError::from(Diagnostic::from(&error)))?;
    let index = Inspection::scan(&project, &manifest)?;
    let assets = if let Some(selector) = &options.scene {
        let path = Path::new(selector);
        let selector = if path.is_absolute() {
            path.canonicalize()
                .map_err(invalid)?
                .strip_prefix(&project)
                .map_err(invalid)?
                .to_string_lossy()
                .replace('\\', "/")
        } else {
            selector.replace('\\', "/")
        };
        vec![index.resolve_scoped(&selector)?]
    } else if let Some(delivery) = manifest
        .delivery
        .filter(|delivery| !delivery.scenes.is_empty())
    {
        delivery
            .scenes
            .into_iter()
            .map(|id| index.resolve_scoped(&id.to_string()))
            .collect::<Result<Vec<_>, _>>()?
    } else {
        index
            .scan
            .database
            .records()
            .filter_map(|row| index.indexed_asset(row))
            .filter(|asset| asset.meta.importer() == SCENE_IMPORTER)
            .collect()
    };
    if assets.is_empty() {
        return Err(invalid("no authored scenes are available to bake"));
    }
    let catalog = scene::inspection_catalog(&project, &mut report.diagnostics)?;
    let directory = options.output_dir.as_ref().map_or_else(
        || project.join(&manifest.paths.assets).join("baked-lighting"),
        |dir| project.join(dir),
    );
    let mut products = input::Products::new(&index, &project);
    let mut assets = assets;
    assets.sort_unstable_by_key(|asset| asset.id);
    assets.dedup_by_key(|asset| asset.id);
    for asset in assets {
        if stop() {
            return Err(BakeError::Interrupted);
        }
        let (scene, bytes) = match bake_scene(asset, &catalog, &mut products, report, stop) {
            Ok(scene) => scene,
            Err(BakeError::Interrupted) => return Err(BakeError::Interrupted),
            Err(error) => {
                report.diagnostics.push(asset.locate(Diagnostic::error(
                    "nara.bake_lighting.scene",
                    "lighting",
                    error.to_string(),
                )));
                continue;
            }
        };
        let baked_asset_id = AssetId::try_from_uuid(
            AssetProductRef::named(asset.id, "nara.bake-lighting.scene")
                .and_then(|reference| reference.product().as_subproduct())
                .ok_or_else(|| invalid("missing baked scene identity"))?,
        )
        .map_err(invalid)?;
        let output = directory.join(format!("{baked_asset_id}.nscn"));
        let meta = output.with_extension("nscn.meta");
        let content_hash = if let Some(bytes) = bytes {
            if stop() {
                return Err(BakeError::Interrupted);
            }
            fs::create_dir_all(&directory).map_err(invalid)?;
            let sidecar = format!(
                "AssetMeta(id: \"{baked_asset_id}\", importer: \"{BAKED_SCENE_IMPORTER}\", settings: ())\n"
            );
            write_atomic(&output, &bytes).map_err(invalid)?;
            write_atomic(&meta, sidecar.as_bytes()).map_err(invalid)?;
            Some(blake3::hash(&bytes).to_hex().to_string())
        } else {
            None
        };
        report.probe_count += scene.probe_count;
        report.atlas_texel_coverage += scene.atlas_texel_coverage;
        report.scenes.push(BakedLightingScene {
            scene: asset.path().into(),
            asset_id: asset.id,
            baked_asset_id,
            output: output.strip_prefix(&project).unwrap_or(&output).into(),
            meta: meta.strip_prefix(&project).unwrap_or(&meta).into(),
            probe_count: scene.probe_count,
            atlas_texel_coverage: scene.atlas_texel_coverage,
            atlas_pages: scene.atlas_pages,
            content_hash,
        });
    }
    Ok(())
}

#[derive(Default)]
struct SceneBake {
    probe_count: usize,
    atlas_texel_coverage: usize,
    atlas_pages: usize,
}

fn bake_scene(
    asset: IndexedAsset<'_>,
    catalog: &ComponentSchemaCatalog,
    products: &mut input::Products<'_>,
    report: &BakeLightingReport,
    stop: &impl Fn() -> bool,
) -> Result<(SceneBake, Option<Vec<u8>>), BakeError> {
    if asset.meta.importer() != SCENE_IMPORTER {
        return Err(invalid("expected an authored scene"));
    }
    let document = scene::read_scene_document(products.index, asset, catalog)?;
    let mut document = expand_prefabs(&document, catalog, |id| {
        scene::load_prefab(products.index, id, catalog.components())
    })
    .map_err(invalid)?
    .document;
    let input::LightingInput {
        triangles,
        lights,
        environment,
        pages,
        mut bindings,
        probes,
    } = input::LightingInput::gather(&document, products, stop)?;
    let tracer = trace::Tracer::new(
        triangles,
        lights,
        environment,
        report.samples,
        report.bounces,
    );
    let mut summary = SceneBake {
        probe_count: probes.len(),
        atlas_pages: pages.len(),
        ..Default::default()
    };
    for (key, faces) in pages {
        let baked = atlas::bake(&tracer, &faces, report.atlas_size, report.dry_run, stop)?;
        summary.atlas_texel_coverage += baked.covered;
        if let Some(atlas) = baked.atlas {
            let atlas_id = insert_atlas(&mut document.entities, asset.id, key, &atlas)?;
            for (row, mut source) in bindings.remove(&key).into_iter().flatten() {
                source.atlas = Some(atlas_id);
                source.layer = 0;
                document.entities[row].set(&source)?;
            }
        }
    }
    if report.dry_run {
        return Ok((summary, None));
    }
    for (row, position, mut probe) in probes {
        if stop() {
            return Err(BakeError::Interrupted);
        }
        probe.sh = tracer.probe(position, row as u64, stop)?;
        document.entities[row].set::<IrradianceProbe3d>(&probe)?;
    }
    let cooked = cook_flattened_scene(&document, catalog).map_err(invalid)?;
    if cooked.bytes.len() > MAX_NPAK_ENTRY_BYTES {
        return Err(invalid(
            "baked scene exceeds the Cook entry limit; use a smaller atlas",
        ));
    }
    Ok((summary, Some(cooked.bytes)))
}

fn insert_atlas(
    entities: &mut Vec<SceneEntity>,
    scene: AssetId,
    (owner, layer): input::Page,
    atlas: &LightmapAtlas3d,
) -> Result<EntityUuid, BakeError> {
    let name = format!("nara.bake-lighting.atlas:{owner}:{layer}");
    let id = AssetProductRef::named(scene, &name)
        .and_then(|reference| reference.product().as_subproduct())
        .ok_or_else(|| invalid("missing lightmap atlas identity"))?;
    let id = EntityUuid::try_from_uuid(id).map_err(invalid)?;
    if entities.iter().any(|row| row.id == id) {
        return Err(invalid("generated atlas identity already exists"));
    }
    let mut row = SceneEntity::new(id, "Baked lightmap");
    row.set(atlas)?;
    entities.push(row);
    Ok(id)
}
