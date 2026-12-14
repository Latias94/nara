//! Read-only project, scene, and asset reports. Inspection never starts a build or writes state.

pub(super) mod heightfield;
#[cfg(feature = "baozi-importer")]
pub(super) mod model;
mod scene;
mod schema_example;
mod spatial;
#[cfg(all(test, feature = "delivery"))]
#[path = "../../tests/unit/inspect.rs"]
mod tests;

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

#[cfg(feature = "replay")]
use nara_asset::ImporterRegistry;
use nara_asset::{AssetProductRef, MODEL_IMPORTER, NpakEntryKind};
#[cfg(feature = "replay")]
use nara_cook::check::{check_inventory, inspection_importers};
use nara_cook::schema::SCHEMA_CACHE_PATH;
pub use nara_cook::source::InspectError;
use nara_cook::source::{IndexedAsset, Inspection, cached_schema, inspection_catalog_with_cache};
use nara_cook::{
    baked_scene::DeliveryScene,
    project::{DeliveryField, delivery_entries},
};
use nara_core::{AssetId, EntityUuid};
use nara_reflect::ComponentSchemaCatalog;
use serde::{Serialize, Serializer};

use super::{
    CargoPackage,
    diagnostics::{Diagnostic, DiagnosticSeverity, diagnostics_ok},
    read_manifest_config,
};
use nara_manifest::{DeliveryAsset, ProjectDelivery, ProjectEditor, ProjectManifest};

#[cfg(feature = "replay")]
pub(super) use scene::inspect_scene_with_context;
pub use scene::{
    ComponentInspection, DeclaredAssetInspection, EntityInspection, PrefabExpansion,
    SceneInspection, inspect_scene,
};

pub use schema_example::{
    SchemaExampleInspection, SchemaListInspection, inspect_schema_example, inspect_schema_list,
};
#[cfg(feature = "replay")]
pub(super) use spatial::verify_static_spatial_with_context;
pub use spatial::*;

pub const INSPECT_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Serialize)]
pub struct ProjectInspection {
    pub schema_version: u32,
    pub ok: bool,
    pub name: String,
    pub version: String,
    pub cargo_package: String,
    pub assets_root: String,
    pub default_binary: String,
    pub editor: ProjectEditor,
    #[serde(serialize_with = "serialize_delivery")]
    pub delivery: Option<ProjectDelivery>,
    pub delivery_scenes: Vec<DeliveryScene>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub plugin_ids: Vec<String>,
    pub schema_cache: SchemaCacheInspection,
    pub assets: Vec<AssetSummary>,
    pub diagnostics: Vec<Diagnostic>,
}

fn serialize_delivery<S: Serializer>(
    delivery: &Option<ProjectDelivery>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    #[derive(Serialize)]
    struct DeliveryInspection<'a> {
        scenes: &'a [DeliveryAsset],
        #[serde(skip_serializing_if = "<[AssetId]>::is_empty")]
        pinned_baked_scenes: &'a [AssetId],
        assets: &'a [DeliveryAsset],
        #[serde(skip_serializing_if = "<[DeliveryAsset]>::is_empty")]
        boot_assets: &'a [DeliveryAsset],
        features: &'a [String],
        web_features: Option<&'a [String]>,
        #[serde(skip_serializing_if = "Option::is_none")]
        web_static_dir: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        web_boot_module: Option<&'a str>,
        #[serde(skip_serializing_if = "<[String]>::is_empty")]
        extra_files: &'a [String],
    }

    delivery
        .as_ref()
        .map(|profile| DeliveryInspection {
            scenes: &profile.scenes,
            pinned_baked_scenes: &profile.pinned_baked_scenes,
            assets: &profile.assets,
            boot_assets: &profile.boot_assets,
            features: &profile.features,
            web_features: profile.web_features.as_deref(),
            web_static_dir: profile.web_static_dir.as_deref(),
            web_boot_module: profile.web_boot_module.as_deref(),
            extra_files: &profile.extra_files,
        })
        .serialize(serializer)
}

#[derive(Clone, Debug, Serialize)]
pub struct SchemaCacheInspection {
    pub available: bool,
    pub component_count: usize,
    pub path: &'static str,
}

#[derive(Debug, Serialize)]
pub struct AssetSummary {
    pub path: String,
    pub asset_id: AssetId,
    pub importer: String,
    pub source_kind: String,
    pub byte_size: u64,
}

#[derive(Debug, Serialize)]
pub struct AssetInspection {
    pub schema_version: u32,
    pub ok: bool,
    pub asset_id: AssetId,
    pub path: String,
    pub sidecar_path: String,
    pub importer: String,
    pub source_kind: String,
    pub byte_size: u64,
    pub settings_ron: String,
    pub products: Vec<ProductInspection>,
    pub model: Option<ModelInspection>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heightfield: Option<HeightfieldInspection>,
    pub diagnostics: Vec<Diagnostic>,
}

#[derive(Debug, Serialize)]
pub struct ProductInspection {
    pub reference: AssetProductRef,
    pub kind: NpakEntryKind,
    pub byte_size: usize,
    pub dependencies: Vec<AssetProductRef>,
}

#[derive(Debug, Serialize)]
pub struct HeightfieldInspection {
    pub rows: usize,
    pub columns: usize,
    pub size: [f32; 2],
    pub height_scale: f32,
    pub height_range: [f32; 2],
}

#[derive(Debug, Serialize)]
pub struct ModelInspection {
    pub nodes: Vec<ModelNodeInspection>,
    pub animations: Vec<ModelAnimationInspection>,
    /// Exact `material_overrides` keys and their effective product references.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub material_slots: BTreeMap<String, AssetProductRef>,
    /// Exact `texture_overrides` keys and their effective product references.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub texture_slots: BTreeMap<String, AssetProductRef>,
}

#[derive(Debug, Serialize)]
pub struct ModelNodeInspection {
    pub id: EntityUuid,
    pub name: String,
    pub parent: Option<EntityUuid>,
    pub primitives: Vec<ModelPrimitiveInspection>,
    pub skin: Option<ModelSkinInspection>,
    pub has_camera: bool,
    pub has_light: bool,
}

#[derive(Debug, Serialize)]
pub struct ModelPrimitiveInspection {
    pub mesh: AssetProductRef,
    pub material: Option<AssetProductRef>,
}

#[derive(Debug, Serialize)]
pub struct ModelSkinInspection {
    pub skeleton: AssetProductRef,
    pub joints: Vec<EntityUuid>,
}

#[derive(Debug, Serialize)]
pub struct ModelAnimationInspection {
    pub name: Option<String>,
    pub clip: AssetProductRef,
}

/// A read-only snapshot of the project settings and asset inventory used by inspection.
pub(super) struct InspectionContext {
    pub(super) manifest: ProjectManifest,
    index: Inspection,
    schema_cache: SchemaCacheInspection,
    schema_diagnostics: Vec<Diagnostic>,
    catalog: Result<Cow<'static, ComponentSchemaCatalog>, InspectError>,
    #[cfg(feature = "replay")]
    importers: ImporterRegistry,
}

impl InspectionContext {
    pub(super) fn open(project: &Path) -> Result<Self, InspectError> {
        let manifest = read_manifest_config(project).map_err(|error| Diagnostic::from(&error))?;
        Self::from_manifest(project, manifest)
    }

    pub(super) fn from_manifest(
        project: &Path,
        manifest: ProjectManifest,
    ) -> Result<Self, InspectError> {
        let index = Inspection::scan(project, &manifest)?;
        let mut schema_diagnostics = Vec::new();
        let cached = cached_schema(project, &mut schema_diagnostics);
        let schema_cache = SchemaCacheInspection {
            available: cached.is_some(),
            component_count: cached
                .as_ref()
                .map_or(0, |schema| schema.components().len()),
            path: SCHEMA_CACHE_PATH,
        };
        let catalog = inspection_catalog_with_cache(cached.as_ref());
        Ok(Self {
            manifest,
            index,
            schema_cache,
            schema_diagnostics,
            catalog,
            #[cfg(feature = "replay")]
            importers: inspection_importers().map_err(|error| Diagnostic::from(&error))?,
        })
    }

    #[cfg(feature = "replay")]
    pub(super) fn pin_scene_documents(&mut self) {
        self.index.pin_scene_documents();
    }

    #[cfg(feature = "replay")]
    pub(super) fn check(
        &self,
        project: &Path,
    ) -> Result<Vec<Diagnostic>, super::ProjectCheckError> {
        check_inventory(project, &self.manifest, &self.index, &self.importers)
    }

    pub(super) fn inventory(&self, project: &Path) -> Result<ProjectInspection, InspectError> {
        let manifest = &self.manifest;
        let index = &self.index;
        let cargo = CargoPackage::read(project).map_err(|error| Diagnostic::from(&error))?;
        let mut diagnostics = index.diagnostics();
        diagnostics.extend(self.schema_diagnostics.iter().cloned());
        let delivery_scenes = self.delivery_scenes(&mut diagnostics);
        Ok(ProjectInspection {
            schema_version: INSPECT_SCHEMA_VERSION,
            ok: diagnostics_ok(&diagnostics),
            name: manifest.project.name.clone(),
            version: manifest.project.version.clone(),
            cargo_package: cargo.name().into(),
            assets_root: manifest.paths.assets.clone(),
            default_binary: cargo.default_binary().into(),
            editor: manifest.editor.clone(),
            delivery: manifest.delivery.clone(),
            delivery_scenes,
            plugin_ids: manifest.plugins.keys().cloned().collect(),
            schema_cache: self.schema_cache.clone(),
            assets: index
                .scan_report()
                .database
                .records()
                .filter_map(|record| {
                    let asset = IndexedAsset::new(record)?;
                    Some(AssetSummary {
                        path: asset.path().into(),
                        asset_id: asset.id(),
                        importer: asset.meta().importer().into(),
                        source_kind: asset.record().source_kind().to_string(),
                        byte_size: index.scan_report().byte_size(record.path())?,
                    })
                })
                .collect(),
            diagnostics,
        })
    }

    fn delivery_scene(&self, asset: IndexedAsset<'_>) -> Result<DeliveryScene, InspectError> {
        let pinned = self
            .manifest
            .delivery
            .as_ref()
            .map_or(&[][..], |profile| profile.pinned_baked_scenes.as_slice());
        self.index
            .delivery_scene(asset, pinned, self.catalog.as_deref().ok())
    }

    pub(super) fn delivery_scenes(&self, diagnostics: &mut Vec<Diagnostic>) -> Vec<DeliveryScene> {
        let Some(profile) = &self.manifest.delivery else {
            return Vec::new();
        };
        let mut seen = BTreeSet::new();
        let mut scenes = Vec::new();
        for (field, entry) in delivery_entries(profile) {
            match self.index.resolve_delivery(field.as_str(), entry) {
                Ok(asset)
                    if field.checks_scene_freshness(asset.meta().importer())
                        && seen.insert(asset.id()) =>
                {
                    self.push_delivery_scene(asset, &mut scenes, diagnostics);
                }
                Err(error) if field == DeliveryField::Scenes => {
                    diagnostics.extend_from_slice(error.diagnostics());
                }
                _ => {}
            }
        }
        scenes
    }

    #[cfg(feature = "replay")]
    pub(super) fn entry_scene_selectors(&self) -> Option<Vec<String>> {
        let profile = self
            .manifest
            .delivery
            .as_ref()
            .filter(|profile| !profile.scenes.is_empty())?;
        let mut seen = BTreeSet::new();
        Some(
            profile
                .scenes
                .iter()
                .filter_map(|entry| {
                    let asset = self.index.resolve_delivery("scenes", entry).ok()?;
                    seen.insert(asset.id()).then(|| asset.id().to_string())
                })
                .collect(),
        )
    }

    fn push_delivery_scene(
        &self,
        asset: IndexedAsset<'_>,
        scenes: &mut Vec<DeliveryScene>,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        match self.delivery_scene(asset) {
            Ok(scene) => {
                diagnostics.extend(scene.diagnostic());
                scenes.push(scene);
            }
            Err(error) => diagnostics.extend_from_slice(error.diagnostics()),
        }
    }

    #[cfg(feature = "replay")]
    pub(super) fn include_selected_bake(
        &self,
        target: &str,
        scenes: &mut Vec<DeliveryScene>,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        if let Ok(asset) = self.index.resolve_scoped(target)
            && asset.meta().importer() == nara_asset::BAKED_SCENE_IMPORTER
            && !scenes.iter().any(|scene| scene.entry_uuid == asset.id())
        {
            self.push_delivery_scene(asset, scenes, diagnostics);
        }
    }
}

/// Reads project metadata and inventories all admissible assets, with diagnostics for rejected entries.
pub fn inspect_project(project_dir: &Path) -> Result<ProjectInspection, InspectError> {
    InspectionContext::open(project_dir)?.inventory(project_dir)
}

/// Resolves an asset by UUID, project-relative path, or asset-root-relative path.
/// Heightfield and supported model products are imported in memory.
pub fn inspect_asset(project_dir: &Path, target: &str) -> Result<AssetInspection, InspectError> {
    let index = Inspection::open(project_dir)?;
    let asset = index.resolve(target)?;
    let mut report = AssetInspection {
        schema_version: INSPECT_SCHEMA_VERSION,
        ok: false,
        asset_id: asset.id(),
        path: asset.path().into(),
        sidecar_path: asset.record().path().meta_path(),
        importer: asset.meta().importer().into(),
        source_kind: asset.record().source_kind().to_string(),
        byte_size: index
            .scan_report()
            .byte_size(asset.record().path())
            .unwrap_or_default(),
        settings_ron: asset.meta().settings_ron().into(),
        products: Vec::new(),
        model: None,
        heightfield: None,
        diagnostics: index.diagnostics(),
    };
    if report.importer == MODEL_IMPORTER {
        #[cfg(feature = "baozi-importer")]
        if let Err(error) = model::inspect(&index, asset, &mut report) {
            return Err(error.with_context(report.diagnostics));
        }
        #[cfg(not(feature = "baozi-importer"))]
        {
            let mut diagnostic = Diagnostic::new(
                "nara.inspect.baozi_unavailable",
                DiagnosticSeverity::Info,
                "import",
                "Build nara with --features baozi-importer to inspect 3D model products.",
            )
            .at_path(asset.path());
            diagnostic.asset_id = Some(asset.id());
            report.diagnostics.push(diagnostic);
        }
    }
    if report.importer == nara_asset::HEIGHTFIELD_IMPORTER
        && let Err(error) = heightfield::inspect(&index, asset, &mut report)
    {
        return Err(error.with_context(report.diagnostics));
    }
    report.ok = diagnostics_ok(&report.diagnostics);
    Ok(report)
}

#[cfg(feature = "replay")]
pub(super) fn resolve_shot_scene(
    project_dir: &Path,
    manifest: &ProjectManifest,
    selector: Option<&str>,
    standalone_archive: bool,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<AssetId, InspectError> {
    let configured;
    let selector =
        match selector {
            Some(selector) => selector,
            None => {
                configured = entry_scene(manifest).ok_or_else(|| Diagnostic::error(
                "nara.shot.scene_selection",
                "shot",
                "No entry scene is configured in nara.toml. Provide --scene <path|uuid>",
            ))?.to_string();
                &configured
            }
        };
    if standalone_archive && let Ok(id) = selector.parse() {
        return Ok(id);
    }
    let inspection = Inspection::scan(project_dir, manifest)?;
    let asset = inspection.resolve_scoped(selector)?;
    diagnostics.extend(inspection.path_diagnostics(asset.record().path()));
    Ok(inspection.select_scene_product(asset)?.source_id())
}

fn entry_scene(manifest: &ProjectManifest) -> Option<&DeliveryAsset> {
    manifest.delivery.as_ref()?.entry_scene()
}
