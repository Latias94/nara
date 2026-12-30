//! Headless diffuse lighting bake for authored scenes.

#![cfg(any(target_os = "linux", target_os = "macos", windows))]

use std::{
    collections::{BTreeSet, HashMap},
    io,
    path::{Path, PathBuf},
    time::Instant,
};

use nara_asset::{AssetProductRef, SCENE_IMPORTER, source::LinkedSourceEntry};
use nara_core::fs::CanonicalPath;
#[cfg(windows)]
use nara_core::vfs::strip_verbatim_prefix;
use nara_core::vfs::{join_native_path, to_slash_path};
use nara_core::{AssetId, EntityUuid};
use nara_reflect::{ComponentSchemaCatalog, ComponentTypeId, Schema};
use nara_render_data::RenderLayers;
use nara_render_data_3d::{LightCookie3d, LightmapAtlas3d};
use nara_scene::{
    authoring::{SceneEntity, prefab::expand_prefabs},
    components::{DirectionalLight, PointLight, SpotLight},
    cook::cook_flattened_scene,
    cooked::CookedScene,
};
use serde::Serialize;

use nara_cook::{
    baked_scene::{BakeDependencies, BakeRecipe, BakedSceneFreshness, SceneFreshness},
    delivery::DeliveryError,
    diagnostics::{DIAGNOSTICS_SCHEMA_VERSION, Diagnostic, FailureKind, diagnostics_ok},
    project::read_manifest_config,
    source::{
        IndexedAsset, InspectError, Inspection, inspection_catalog, load_prefab_with_digest,
        read_scene_document_with_digest,
    },
};

mod atlas;
mod environment;
mod input;
mod light;
mod model;
mod output;
mod preflight;
mod texture;
mod tiles;
mod trace;

pub use environment::UnbakedEnvironment;
pub use nara_cook::baked_scene::BakeLightingMode;
pub use preflight::{LightmapUvPreflightReport, LightmapUvRebakeReason, preflight_lightmap_uvs};

#[derive(Clone, Debug, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BakeLightingOptions {
    pub scene: Option<String>,
    pub samples: u32,
    pub bounces: u32,
    pub atlas_size: u32,
    pub output_dir: Option<PathBuf>,
    pub mode: BakeLightingMode,
    /// Store L0 and three signed L1 coefficients instead of a scalar irradiance page.
    pub directional_lightmaps: bool,
    /// Keep this snapshot eligible for delivery after its authored inputs change.
    pub pin_baked: bool,
    pub dry_run: bool,
}

impl BakeLightingOptions {
    /// Returns `true` when the configured mode bakes direct lighting (`BakeLightingMode::Static`).
    #[must_use]
    pub const fn include_direct(&self) -> bool {
        matches!(self.mode, BakeLightingMode::Static)
    }

    /// Resolves an input-boundary `include_direct` alias together with an optional explicit
    /// `mode`, rejecting conflicting non-static explicit modes.
    pub fn resolve_mode(
        explicit_mode: Option<BakeLightingMode>,
        include_direct: bool,
    ) -> Result<BakeLightingMode, &'static str> {
        match (explicit_mode, include_direct) {
            (Some(BakeLightingMode::Static), _) => Ok(BakeLightingMode::Static),
            (Some(_), true) => Err("include_direct requires static when mode is specified"),
            (Some(mode), false) => Ok(mode),
            (None, true) => Ok(BakeLightingMode::Static),
            (None, false) => Ok(BakeLightingMode::Indirect),
        }
    }
}

impl Default for BakeLightingOptions {
    fn default() -> Self {
        Self {
            scene: None,
            samples: 32,
            bounces: 2,
            atlas_size: 256,
            output_dir: None,
            mode: BakeLightingMode::Indirect,
            directional_lightmaps: false,
            pin_baked: false,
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
    pub mode: BakeLightingMode,
    pub directional_lightmaps: bool,
    pub include_direct: bool,
    pub samples: u32,
    pub bounces: u32,
    pub atlas_size: u32,
    pub effective_atlas_size: u32,
    pub elapsed_ms: u128,
    pub probe_count: usize,
    pub atlas_texel_coverage: usize,
    pub scenes: Vec<BakedLightingScene>,
    pub diagnostics: Vec<Diagnostic>,
}

impl BakeLightingReport {
    pub fn exit_code(&self) -> u8 {
        FailureKind::from_diagnostics(&self.diagnostics).map_or(0, FailureKind::exit_code)
    }
}

#[derive(Debug, Serialize)]
pub struct BakedLightingScene {
    pub scene: String,
    pub asset_id: AssetId,
    pub baked_asset_id: AssetId,
    pub probe_count: usize,
    pub atlas_texel_coverage: usize,
    pub atlas_pages: usize,
    pub unbaked_environments: Vec<UnbakedEnvironment>,
    pub output: PathBuf,
    pub selected_for_delivery: bool,
    pub next_step: String,
    pub meta: PathBuf,
    pub content_hash: Option<String>,
    pub entry_uuid: AssetId,
    pub authored_scene_id: AssetId,
    pub authored_scene_digest: String,
    pub baked_output_digest: Option<String>,
    pub freshness_status: &'static str,
}

#[derive(Debug, thiserror::Error)]
enum BakeError {
    #[error("could not start lighting worker: {0}")]
    WorkerSpawn(#[source] io::Error),
    #[error("lighting worker panicked")]
    WorkerPanic,
    #[error("lighting bake interrupted")]
    Interrupted,
    #[error("{0}")]
    Invalid(String),
    #[error("could not {operation} '{}': {source}", path.display())]
    Io {
        operation: &'static str,
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error(transparent)]
    Inspect(#[from] InspectError),
    #[error(transparent)]
    Archive(DeliveryError),
    #[error(transparent)]
    Component(#[from] nara_scene::authoring::SceneComponentError),
    #[error(
        "cannot strip {component} from light '{name}' ({entity}); uncovered render layers: {layers:?}"
    )]
    UncoveredLightLayers {
        entity: EntityUuid,
        name: String,
        component: &'static str,
        layers: Vec<u8>,
    },
}

fn invalid(error: impl std::fmt::Display) -> BakeError {
    BakeError::Invalid(error.to_string())
}

fn io_at<'a>(path: &'a Path, operation: &'static str) -> impl FnOnce(io::Error) -> BakeError + 'a {
    move |source| {
        let forbidden_link = source
            .get_ref()
            .is_some_and(|error| error.is::<LinkedSourceEntry>());
        let error = BakeError::Io {
            operation,
            path: path.to_owned(),
            source,
        };
        if forbidden_link {
            invalid(error)
        } else {
            error
        }
    }
}

/// Bakes scene copies with runtime `LightmapAtlas3d` and `IrradianceProbe3d` components.
/// Relative output paths are resolved against the project. Dry runs rasterize coverage without
/// tracing rays or publishing files. Successful scene outputs can be selected by UUID in Cook.
pub fn bake_project_lighting(
    project: &Path,
    options: &BakeLightingOptions,
    stop: impl Fn() -> bool,
) -> BakeLightingReport {
    let threads = std::thread::available_parallelism().map_or(1, usize::from);
    bake_project_lighting_with_threads(project, options, threads, stop)
}

/// As [`bake_project_lighting`], with a worker limit clamped to 1..=32.
pub fn bake_project_lighting_with_threads(
    project: &Path,
    options: &BakeLightingOptions,
    threads: usize,
    stop: impl Fn() -> bool,
) -> BakeLightingReport {
    let started = Instant::now();
    let mode = options.mode;
    let effective_atlas_size = options.atlas_size.clamp(64, 2048).next_power_of_two();
    let mut report = BakeLightingReport {
        schema_version: DIAGNOSTICS_SCHEMA_VERSION,
        ok: false,
        interrupted: false,
        dry_run: options.dry_run,
        mode,
        directional_lightmaps: options.directional_lightmaps,
        include_direct: options.include_direct(),
        samples: options.samples,
        bounces: options.bounces,
        atlas_size: effective_atlas_size,
        effective_atlas_size,
        elapsed_ms: 0,
        probe_count: 0,
        atlas_texel_coverage: 0,
        scenes: Vec::new(),
        diagnostics: Vec::new(),
    };
    if options.atlas_size != effective_atlas_size {
        report.diagnostics.push(Diagnostic::new(
            "nara.bake_lighting.atlas_size_adjusted",
            nara_cook::diagnostics::DiagnosticSeverity::Info,
            "lighting",
            format!(
                "Requested atlas size {} adjusted to {} (power of two within 64 to 2048).",
                options.atlas_size, effective_atlas_size
            ),
        ));
    }
    match bake(project, options, threads, &stop, &mut report) {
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
        Err(error) => report
            .diagnostics
            .push(bake_diagnostic(error, "nara.bake_lighting.failed")),
    }
    report.diagnostics.sort_unstable();
    report.diagnostics.dedup();
    report.ok = diagnostics_ok(&report.diagnostics);
    report.elapsed_ms = started.elapsed().as_millis();
    report
}

fn bake(
    project: &Path,
    options: &BakeLightingOptions,
    threads: usize,
    stop: &impl Fn() -> bool,
    report: &mut BakeLightingReport,
) -> Result<(), BakeError> {
    if options.samples == 0 {
        return Err(invalid("lighting bake requires at least one sample"));
    }
    if stop() {
        return Err(BakeError::Interrupted);
    }
    let project = CanonicalPath::resolve_existing(project)
        .map_err(io_at(project, "resolve the project directory"))?;
    let manifest = read_manifest_config(project.as_path())
        .map_err(|error| InspectError::from(Diagnostic::from(&error)))?;
    // Keep the UUID check and publication in the same project-wide bake transaction.
    let _lock = (!options.dry_run)
        .then(|| output::lock(project.as_path(), stop))
        .transpose()?;
    let index = Inspection::scan(project.as_path(), &manifest)?;
    if options.scene.is_none() {
        report.diagnostics.extend(index.diagnostics());
    }
    let assets = if let Some(selector) = &options.scene {
        let path = Path::new(selector);
        let selector = if path.is_absolute() {
            let absolute = CanonicalPath::resolve_existing(path)
                .map_err(io_at(path, "resolve the scene path"))?;
            let relative = relative_within_canonical(&project, &absolute)
                .ok_or_else(|| invalid("scene path is outside the project directory"))?;
            to_slash_path(relative)
        } else {
            to_slash_path(selector)
        };
        vec![index.resolve_scoped(&selector)?]
    } else if let Some(delivery) = manifest
        .delivery
        .as_ref()
        .filter(|delivery| !delivery.scenes.is_empty())
    {
        delivery
            .scenes
            .iter()
            .map(|id| index.resolve_scoped(&id.to_string()))
            .collect::<Result<Vec<_>, _>>()?
    } else {
        index
            .scan_report()
            .database
            .records()
            .filter_map(|row| index.indexed_asset(row))
            .filter(|asset| asset.meta().importer() == SCENE_IMPORTER)
            .collect()
    };
    if assets.is_empty() {
        return Err(invalid("no authored scenes are available to bake"));
    }
    let catalog = inspection_catalog(&project, &mut report.diagnostics)?;
    let mut products = input::Products::new(&index, &project, stop);
    let mut authored = Vec::with_capacity(assets.len());
    for asset in assets {
        match index
            .select_scene(asset)
            .and_then(|scene| index.resolve_scoped(&scene.authored_asset.to_string()))
        {
            Ok(asset) => authored.push(asset),
            Err(error) => report.diagnostics.extend_from_slice(error.diagnostics()),
        }
    }
    authored.sort_unstable_by_key(|asset| asset.id());
    authored.dedup_by_key(|asset| asset.id());
    for asset in authored {
        if stop() {
            return Err(BakeError::Interrupted);
        }
        let result = (|| {
            let baked_id = output::baked_id(asset.id())?;
            let destination = output::destination(
                &index,
                &project,
                options.output_dir.as_deref(),
                asset.id(),
                baked_id,
            )?;
            let output = &destination.path;
            let meta = output.with_extension("nscn.meta");
            let output = output
                .strip_prefix(&project)
                .unwrap_or(output)
                .to_path_buf();
            let scene = bake_scene(
                asset,
                &catalog,
                &mut products,
                report,
                options.pin_baked,
                threads,
                stop,
            )?;
            let pinned = options.pin_baked
                || manifest
                    .delivery
                    .as_ref()
                    .is_some_and(|delivery| delivery.pinned_baked_scenes.contains(&baked_id));
            let (content_hash, freshness_status) = if let Some((bytes, freshness)) = scene.output {
                if stop() {
                    return Err(BakeError::Interrupted);
                }
                destination.publish(&meta, baked_id, &bytes, &freshness)?;
                (
                    Some(freshness.baked_output_digest),
                    if pinned {
                        SceneFreshness::Pinned.as_str()
                    } else {
                        SceneFreshness::Fresh.as_str()
                    },
                )
            } else {
                (None, "unverified")
            };
            Ok(BakedLightingScene {
                scene: asset.path().into(),
                asset_id: asset.id(),
                baked_asset_id: baked_id,
                output,
                selected_for_delivery: false,
                next_step: String::new(),
                meta: meta.strip_prefix(&project).unwrap_or(&meta).into(),
                probe_count: scene.probe_count,
                atlas_texel_coverage: scene.atlas_texel_coverage,
                atlas_pages: scene.atlas_pages,
                unbaked_environments: scene.unbaked_environments,
                entry_uuid: baked_id,
                authored_scene_id: asset.id(),
                authored_scene_digest: scene.source_digest.to_hex().to_string(),
                baked_output_digest: content_hash.clone(),
                freshness_status,
                content_hash,
            })
        })();
        let scene = match result {
            Ok(scene) => scene,
            Err(BakeError::Interrupted) => return Err(BakeError::Interrupted),
            Err(error) => {
                report
                    .diagnostics
                    .push(asset.locate(bake_diagnostic(error, "nara.bake_lighting.scene")));
                continue;
            }
        };
        if !options.dry_run {
            // Recovery and publication can repair a sidecar orphan observed by the initial scan.
            let meta = to_slash_path(&scene.meta);
            report.diagnostics.retain(|diagnostic| {
                diagnostic.code != "nara.assets.orphan_sidecar"
                    || diagnostic.path.as_deref() != Some(&meta)
            });
        }
        report.probe_count += scene.probe_count;
        report.atlas_texel_coverage += scene.atlas_texel_coverage;
        report.scenes.push(scene);
    }
    let mut selected = BTreeSet::new();
    if !report.scenes.is_empty()
        && let Some(delivery) = &manifest.delivery
        && !delivery.scenes.is_empty()
    {
        // A newly published bundle can satisfy a selector that was missing in the initial scan.
        let published_index = (!options.dry_run)
            .then(|| Inspection::scan(&project, &manifest))
            .transpose()?;
        let index = published_index.as_ref().unwrap_or(&index);
        for entry in &delivery.scenes {
            if let Ok(asset) = index.resolve_delivery("scenes", entry)
                && let Ok(path) =
                    CanonicalPath::resolve_existing(&project.join_portable(asset.path()))
            {
                selected.insert((asset.id(), path.into_path_buf()));
            }
        }
    }
    if !report.scenes.is_empty() {
        report_delivery_selection(project.as_path(), &index, &selected, report)?;
    }
    if stop() {
        Err(BakeError::Interrupted)
    } else {
        Ok(())
    }
}

fn relative_within_canonical(root: &CanonicalPath, candidate: &CanonicalPath) -> Option<PathBuf> {
    if !root.contains(candidate) {
        return None;
    }
    #[cfg(not(windows))]
    {
        candidate
            .as_path()
            .strip_prefix(root.as_path())
            .ok()
            .map(Path::to_path_buf)
    }
    #[cfg(windows)]
    {
        let root_norm = strip_verbatim_prefix(root.as_path());
        let cand_norm = strip_verbatim_prefix(candidate.as_path());
        let mut root_components = root_norm.components();
        let mut cand_components = cand_norm.components();
        for expected in &mut root_components {
            let actual = cand_components.next()?;
            if !expected
                .as_os_str()
                .eq_ignore_ascii_case(actual.as_os_str())
            {
                return None;
            }
        }
        Some(cand_components.as_path().to_path_buf())
    }
}

fn report_delivery_selection(
    project: &Path,
    index: &Inspection,
    selected: &BTreeSet<(AssetId, PathBuf)>,
    report: &mut BakeLightingReport,
) -> Result<(), BakeError> {
    let asset_root = join_native_path(project, index.asset_root().as_str());
    let asset_root = CanonicalPath::resolve_existing(&asset_root)
        .map_err(io_at(&asset_root, "resolve the asset root"))?;
    for scene in &mut report.scenes {
        let output = join_native_path(project, &scene.output);
        if report.dry_run {
            scene.selected_for_delivery =
                CanonicalPath::resolve_existing(&output).is_ok_and(|path| {
                    asset_root.contains(&path)
                        && selected.contains(&(scene.baked_asset_id, path.into_path_buf()))
                });
            scene.next_step =
                "Run nara asset bake-lighting without --dry-run to write this snapshot.".into();
            continue;
        }
        let output = CanonicalPath::resolve_existing(&output)
            .map_err(io_at(&output, "resolve the baked scene"))?;
        let in_asset_root = asset_root.contains(&output);
        scene.selected_for_delivery =
            in_asset_root && selected.contains(&(scene.baked_asset_id, output.into_path_buf()));
        scene.next_step = if !in_asset_root {
            "Copy or import this snapshot and its sidecar and freshness manifest into the project asset root before cooking.".into()
        } else if scene.selected_for_delivery {
            "Run nara build to update the delivery archive with this snapshot.".into()
        } else {
            format!(
                "Add {} to [delivery].scenes in nara.toml, then run nara build.",
                scene.baked_asset_id
            )
        };
    }
    Ok(())
}

fn bake_diagnostic(error: BakeError, fallback: &str) -> Diagnostic {
    match error {
        BakeError::Io { ref path, .. } => {
            Diagnostic::error("nara.bake_lighting.io", "lighting", error.to_string())
                .at_path(path.to_string_lossy())
        }
        BakeError::WorkerPanic | BakeError::WorkerSpawn(_) => {
            Diagnostic::error("nara.bake_lighting.worker", "lighting", error.to_string())
        }
        BakeError::Archive(error) => Diagnostic::from(&error),
        BakeError::UncoveredLightLayers { entity, .. } => {
            let mut diagnostic = Diagnostic::error(
                "nara.bake_lighting.uncovered_light_layers",
                "lighting",
                error.to_string(),
            );
            diagnostic.entity_id = Some(entity);
            diagnostic
        }
        _ => Diagnostic::error(fallback, "lighting", error.to_string()),
    }
}

struct SceneBake {
    source_digest: blake3::Hash,
    probe_count: usize,
    atlas_texel_coverage: usize,
    atlas_pages: usize,
    unbaked_environments: Vec<UnbakedEnvironment>,
    output: Option<(Vec<u8>, BakedSceneFreshness)>,
}

fn bake_scene(
    asset: IndexedAsset<'_>,
    catalog: &ComponentSchemaCatalog,
    products: &mut input::Products<'_>,
    report: &BakeLightingReport,
    pinned: bool,
    threads: usize,
    stop: &impl Fn() -> bool,
) -> Result<SceneBake, BakeError> {
    products.begin_scene();
    let (document, source_digest) =
        read_scene_document_with_digest(products.index, asset, catalog)?;
    let mut dependencies = BakeDependencies::default();
    let mut document = expand_prefabs(&document, catalog, |id| -> Result<_, BakeError> {
        let (prefab, document, digest) =
            load_prefab_with_digest(products.index, id, catalog.components())?;
        dependencies
            .record_prefab(prefab, digest)
            .map_err(invalid)?;
        Ok(document)
    })
    .map_err(invalid)?
    .document;
    let frames = input::frames(&document)?;
    let expansions = model::expand(&mut document, &frames, products, stop)?;
    let frames = input::frames(&document)?;
    let input::LightingInput {
        triangles,
        lights,
        pages,
        bindings,
        probes,
        ambient_grids,
        views,
        ambient,
        light_rows,
    } = input::LightingInput::gather(&document, &frames, products, stop)?;
    let page_layouts: Vec<_> = pages
        .values()
        .map(|faces| {
            let layers = faces.iter().fold(RenderLayers::NONE, |layers, face| {
                layers.union(triangles[face.triangle].layers)
            });
            nara_render_data_3d::LightmapPageLayout {
                directional: report.directional_lightmaps,
                shadowmask_lights: if report.mode == BakeLightingMode::MixedShadowmask {
                    light::shadowmask_lights(&lights, layers)
                } else {
                    Vec::new()
                },
            }
        })
        .collect();
    let atlas_pages = page_layouts
        .iter()
        .map(|layout| layout.pages_per_set() as usize)
        .sum();
    atlas::check_budget(report.effective_atlas_size, atlas_pages)?;
    let mut summary = SceneBake {
        source_digest,
        atlas_pages,
        probe_count: 0,
        atlas_texel_coverage: 0,
        unbaked_environments: Vec::new(),
        output: None,
    };
    let mut environments = HashMap::new();
    let receiver_layers = bindings
        .values()
        .flatten()
        .map(|&(row, _)| frames[&document.entities[row].id].layers);
    for layers in receiver_layers
        .chain(probes.iter().map(|probe| probe.layers))
        .chain(ambient_grids.iter().map(|grid| grid.layers))
    {
        if let std::collections::hash_map::Entry::Vacant(entry) = environments.entry(layers) {
            entry.insert(views.resolve(layers, products, &mut summary.unbaked_environments)?);
        }
    }
    products.record_dependencies(&mut dependencies)?;
    let (probes, unbaked_probes): (Vec<_>, Vec<_>) = probes
        .into_iter()
        .partition(|probe| environments[&probe.layers].replaces_diffuse_ibl());
    summary.probe_count = probes.len();
    let atlas_ids = plan_atlas_ids(
        asset.id(),
        document.entities.iter().map(|row| row.id),
        pages.keys().copied(),
    )?;
    if stop() {
        return Err(BakeError::Interrupted);
    }
    let tracer = (!report.dry_run).then(|| {
        trace::Tracer::new(
            triangles,
            lights,
            ambient,
            report.samples,
            report.bounces,
            report.include_direct,
            threads,
        )
    });
    let mut bound = BTreeSet::new();
    let mut retained_lights = BTreeSet::new();
    let mut baked_layers = RenderLayers::NONE;
    for (((key, faces), layout), atlas_id) in pages.into_iter().zip(page_layouts).zip(atlas_ids) {
        let baked = atlas::bake(
            tracer.as_ref(),
            &faces,
            &environments,
            report.effective_atlas_size,
            layout,
            stop,
        )?;
        summary.atlas_texel_coverage += baked.covered;
        if baked.covered > 0 {
            for &(row, _) in &bindings[&key] {
                baked_layers = baked_layers.union(frames[&document.entities[row].id].layers);
            }
        }
        if let Some(atlas) = baked.atlas {
            retained_lights.extend(
                atlas
                    .page_layout()
                    .shadowmask_lights
                    .iter()
                    .map(|id| frames[id].row),
            );
            insert_atlas(&mut document.entities, atlas_id, &atlas)?;
            for &(row, mut source) in &bindings[&key] {
                let layers = frames[&document.entities[row].id].layers;
                source.atlas = Some(atlas_id);
                source.layer = 0;
                source.replaces_diffuse_ibl = environments[&layers].replaces_diffuse_ibl();
                document.entities[row].set(&source)?;
                bound.insert(row);
            }
        }
    }
    let mut strip = Vec::new();
    if report.include_direct {
        for (row, layers, component) in light_rows {
            if !layers.intersects(baked_layers) {
                continue;
            }
            let uncovered = RenderLayers::from_bits(layers.bits() & !baked_layers.bits());
            if !uncovered.is_empty() {
                let entity = &document.entities[row];
                return Err(BakeError::UncoveredLightLayers {
                    entity: entity.id,
                    name: entity.name.clone(),
                    component,
                    layers: uncovered.iter().collect(),
                });
            }
            strip.push((row, component));
        }
    }
    let Some(tracer) = tracer else {
        return Ok(summary);
    };
    let stripped_layers = if report.include_direct {
        baked_layers
    } else {
        RenderLayers::NONE
    };
    for input::Probe {
        row, mut component, ..
    } in unbaked_probes
    {
        if stop() {
            return Err(BakeError::Interrupted);
        }
        // A probe replaces the runtime environment within its bounds. Leave the
        // runtime environment active when its irradiance could not be baked.
        component.enabled = false;
        document.entities[row].set(&component)?;
    }
    for input::AmbientGrid {
        row,
        layers,
        mut component,
    } in ambient_grids
    {
        if stop() {
            return Err(BakeError::Interrupted);
        }
        let environment = &environments[&layers];
        if environment.replaces_diffuse_ibl() {
            tracer.bake_ambient_grid(
                &mut component,
                row as u64,
                layers,
                stripped_layers,
                environment,
                stop,
            )?;
        } else {
            component.enabled = false;
        }
        document.entities[row].set(&component)?;
    }
    let mut probes = probes;
    tiles::run(
        probes.chunks_mut(4),
        tracer.threads,
        stop,
        |_, tile, cancelled| {
            for probe in tile {
                if cancelled() {
                    return Err(BakeError::Interrupted);
                }
                probe.component.sh = tracer.probe(
                    probe.position,
                    probe.row as u64,
                    probe.layers,
                    stripped_layers,
                    &environments[&probe.layers],
                    cancelled,
                )?;
            }
            Ok(())
        },
    )?;
    for probe in probes {
        if stop() {
            return Err(BakeError::Interrupted);
        }
        document.entities[probe.row].set(&probe.component)?;
    }
    let mut stripped = BTreeSet::new();
    for (row, component) in strip {
        let entity = &mut document.entities[row];
        entity.components.remove(&ComponentTypeId::new(component));
        stripped.insert(row);
    }
    for &row in &stripped {
        let entity = &mut document.entities[row];
        if ![
            DirectionalLight::COMPONENT_ID,
            PointLight::COMPONENT_ID,
            SpotLight::COMPONENT_ID,
        ]
        .into_iter()
        .any(|id| entity.components.contains_key(&ComponentTypeId::new(id)))
        {
            remove::<LightCookie3d>(entity);
        }
    }
    retained_lights.extend(stripped);
    model::finish(&mut document, expansions, &bound, &retained_lights);
    let cooked = cook_flattened_scene(&document, catalog).map_err(invalid)?;
    CookedScene::parse(&cooked.bytes).map_err(invalid)?;
    let freshness = BakedSceneFreshness::new(
        (asset, source_digest),
        &document,
        catalog,
        dependencies,
        BakeRecipe {
            mode: report.mode,
            directional: report.directional_lightmaps,
            samples: report.samples,
            bounces: report.bounces,
            atlas_size: report.effective_atlas_size,
        },
        &cooked.bytes,
        pinned,
    )
    .map_err(invalid)?;
    summary.output = Some((cooked.bytes, freshness));
    Ok(summary)
}

fn plan_atlas_ids(
    scene: AssetId,
    existing: impl Iterator<Item = EntityUuid>,
    pages: impl Iterator<Item = input::Page>,
) -> Result<Vec<EntityUuid>, BakeError> {
    let mut used: BTreeSet<_> = existing.collect();
    pages
        .map(|(owner, layer)| {
            let id = generated_id(scene, &format!("nara.bake-lighting.atlas:{owner}:{layer}"))?;
            if !used.insert(id) {
                return Err(invalid("generated atlas identity already exists"));
            }
            Ok(id)
        })
        .collect()
}

#[test]
fn atlas_plan_rejects_collisions_with_scene_and_sibling_pages() {
    let scene = "0193f300-657f-7000-8000-000000000101".parse().unwrap();
    let page = (generated_id(scene, "owner").unwrap(), 0);
    let ids = plan_atlas_ids(scene, std::iter::empty(), [page].into_iter()).unwrap();
    assert!(plan_atlas_ids(scene, ids.into_iter(), [page].into_iter()).is_err());
    assert!(plan_atlas_ids(scene, std::iter::empty(), [page, page].into_iter()).is_err());
}

fn insert_atlas(
    entities: &mut Vec<SceneEntity>,
    id: EntityUuid,
    atlas: &LightmapAtlas3d,
) -> Result<(), BakeError> {
    let mut row = SceneEntity::new(id, "Baked lightmap");
    row.set(atlas)?;
    entities.push(row);
    Ok(())
}

fn generated_id(owner: AssetId, name: &str) -> Result<EntityUuid, BakeError> {
    let uuid = AssetProductRef::named(owner, name)
        .and_then(|reference| reference.product().as_subproduct())
        .ok_or_else(|| invalid("missing generated bake identity"))?;
    EntityUuid::try_from_uuid(uuid).map_err(invalid)
}

fn remove<T: Schema>(entity: &mut SceneEntity) {
    entity
        .components
        .retain(|id, _| id.as_str() != T::COMPONENT_ID);
}
