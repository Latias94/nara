use nara_asset::{AssetProductRef, SCENE_IMPORTER};
use nara_core::{AssetId, EntityUuid};
use nara_scene::authoring::{
    AuthoringSpatialSnapshot, SceneComponent, SceneDocument, SpatialUnresolvedPrefab,
    prefab::ExpandedScene,
};

use super::{
    Diagnostic, DiagnosticSeverity, InspectError, Inspection, InspectionContext, entry_scene,
    scene::{expand, read_scene_document},
};
#[cfg(feature = "delivery")]
use crate::ProjectManifest;

mod collision;
mod digest;
mod navigation;
mod query;
mod verify;

pub use digest::{
    SpatialBoundsHint, SpatialCoordinateSystem, SpatialDigestEntity, SpatialDigestInspection,
    inspect_spatial_digest,
};
pub use query::{
    SpatialContact, SpatialNavLink, SpatialNavRaycast, SpatialQueryInspection, SpatialQueryResult,
    SpatialQuerySpec, SpatialRayHit, SpatialReachability, SpatialUnknownReason,
    inspect_spatial_query, load_spatial_query_spec,
};
#[cfg(feature = "replay")]
pub(in crate::workflow) use verify::verify_static_spatial_with_context;
pub use verify::{StaticSpatialVerification, verify_static_spatial};
#[cfg(feature = "replay")]
pub(in crate::workflow) use {digest::digest_interruptible, query::query_interruptible};

struct SpatialScene<'a> {
    index: &'a Inspection,
    #[cfg(feature = "delivery")]
    manifest: &'a ProjectManifest,
    asset_id: AssetId,
    path: String,
    source: SceneDocument,
    expanded: Option<ExpandedScene>,
    snapshot: AuthoringSpatialSnapshot,
    diagnostics: Vec<Diagnostic>,
}

impl<'a> SpatialScene<'a> {
    fn open(
        context: &'a InspectionContext,
        selector: Option<&str>,
        stop: &mut dyn FnMut() -> bool,
    ) -> Result<Option<Self>, InspectError> {
        let manifest = context.session.manifest();
        let index = &context.index;
        let entry;
        let selector = match selector {
            Some(selector) => selector,
            None => {
                let Some(id) = entry_scene(manifest)
                    .map(ToString::to_string)
                    .or_else(|| unique_scene(index).map(|id| id.to_string()))
                else {
                    return Ok(None);
                };
                entry = id;
                &entry
            }
        };
        let selected = index.resolve_scene(selector)?;
        let asset = index.resolve_scoped(&selected.authored_asset.to_string())?;
        let mut diagnostics = index.path_diagnostics(asset.record().path());
        diagnostics.extend(context.schema_diagnostics.iter().cloned());
        let catalog = context.catalog.as_deref().map_err(|error| {
            error
                .clone()
                .at_asset(asset)
                .with_context(diagnostics.clone())
        })?;
        if let Err(error) = manifest.validate_bitmasks(catalog.components()) {
            diagnostics.push(
                Diagnostic::error("nara.schema.bitmask_labels", "schema", error.to_string())
                    .at_path("nara.toml"),
            );
        }
        let source = match read_scene_document(index, asset, catalog) {
            Ok(source) => source,
            Err(error) => return Err(error.with_context(diagnostics)),
        };
        let expanded = expand(index, asset, &source, catalog, &mut diagnostics, stop)?;
        let snapshot = expanded.as_ref().map_or_else(
            || AuthoringSpatialSnapshot::from_document_without_prefabs(source.id, &source, catalog),
            |expanded| {
                AuthoringSpatialSnapshot::from_expanded_with_source(
                    source.id, expanded, &source, catalog,
                )
            },
        );
        let asset_id = asset.id();
        let path = asset.path().to_owned();
        let mut scene = Self {
            index,
            #[cfg(feature = "delivery")]
            manifest,
            asset_id,
            path,
            source,
            expanded,
            snapshot,
            diagnostics,
        };
        scene.diagnostics.extend(scene.unresolved_diagnostics());
        Ok(Some(scene))
    }

    fn required(
        context: &'a InspectionContext,
        selector: Option<&str>,
        stop: &mut dyn FnMut() -> bool,
    ) -> Result<Self, InspectError> {
        Self::open(context, selector, stop)?
            .ok_or_else(|| no_scene(DiagnosticSeverity::Error).into())
    }

    fn document(&self) -> &SceneDocument {
        self.expanded
            .as_ref()
            .map_or(&self.source, |expanded| &expanded.document)
    }

    fn diagnostic(
        &self,
        code: &str,
        severity: DiagnosticSeverity,
        message: impl Into<String>,
        entity: Option<EntityUuid>,
    ) -> Diagnostic {
        let mut diagnostic =
            Diagnostic::new(code, severity, "spatial", message).at_path(&self.path);
        diagnostic.asset_id = Some(self.asset_id);
        diagnostic.document_id = Some(self.snapshot.document_id);
        diagnostic.entity_id = entity;
        diagnostic
    }

    fn unresolved_diagnostics(&self) -> Vec<Diagnostic> {
        let mut diagnostics = Vec::new();
        let deferred_notes: std::collections::BTreeSet<String> = self
            .snapshot
            .unresolved_prefabs
            .iter()
            .filter(|issue| matches!(issue, SpatialUnresolvedPrefab::DeferredOverride { .. }))
            .map(SpatialUnresolvedPrefab::describe)
            .collect();
        for entity in &self.snapshot.entities {
            for message in &entity.unresolved {
                if deferred_notes.contains(message) {
                    continue;
                }
                diagnostics.push(self.diagnostic(
                    "nara.spatial.unresolved",
                    DiagnosticSeverity::Error,
                    message,
                    Some(entity.entity),
                ));
            }
        }
        for unresolved in &self.snapshot.unresolved_prefabs {
            if let SpatialUnresolvedPrefab::DeferredOverride {
                instance,
                target,
                component,
                address,
            } = unresolved
            {
                let mut diagnostic = self.diagnostic(
                    "nara.spatial.deferred_override",
                    DiagnosticSeverity::Warning,
                    format!(
                        "prefab instance {instance} deferred {address:?} on {target} because schema for {component} is unavailable"
                    ),
                    Some(*target),
                );
                diagnostic.component_id = Some(component.clone());
                diagnostic.suggested_command = Some("nara inspect schema refresh --trusted".into());
                diagnostics.push(diagnostic);
            }
        }
        for row in &self.document().entities {
            for (component, record) in row.components.iter().chain(
                row.prefab
                    .iter()
                    .flat_map(|prefab| &prefab.added_components),
            ) {
                if let SceneComponent::Unknown(opaque) = record {
                    let mut diagnostic = self.diagnostic(
                        "nara.spatial.opaque_component", DiagnosticSeverity::Warning,
                        format!("schema for {component} v{} is unavailable. Its source value is preserved", opaque.version.get()),
                        Some(row.id),
                    );
                    diagnostic.component_id = Some(component.clone());
                    diagnostics.push(diagnostic);
                }
            }
        }
        diagnostics.sort_unstable();
        diagnostics.dedup();
        diagnostics
    }

    fn asset_dependency_diagnostics(&self) -> Vec<Diagnostic> {
        self.asset_hints()
            .filter(|(id, _)| {
                self.index
                    .record_for_id(*id)
                    .and_then(|record| self.index.indexed_asset(record))
                    .is_none()
            })
            .map(|(id, hint)| {
                let mut diagnostic = self.diagnostic(
                    "nara.spatial.unresolved_asset",
                    DiagnosticSeverity::Error,
                    format!("declared asset {id} at {hint:?} is unavailable"),
                    None,
                );
                diagnostic.owner_ref = Some(AssetProductRef::primary(self.asset_id));
                diagnostic.owner_path = Some(self.path.clone());
                diagnostic.asset_id = Some(id);
                diagnostic.path = Some(format!("{}/{hint}", self.index.asset_root()));
                diagnostic
            })
            .collect()
    }

    fn asset_hints(&self) -> impl Iterator<Item = (AssetId, &str)> {
        let flattened = self
            .expanded
            .iter()
            .flat_map(|expanded| &expanded.asset_hints);
        let direct = self
            .source
            .assets
            .values()
            .filter(|_| self.expanded.is_none());
        flattened
            .map(|(&id, hint)| (id, hint.as_str()))
            .chain(direct.map(|asset| (asset.id, asset.hint.as_str())))
    }
}

fn unique_scene(index: &Inspection) -> Option<AssetId> {
    let mut scenes = index
        .scan_report()
        .database
        .records()
        .filter_map(|row| index.indexed_asset(row))
        .filter(|asset| asset.meta().importer() == SCENE_IMPORTER);
    let scene = scenes.next()?;
    scenes.next().is_none().then_some(scene.id())
}

fn no_scene(severity: DiagnosticSeverity) -> Diagnostic {
    Diagnostic::new(
        "nara.spatial.scene_selection",
        severity,
        "spatial",
        "No configured entry or unique source scene is available. Supply a scene path or UUID.",
    )
}
