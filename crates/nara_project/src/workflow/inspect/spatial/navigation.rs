use std::collections::BTreeMap;

use nara_core::AssetId;

#[cfg(not(feature = "delivery"))]
use super::collision::MeshSources;
use super::{
    Diagnostic, DiagnosticSeverity, SpatialScene,
    query::{SpatialQueryResult, SpatialQuerySpec, SpatialUnknownReason},
};

#[cfg(feature = "delivery")]
pub(super) use available::{query, verify};

#[cfg(not(feature = "delivery"))]
fn feature_diagnostic(scene: &SpatialScene) -> Diagnostic {
    scene.diagnostic(
        "nara.spatial.navmesh_unavailable",
        DiagnosticSeverity::Info,
        "Build with the delivery feature to bake and query authored navigation meshes.",
        None,
    )
}

#[cfg(not(feature = "delivery"))]
pub(super) fn query(
    scene: &SpatialScene,
    _meshes: &mut MeshSources<'_>,
    _spec: &SpatialQuerySpec,
    _digests: &mut BTreeMap<AssetId, String>,
    diagnostics: &mut Vec<Diagnostic>,
) -> SpatialQueryResult {
    diagnostics.push(feature_diagnostic(scene));
    SpatialQueryResult::Unknown {
        reason: SpatialUnknownReason::NavmeshUnavailable,
    }
}

#[cfg(not(feature = "delivery"))]
pub(super) fn verify(
    scene: &SpatialScene,
    _meshes: &mut MeshSources<'_>,
    _digests: &mut BTreeMap<AssetId, String>,
    diagnostics: &mut Vec<Diagnostic>,
) -> BTreeMap<AssetId, Option<bool>> {
    diagnostics.push(feature_diagnostic(scene));
    BTreeMap::new()
}

#[cfg(feature = "delivery")]
mod available {
    use std::sync::Arc;

    use nara_asset::{AssetPathScope, ImportContext, NAV_MESH_3D_IMPORTER};
    use nara_core::Vec3;
    use nara_nav::{NavMesh3dQuery, NavRaycastOutcome3d, NavReachability};
    use nara_nav_bake::{
        MAX_NAV_RECIPE_SOURCE_BYTES, bake_recipe_with_scene_overrides_and_resolver,
    };

    use super::{
        super::{
            super::IndexedAsset,
            collision::MeshSources,
            query::{SpatialNavLink, SpatialNavRaycast, SpatialReachability},
            unique_scene,
        },
        AssetId, BTreeMap, Diagnostic, DiagnosticSeverity, SpatialQueryResult, SpatialQuerySpec,
        SpatialScene, SpatialUnknownReason,
    };
    use crate::workflow::diagnostics::import_tool_error;

    pub(in super::super) fn query(
        scene: &SpatialScene,
        meshes: &mut MeshSources<'_>,
        spec: &SpatialQuerySpec,
        digests: &mut BTreeMap<AssetId, String>,
        diagnostics: &mut Vec<Diagnostic>,
    ) -> SpatialQueryResult {
        let selector = match spec {
            SpatialQuerySpec::NavPath { navmesh, .. }
            | SpatialQuerySpec::NavReachability { navmesh, .. }
            | SpatialQuerySpec::NavRaycast { navmesh, .. } => navmesh.as_deref(),
            _ => None,
        };
        let selected = if let Some(selector) = selector {
            scene.index.resolve_scoped(selector).map(Some)
        } else {
            let mut assets = associated_assets(scene, false).into_iter();
            let first = assets.next();
            if assets.next().is_some() {
                Err(scene.diagnostic(
                    "nara.spatial.navmesh_ambiguous",
                    DiagnosticSeverity::Warning,
                    "Multiple navigation recipes match this scene. Supply a navmesh path or UUID in the query.",
                    None,
                ).into())
            } else {
                Ok(first)
            }
        };
        let unknown = SpatialQueryResult::Unknown {
            reason: SpatialUnknownReason::NavmeshUnavailable,
        };
        let asset = match selected {
            Ok(Some(asset)) => asset,
            Ok(None) => {
                diagnostics.push(no_recipe(scene));
                return unknown;
            }
            Err(error) => {
                diagnostics.extend_from_slice(error.diagnostics());
                return unknown;
            }
        };
        let navmesh = asset.id();
        let Some(query) = load(scene, meshes, &asset, digests, diagnostics) else {
            return unknown;
        };
        match spec {
            SpatialQuerySpec::NavPath {
                start,
                goal,
                max_snap_distance,
                ..
            }
            | SpatialQuerySpec::NavReachability {
                start,
                goal,
                max_snap_distance,
                ..
            } => {
                let (reachability, path) = match query.reachability(
                    Vec3::from_array(*start),
                    Vec3::from_array(*goal),
                    *max_snap_distance,
                ) {
                    NavReachability::Reachable(path) => {
                        (SpatialReachability::Reachable, Some(path))
                    }
                    NavReachability::Partial(path) => (SpatialReachability::Partial, Some(path)),
                    NavReachability::Unreachable => (SpatialReachability::Unreachable, None),
                    NavReachability::Unknown => (SpatialReachability::Unknown, None),
                };
                if matches!(spec, SpatialQuerySpec::NavReachability { .. }) {
                    return SpatialQueryResult::NavReachability {
                        navmesh,
                        reachability,
                    };
                }
                let (points, links) = path.map_or_else(Default::default, |path| {
                    (
                        path.points().iter().map(|point| point.to_array()).collect(),
                        path.links()
                            .iter()
                            .map(|link| SpatialNavLink {
                                tag: link.tag,
                                start_index: link.start_index,
                            })
                            .collect(),
                    )
                });
                SpatialQueryResult::NavPath {
                    navmesh,
                    reachability,
                    points,
                    links,
                }
            }
            SpatialQuerySpec::NavRaycast { start, end, .. } => {
                let outcome =
                    match query.raycast_outcome(Vec3::from_array(*start), Vec3::from_array(*end)) {
                        NavRaycastOutcome3d::NoSurface => SpatialNavRaycast::NoSurface,
                        NavRaycastOutcome3d::Clear => SpatialNavRaycast::Clear,
                        NavRaycastOutcome3d::Hit(hit) => SpatialNavRaycast::Hit {
                            point: hit.point.to_array(),
                            t: hit.t,
                            triangle: hit.triangle,
                        },
                    };
                SpatialQueryResult::NavRaycast { navmesh, outcome }
            }
            _ => unknown,
        }
    }

    pub(in super::super) fn verify(
        scene: &SpatialScene,
        meshes: &mut MeshSources<'_>,
        digests: &mut BTreeMap<AssetId, String>,
        diagnostics: &mut Vec<Diagnostic>,
    ) -> BTreeMap<AssetId, Option<bool>> {
        let assets = associated_assets(scene, true);
        if assets.is_empty() {
            diagnostics.push(no_recipe(scene));
        }
        let mut results = BTreeMap::new();
        for asset in assets {
            let reachability = load(scene, meshes, &asset, digests, diagnostics)
                .map(|query| query.first_unreachable_triangle(0));
            let reachable = match reachability {
                Some(Ok(None)) => Some(true),
                Some(Ok(Some(triangle))) => {
                    let mut diagnostic = recipe_error(
                        scene,
                        &asset,
                        "nara.spatial.navmesh_unreachable",
                        format!(
                            "Navmesh {} has no route from triangle 0 to triangle {triangle}.",
                            asset.id()
                        ),
                    );
                    diagnostic.product_ref = Some(nara_asset::AssetProductRef::primary(asset.id()));
                    diagnostics.push(diagnostic);
                    Some(false)
                }
                Some(Err(error)) => {
                    diagnostics.push(recipe_error(
                        scene,
                        &asset,
                        "nara.spatial.navmesh_invalid",
                        error.to_string(),
                    ));
                    None
                }
                None => None,
            };
            results.insert(asset.id(), reachable);
        }
        results
    }

    fn load(
        scene: &SpatialScene,
        meshes: &mut MeshSources<'_>,
        asset: &IndexedAsset<'_>,
        digests: &mut BTreeMap<AssetId, String>,
        diagnostics: &mut Vec<Diagnostic>,
    ) -> Option<NavMesh3dQuery> {
        if asset.meta().importer() != NAV_MESH_3D_IMPORTER {
            diagnostics.push(recipe_error(
                scene,
                asset,
                "nara.spatial.navmesh_wrong_importer",
                "Select an asset with the navigation mesh importer.",
            ));
            return None;
        }
        let source = scene.index.source();
        let bytes = match asset.read(&source, MAX_NAV_RECIPE_SOURCE_BYTES as u64) {
            Ok(bytes) => bytes,
            Err(error) => {
                diagnostics.push(recipe_error(
                    scene,
                    asset,
                    "nara.spatial.navmesh_read",
                    error.to_string(),
                ));
                return None;
            }
        };
        digests.insert(asset.id(), blake3::hash(&bytes).to_hex().to_string());
        let scope = AssetPathScope::under(scene.index.asset_root().clone());
        let context =
            ImportContext::new(asset.meta(), "host").with_project_source(&source, scope.clone());
        let relative = scene
            .index
            .record_for_id(scene.asset_id)
            .and_then(|record| scope.relative_path(record.path()));
        let overrides = relative.map(|relative| [(relative, scene.document())]);
        let result = bake_recipe_with_scene_overrides_and_resolver(
            &bytes,
            &context,
            overrides.as_ref().map_or(&[][..], |items| &items[..]),
            meshes,
        )
        .map_err(|error| {
            let code = if import_tool_error(&error) {
                "nara.spatial.navmesh_dependency_read"
            } else {
                "nara.spatial.navmesh_invalid"
            };
            (code, error.to_string())
        })
        .and_then(|asset| {
            NavMesh3dQuery::new(Arc::new(asset))
                .map_err(|error| ("nara.spatial.navmesh_invalid", error.to_string()))
        });
        match result {
            Ok(query) => Some(query),
            Err((code, error)) => {
                diagnostics.push(recipe_error(scene, asset, code, error));
                None
            }
        }
    }

    fn associated_assets<'a>(
        scene: &SpatialScene<'a>,
        include_delivery_with_scene_hints: bool,
    ) -> Vec<IndexedAsset<'a>> {
        let nav_at = |id| {
            scene
                .index
                .record_for_id(id)
                .and_then(|row| scene.index.indexed_asset(row))
                .filter(|asset| asset.meta().importer() == NAV_MESH_3D_IMPORTER)
        };
        let mut assets: Vec<_> = scene
            .asset_hints()
            .map(|(id, _)| id)
            .filter_map(nav_at)
            .collect();
        if (include_delivery_with_scene_hints || assets.is_empty())
            && let Some(delivery) = &scene.manifest.delivery
            && let [entry] = delivery.scenes.as_slice()
        {
            let scope = AssetPathScope::under(scene.index.asset_root().clone());
            let resolve = |field, asset| {
                nara_cook::project::resolve_delivery_asset(
                    &scene.index.scan_report().database,
                    &scope,
                    field,
                    asset,
                )
                .ok()
            };
            if resolve("scenes", entry) == Some(scene.asset_id) {
                assets.extend(
                    delivery
                        .assets
                        .iter()
                        .filter_map(|asset| resolve("assets", asset))
                        .filter_map(nav_at),
                );
                assets.extend(
                    delivery
                        .boot_assets
                        .iter()
                        .filter_map(|asset| resolve("boot_assets", asset))
                        .filter_map(nav_at),
                );
            }
        }
        if assets.is_empty() && unique_scene(scene.index) == Some(scene.asset_id) {
            assets.extend(
                scene
                    .index
                    .scan_report()
                    .database
                    .records()
                    .filter_map(|row| scene.index.indexed_asset(row))
                    .filter(|asset| asset.meta().importer() == NAV_MESH_3D_IMPORTER),
            );
        }
        assets.sort_unstable_by_key(|asset| asset.id());
        assets.dedup_by_key(|asset| asset.id());
        assets
    }

    fn no_recipe(scene: &SpatialScene) -> Diagnostic {
        scene.diagnostic(
            "nara.spatial.navmesh_unavailable",
            DiagnosticSeverity::Info,
            "No navigation recipe is associated with this scene.",
            None,
        )
    }

    fn recipe_error(
        scene: &SpatialScene,
        asset: &IndexedAsset<'_>,
        code: &str,
        message: impl Into<String>,
    ) -> Diagnostic {
        let mut diagnostic = asset.locate(Diagnostic::error(code, "spatial", message));
        diagnostic.document_id = Some(scene.snapshot.document_id);
        diagnostic.owner_ref = Some(nara_asset::AssetProductRef::primary(scene.asset_id));
        diagnostic.owner_path = Some(scene.path.clone());
        diagnostic
    }
}
