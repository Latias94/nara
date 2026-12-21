use std::{collections::BTreeMap, path::Path};

use nara_core::{AssetId, DocumentId};
use nara_physics2d::stateless::StaticShapeContacts;
use serde::Serialize;

use super::{
    super::{INSPECT_SCHEMA_VERSION, diagnostics_ok},
    Diagnostic, DiagnosticSeverity, InspectError, InspectionContext, SpatialScene,
    collision::{
        Geometry, MeshSources, PENETRATION_EPSILON, SUPPORT_GAP, gather_2d, gather_3d,
        query_filter, world_frames,
    },
    navigation, no_scene,
};

#[derive(Debug, Serialize)]
pub struct StaticSpatialVerification {
    pub schema_version: u32,
    pub ok: bool,
    pub asset_id: Option<AssetId>,
    pub document_id: Option<DocumentId>,
    pub verified_scene_rev: Option<String>,
    /// Number of authored gravity-driven bodies without support within 0.05 m.
    /// Absent when the placement check could not cover the scene's collision geometry.
    pub floating_count: Option<u32>,
    /// Number of authored moving bodies penetrating a solid static by more than 0.001 m.
    /// Absent when the placement check could not cover the scene's collision geometry.
    pub penetration_count: Option<u32>,
    /// Whether all associated recipes were verified and every mesh is fully reachable.
    pub navmesh_reachable: Option<bool>,
    /// Per recipe, whether triangle zero reaches every walkable triangle. Null means unknown.
    pub navmesh_reachability: BTreeMap<AssetId, Option<bool>>,
    /// BLAKE3 of the external recipe and collision mesh source bytes read for this scene.
    pub external_asset_digests: BTreeMap<AssetId, String>,
    pub diagnostics: Vec<Diagnostic>,
}

/// Checks authored initial placement and navigation using the same scene projection as inspect.
/// Checks raw authored geometry under default gravity. Runtime dynamics, collision layers,
/// character-specific one-way rules, and game-owned geometry require a gameplay probe.
pub fn verify_static_spatial(
    project_dir: &Path,
    scene: Option<&str>,
) -> Result<StaticSpatialVerification, InspectError> {
    let context = InspectionContext::open(project_dir)?;
    verify_static_spatial_with_context(&context, scene, &mut || false)
}

pub(in crate::workflow) fn verify_static_spatial_with_context(
    context: &InspectionContext,
    scene: Option<&str>,
    stop: &mut dyn FnMut() -> bool,
) -> Result<StaticSpatialVerification, InspectError> {
    let Some(mut scene) = SpatialScene::open(context, scene, stop)? else {
        return Ok(StaticSpatialVerification {
            schema_version: INSPECT_SCHEMA_VERSION,
            ok: true,
            asset_id: None,
            document_id: None,
            verified_scene_rev: None,
            floating_count: None,
            penetration_count: None,
            navmesh_reachable: None,
            navmesh_reachability: BTreeMap::new(),
            external_asset_digests: BTreeMap::new(),
            diagnostics: vec![no_scene(DiagnosticSeverity::Info)],
        });
    };
    let mut diagnostics = std::mem::take(&mut scene.diagnostics);
    diagnostics.extend(scene.asset_dependency_diagnostics());
    let frames = world_frames(&scene);
    let planar = gather_2d(&scene, &frames, &mut diagnostics);
    let mut meshes = MeshSources::new(scene.index);
    let solid = gather_3d(&scene, &frames, &mut meshes, &mut diagnostics);
    let planar_world =
        nara_physics2d::stateless::StaticCollisionScene::with_ids(planar.static_parts().inputs());
    let solid_world =
        nara_physics3d::stateless::StaticCollisionScene::with_ids(solid.static_parts().inputs());
    let placements = [
        verify_placement(
            &scene,
            &planar,
            &mut diagnostics,
            |collider, gap| {
                planar_world
                    .as_ref()
                    .map_err(|error| error.to_string())?
                    .shape_contacts(
                        collider.shape(),
                        *collider.position(),
                        gap,
                        query_filter(&[]),
                    )
                    .map_err(|error| error.to_string())
            },
            |normal| normal.y,
        ),
        verify_placement(
            &scene,
            &solid,
            &mut diagnostics,
            |collider, gap| {
                solid_world
                    .as_ref()
                    .map_err(|error| error.to_string())?
                    .shape_contacts(
                        collider.shape(),
                        *collider.position(),
                        gap,
                        query_filter(&[]),
                    )
                    .map_err(|error| error.to_string())
            },
            |normal| normal.y,
        ),
    ];
    let floating_count = complete_count(&placements, |placement| placement.floating_count);
    let penetration_count = complete_count(&placements, |placement| placement.penetration_count);
    if floating_count.is_none() || penetration_count.is_none() {
        diagnostics.push(scene.diagnostic(
            "nara.spatial.placement_unknown",
            DiagnosticSeverity::Info,
            "Placement coverage is incomplete or no solid static geometry is available.",
            None,
        ));
    }
    let mut external_asset_digests = BTreeMap::new();
    let navmesh_reachability = navigation::verify(
        &scene,
        &mut meshes,
        &mut external_asset_digests,
        &mut diagnostics,
    );
    external_asset_digests.extend(meshes.into_digests());
    let navmesh_reachable = if navmesh_reachability
        .values()
        .any(|result| *result == Some(false))
    {
        Some(false)
    } else if !navmesh_reachability.is_empty()
        && navmesh_reachability
            .values()
            .all(|result| *result == Some(true))
    {
        Some(true)
    } else {
        None
    };
    diagnostics.sort_unstable();
    diagnostics.dedup();
    Ok(StaticSpatialVerification {
        schema_version: INSPECT_SCHEMA_VERSION,
        ok: diagnostics_ok(&diagnostics),
        asset_id: Some(scene.asset_id),
        document_id: Some(scene.snapshot.document_id),
        verified_scene_rev: scene
            .expanded
            .is_some()
            .then_some(scene.snapshot.base_scene_rev),
        floating_count,
        penetration_count,
        navmesh_reachable,
        navmesh_reachability,
        external_asset_digests,
        diagnostics,
    })
}

struct Placement {
    floating_count: Option<u32>,
    penetration_count: Option<u32>,
}

fn complete_count(
    placements: &[Option<Placement>],
    metric: impl Fn(&Placement) -> Option<u32>,
) -> Option<u32> {
    let mut applicable = placements.iter().flatten().peekable();
    applicable.peek()?;
    applicable.map(metric).sum()
}

fn verify_placement<C, V>(
    scene: &SpatialScene,
    geometry: &Geometry<C>,
    diagnostics: &mut Vec<Diagnostic>,
    query: impl Fn(&C, f32) -> Result<StaticShapeContacts<V>, String>,
    vertical_normal: impl Fn(V) -> f32,
) -> Option<Placement> {
    if geometry.statics.is_empty()
        && geometry.moving.is_empty()
        && !geometry.missing_static
        && !geometry.missing_moving
    {
        return None;
    }
    let has_static = !geometry.statics.is_empty();
    let mut floating_complete = has_static && !geometry.missing_static && !geometry.missing_moving;
    let mut penetration_complete = floating_complete;
    let mut floating_count = 0;
    let mut penetration_count = 0;
    for (&entity, (collider, gravity)) in &geometry.moving {
        if !has_static {
            break;
        }
        let gap = if *gravity == 0.0 { 0.0 } else { SUPPORT_GAP };
        let contacts = match query(collider, gap) {
            Ok(contacts) => contacts,
            Err(error) => {
                diagnostics.push(scene.diagnostic(
                    "nara.spatial.placement_query",
                    DiagnosticSeverity::Error,
                    error,
                    Some(entity),
                ));
                penetration_complete = false;
                floating_complete &= *gravity == 0.0;
                continue;
            }
        };
        let complete = contacts.unsupported_ids.is_empty();
        penetration_complete &= complete;
        floating_complete &= complete || *gravity == 0.0;
        if let Some(contact) = contacts
            .contacts
            .iter()
            .max_by(|first, second| {
                first
                    .penetration_depth
                    .total_cmp(&second.penetration_depth)
                    .then_with(|| second.id.cmp(&first.id))
            })
            .filter(|contact| contact.penetration_depth > PENETRATION_EPSILON)
        {
            penetration_count += 1;
            diagnostics.push(scene.diagnostic(
                "nara.spatial.penetration",
                DiagnosticSeverity::Error,
                format!(
                    "Authored body penetrates solid static geometry by {:.4} m.",
                    contact.penetration_depth
                ),
                Some(entity),
            ));
        }
        if complete
            && !geometry.missing_static
            && *gravity != 0.0
            && !contacts
                .contacts
                .into_iter()
                .any(|contact| vertical_normal(contact.normal) * gravity.signum() >= 0.5)
        {
            floating_count += 1;
            diagnostics.push(scene.diagnostic(
                "nara.spatial.floating",
                DiagnosticSeverity::Error,
                format!("Authored gravity-driven body has no support within {SUPPORT_GAP} m in the direction of gravity."),
                Some(entity),
            ));
        }
    }
    Some(Placement {
        floating_count: floating_complete.then_some(floating_count),
        penetration_count: penetration_complete.then_some(penetration_count),
    })
}
