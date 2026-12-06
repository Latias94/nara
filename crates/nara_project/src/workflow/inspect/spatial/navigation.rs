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
    _spec: &SpatialQuerySpec,
    diagnostics: &mut Vec<Diagnostic>,
) -> SpatialQueryResult {
    diagnostics.push(feature_diagnostic(scene));
    SpatialQueryResult::Unknown {
        reason: SpatialUnknownReason::NavmeshUnavailable,
    }
}

#[cfg(not(feature = "delivery"))]
pub(super) fn verify(scene: &SpatialScene, diagnostics: &mut Vec<Diagnostic>) -> Option<bool> {
    diagnostics.push(feature_diagnostic(scene));
    None
}

#[cfg(feature = "delivery")]
mod available {
    use std::{collections::BTreeSet, sync::Arc};

    use nara_asset::{AssetPathScope, ImportContext, NAV_MESH_IMPORTER};
    use nara_core::{AssetId, Vec3};
    use nara_nav::{
        NavMeshQuery, NavRaycastOutcome, NavReachability,
        bake::{MAX_NAV_RECIPE_SOURCE_BYTES, bake_recipe_with_scene_overrides},
    };

    use super::{
        super::{
            super::IndexedAsset,
            query::{SpatialNavLink, SpatialNavRaycast, SpatialReachability},
            unique_scene,
        },
        Diagnostic, DiagnosticSeverity, SpatialQueryResult, SpatialQuerySpec, SpatialScene,
        SpatialUnknownReason,
    };

    pub(in super::super) fn query(
        scene: &SpatialScene,
        spec: &SpatialQuerySpec,
        diagnostics: &mut Vec<Diagnostic>,
    ) -> SpatialQueryResult {
        let selector = match spec {
            SpatialQuerySpec::NavPath { navmesh, .. }
            | SpatialQuerySpec::NavReachability { navmesh, .. }
            | SpatialQuerySpec::NavRaycast { navmesh, .. } => navmesh.as_deref(),
            _ => None,
        };
        let Some((navmesh, query)) = load(scene, selector, diagnostics) else {
            return SpatialQueryResult::Unknown {
                reason: SpatialUnknownReason::NavmeshUnavailable,
            };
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
                        NavRaycastOutcome::NoSurface => SpatialNavRaycast::NoSurface,
                        NavRaycastOutcome::Clear => SpatialNavRaycast::Clear,
                        NavRaycastOutcome::Hit(hit) => SpatialNavRaycast::Hit {
                            point: hit.point.to_array(),
                            t: hit.t,
                            triangle: hit.triangle,
                        },
                    };
                SpatialQueryResult::NavRaycast { navmesh, outcome }
            }
            _ => SpatialQueryResult::Unknown {
                reason: SpatialUnknownReason::NavmeshUnavailable,
            },
        }
    }

    pub(in super::super) fn verify(
        scene: &SpatialScene,
        diagnostics: &mut Vec<Diagnostic>,
    ) -> Option<bool> {
        let (asset_id, query) = load(scene, None, diagnostics)?;
        match query.first_unreachable_triangle(0) {
            Ok(None) => Some(true),
            Ok(Some(triangle)) => {
                let mut diagnostic = scene.diagnostic(
                    "nara.spatial.navmesh_unreachable",
                    DiagnosticSeverity::Error,
                    format!(
                        "Navmesh {asset_id} has no route from triangle 0 to triangle {triangle}."
                    ),
                    None,
                );
                diagnostic.product_ref = Some(nara_asset::AssetProductRef::primary(asset_id));
                diagnostics.push(diagnostic);
                Some(false)
            }
            Err(error) => {
                diagnostics.push(scene.diagnostic(
                    "nara.spatial.navmesh_invalid",
                    DiagnosticSeverity::Error,
                    error.to_string(),
                    None,
                ));
                None
            }
        }
    }

    fn load(
        scene: &SpatialScene,
        selector: Option<&str>,
        diagnostics: &mut Vec<Diagnostic>,
    ) -> Option<(AssetId, NavMeshQuery)> {
        let result = if let Some(selector) = selector {
            scene.index.resolve_scoped(selector).map(Some)
        } else {
            pick_asset(scene)
        };
        let asset = match result {
            Ok(Some(asset)) => asset,
            Ok(None) => {
                diagnostics.push(scene.diagnostic(
                    "nara.spatial.navmesh_unavailable",
                    DiagnosticSeverity::Info,
                    "No navigation recipe is associated with this scene.",
                    None,
                ));
                return None;
            }
            Err(error) => {
                diagnostics.extend_from_slice(error.diagnostics());
                return None;
            }
        };
        if asset.meta.importer() != NAV_MESH_IMPORTER {
            diagnostics.push(asset.locate(Diagnostic::error(
                "nara.spatial.navmesh_wrong_importer",
                "spatial",
                "Select an asset with the navigation mesh importer.",
            )));
            return None;
        }
        let source = scene.index.source();
        let bytes = match asset.read(&source, MAX_NAV_RECIPE_SOURCE_BYTES as u64) {
            Ok(bytes) => bytes,
            Err(error) => {
                diagnostics.push(asset.locate(Diagnostic::error(
                    "nara.spatial.navmesh_read",
                    "spatial",
                    error.to_string(),
                )));
                return None;
            }
        };
        let scope = AssetPathScope::under(scene.index.asset_root.clone());
        let context =
            ImportContext::new(asset.meta, "host").with_project_source(&source, scope.clone());
        let relative = scene
            .index
            .record_for_id(scene.asset_id)
            .and_then(|record| scope.relative_path(record.path()));
        let overrides = relative.map(|relative| [(relative, scene.document())]);
        let result = bake_recipe_with_scene_overrides(
            &bytes,
            &context,
            overrides.as_ref().map_or(&[][..], |items| &items[..]),
        )
        .map_err(|error| error.to_string())
        .and_then(|asset| NavMeshQuery::new(Arc::new(asset)).map_err(|error| error.to_string()));
        match result {
            Ok(query) => Some((asset.id, query)),
            Err(error) => {
                diagnostics.push(asset.locate(Diagnostic::error(
                    "nara.spatial.navmesh_invalid",
                    "spatial",
                    error,
                )));
                None
            }
        }
    }

    fn pick_asset(
        scene: &SpatialScene,
    ) -> Result<Option<IndexedAsset<'_>>, super::super::super::InspectError> {
        let nav_at = |id| {
            scene
                .index
                .record_for_id(id)
                .and_then(|row| scene.index.indexed_asset(row))
                .filter(|asset| asset.meta.importer() == NAV_MESH_IMPORTER)
        };
        let declared: BTreeSet<_> = scene
            .asset_hints()
            .map(|(id, _)| id)
            .filter(|&id| nav_at(id).is_some())
            .collect();
        if !declared.is_empty() {
            return unique(scene, declared.into_iter().filter_map(nav_at));
        }
        if let Some(delivery) = &scene.manifest.delivery
            && delivery.scenes.as_slice() == [scene.asset_id]
        {
            let ids: BTreeSet<_> = delivery.assets.iter().copied().collect();
            let mut entries = ids.into_iter().filter_map(nav_at).peekable();
            if entries.peek().is_some() {
                return unique(scene, entries);
            }
        }
        if unique_scene(&scene.index) == Some(scene.asset_id) {
            return unique(
                scene,
                scene
                    .index
                    .scan
                    .database
                    .records()
                    .filter_map(|row| scene.index.indexed_asset(row))
                    .filter(|asset| asset.meta.importer() == NAV_MESH_IMPORTER),
            );
        }
        Ok(None)
    }

    fn unique<'a>(
        scene: &SpatialScene,
        mut assets: impl Iterator<Item = IndexedAsset<'a>>,
    ) -> Result<Option<IndexedAsset<'a>>, super::super::super::InspectError> {
        let first = assets.next();
        if assets.next().is_some() {
            return Err(scene.diagnostic("nara.spatial.navmesh_ambiguous", DiagnosticSeverity::Warning,
                "Multiple navigation recipes match this scene. Supply a navmesh path or UUID in the query.", None).into());
        }
        Ok(first)
    }
}
