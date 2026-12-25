use std::{collections::BTreeMap, path::Path};

use nara_core::{Aabb3d, Affine2, Affine3A, AssetId, DocumentId, EntityUuid, Vec2};
use nara_reflect::{ComponentTypeId, Schema};
use nara_render_data::{Mesh2dSource, MultiMesh2d};
use nara_render_data_3d::MultiMesh3d;
use nara_scene::{
    authoring::{SceneEntity, SpatialSnapshotEntity, SpatialUnresolvedPrefab},
    components::{
        CameraKind, CameraSource, Mesh3d, ModelScene3dSource, SpriteSource, TilemapSource,
    },
    spatial::RenderOrder2d,
};
use serde::Serialize;

use super::{
    super::{INSPECT_SCHEMA_VERSION, diagnostics_ok},
    Diagnostic, DiagnosticSeverity, InspectError, SpatialScene,
    collision::{
        MeshSources, SpatialFrame, gather_2d, gather_3d, has_2d_geometry, has_3d_geometry,
        model_frames, world_frames,
    },
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SpatialCoordinateSystem {
    RightHandedYUp,
    RightHandedXy,
}

#[derive(Debug, Serialize)]
pub struct SpatialDigestInspection {
    pub schema_version: u32,
    pub snapshot_version: u32,
    pub ok: bool,
    pub asset_id: AssetId,
    pub path: String,
    pub document_id: DocumentId,
    /// Uses the 3D convention for mixed scenes and describes planar rows in the XY plane.
    pub coord_system: SpatialCoordinateSystem,
    pub unit_scale_meters: f32,
    pub scene_rev: String,
    pub entities: Vec<SpatialDigestEntity>,
    pub spatial_read_revs: BTreeMap<EntityUuid, String>,
    pub unresolved_prefabs: Vec<SpatialUnresolvedPrefab>,
    pub diagnostics: Vec<Diagnostic>,
}

#[derive(Debug, Serialize)]
pub struct SpatialDigestEntity {
    #[serde(flatten)]
    pub spatial: SpatialSnapshotEntity,
    /// Prefab-local entity IDs from the source mount to this expanded row.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prefab_child_path: Option<Vec<EntityUuid>>,
    /// World XY bounds of authored sprites, tile grids, and known solid collision shapes.
    pub bounds_hint_2d: Option<SpatialBoundsHint<[f32; 2]>>,
    /// World XYZ bounds of known rest-pose meshes, visible mesh instances, and solid collision shapes.
    pub bounds_hint_3d: Option<SpatialBoundsHint<[f32; 3]>>,
}

#[derive(Debug, Serialize)]
pub struct SpatialBoundsHint<V> {
    pub min: V,
    pub max: V,
}

/// Inspects the expanded scene using the same document, entity, and read revisions as the editor.
pub fn inspect_spatial_digest(
    project_dir: &Path,
    scene: Option<&str>,
) -> Result<SpatialDigestInspection, InspectError> {
    digest_interruptible(project_dir, scene, &mut || false)
}

pub(in crate::workflow) fn digest_interruptible(
    project_dir: &Path,
    scene: Option<&str>,
    stop: &mut dyn FnMut() -> bool,
) -> Result<SpatialDigestInspection, InspectError> {
    let context = super::InspectionContext::open(project_dir)?;
    let mut scene = SpatialScene::required(&context, scene, stop)?;
    let mut diagnostics = std::mem::take(&mut scene.diagnostics);
    diagnostics.extend(scene.asset_dependency_diagnostics());
    let frames = world_frames(&scene);
    let mut meshes = MeshSources::new(scene.index);
    let mut planar = gather_2d(&scene, &frames, &mut diagnostics);
    let mut solid = gather_3d(&scene, &frames, &mut meshes, &mut diagnostics);
    let mut bounds_2d = BTreeMap::new();
    let mut bounds_3d = BTreeMap::new();
    let mut has_3d = false;
    let mut has_2d = false;
    for row in &scene.document().entities {
        let projected = scene.snapshot.entity(row.id);
        let mut planar_bounds = None;
        let mut solid_bounds = None;
        if let Some(frame) = frames.get(&row.id).copied().flatten() {
            planar_bounds = planar_render_bounds(&scene, row, frame.planar(), &mut diagnostics);
            solid_bounds = solid_render_bounds(&scene, row, frame, &mut meshes, &mut diagnostics);
        }
        for collider in planar
            .moving
            .remove(&row.id)
            .map(|(collider, _)| collider)
            .into_iter()
            .chain(planar.statics.remove(&row.id).into_iter().flatten())
        {
            let bounds = collider.compute_aabb();
            include(
                &mut planar_bounds,
                bounds.mins.to_array(),
                bounds.maxs.to_array(),
            );
        }
        for collider in solid
            .moving
            .remove(&row.id)
            .map(|(collider, _)| collider)
            .into_iter()
            .chain(solid.statics.remove(&row.id).into_iter().flatten())
        {
            let bounds = collider.compute_aabb();
            include(
                &mut solid_bounds,
                bounds.mins.to_array(),
                bounds.maxs.to_array(),
            );
        }
        let pipeline = row
            .typed::<CameraSource>()
            .ok()
            .flatten()
            .map(|source| source.pipeline);
        has_2d |= pipeline == Some(CameraKind::Flat2d)
            || has_2d_geometry(row)
            || projected.is_some_and(|row| {
                row.component_types.iter().any(|id| {
                    matches!(
                        id.as_str(),
                        RenderOrder2d::COMPONENT_ID
                            | SpriteSource::COMPONENT_ID
                            | Mesh2dSource::COMPONENT_ID
                            | MultiMesh2d::COMPONENT_ID
                    )
                })
            });
        has_3d |= pipeline == Some(CameraKind::Pbr3d)
            || has_3d_geometry(row)
            || projected.is_some_and(|row| {
                row.component_types.iter().any(|id| {
                    matches!(
                        id.as_str(),
                        Mesh3d::COMPONENT_ID | MultiMesh3d::COMPONENT_ID
                    )
                })
            });
        if let Some(bounds) = planar_bounds {
            bounds_2d.insert(row.id, bounds);
        }
        if let Some(bounds) = solid_bounds {
            bounds_3d.insert(row.id, bounds);
        }
    }
    let spatial_read_revs = scene
        .snapshot
        .spatial_read_revs(scene.snapshot.entities.iter().map(|row| row.entity));
    let provenance = scene.expanded.as_ref().map(|expanded| &expanded.provenance);
    let entities = scene
        .snapshot
        .entities
        .into_iter()
        .map(|spatial| {
            let entity = spatial.entity;
            SpatialDigestEntity {
                spatial,
                prefab_child_path: provenance
                    .and_then(|origins| origins.get(&entity))
                    .map(|origin| origin.child_path.clone()),
                bounds_hint_2d: bounds_2d.remove(&entity),
                bounds_hint_3d: bounds_3d.remove(&entity),
            }
        })
        .collect();
    diagnostics.sort_unstable();
    diagnostics.dedup();
    Ok(SpatialDigestInspection {
        schema_version: INSPECT_SCHEMA_VERSION,
        snapshot_version: scene.snapshot.snapshot_version,
        ok: diagnostics_ok(&diagnostics),
        asset_id: scene.asset_id,
        path: scene.path,
        document_id: scene.snapshot.document_id,
        coord_system: if has_2d && !has_3d {
            SpatialCoordinateSystem::RightHandedXy
        } else {
            SpatialCoordinateSystem::RightHandedYUp
        },
        unit_scale_meters: 1.0,
        scene_rev: scene.snapshot.base_scene_rev,
        entities,
        spatial_read_revs,
        unresolved_prefabs: scene.snapshot.unresolved_prefabs,
        diagnostics,
    })
}

fn include<const N: usize>(
    bounds: &mut Option<SpatialBoundsHint<[f32; N]>>,
    min: [f32; N],
    max: [f32; N],
) {
    if let Some(bounds) = bounds {
        for axis in 0..N {
            bounds.min[axis] = bounds.min[axis].min(min[axis]);
            bounds.max[axis] = bounds.max[axis].max(max[axis]);
        }
    } else {
        *bounds = Some(SpatialBoundsHint { min, max });
    }
}

fn planar_render_bounds(
    scene: &SpatialScene,
    row: &SceneEntity,
    frame: Affine2,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<SpatialBoundsHint<[f32; 2]>> {
    let mut bounds = None;
    if let Some(sprite) = row.typed::<SpriteSource>().ok().flatten() {
        let half = sprite.size.abs() * 0.5;
        include_planar::<SpriteSource>(scene, row.id, diagnostics, &mut bounds, frame, -half, half);
    }
    if let Some(map) = row.typed::<TilemapSource>().ok().flatten()
        && map.validate().is_ok()
        && map.width != 0
        && map.height != 0
    {
        let origin = Vec2::new(map.origin_x as f32, map.origin_y as f32);
        let end = origin + Vec2::new(map.width as f32, map.height as f32);
        include_planar::<TilemapSource>(
            scene,
            row.id,
            diagnostics,
            &mut bounds,
            frame,
            origin * map.tile_size,
            end * map.tile_size,
        );
    }
    bounds
}

fn include_planar<T: Schema>(
    scene: &SpatialScene,
    entity: EntityUuid,
    diagnostics: &mut Vec<Diagnostic>,
    bounds: &mut Option<SpatialBoundsHint<[f32; 2]>>,
    frame: Affine2,
    min: Vec2,
    max: Vec2,
) {
    let points = [min, Vec2::new(min.x, max.y), Vec2::new(max.x, min.y), max]
        .map(|point| frame.transform_point2(point));
    if points.iter().all(|point| point.is_finite()) {
        let min = points.into_iter().reduce(Vec2::min).unwrap_or_default();
        let max = points.into_iter().reduce(Vec2::max).unwrap_or_default();
        include(bounds, min.to_array(), max.to_array());
    } else {
        bounds_diagnostic::<T>(
            scene,
            entity,
            diagnostics,
            "World bounds are outside the finite coordinate range.",
        );
    }
}

fn solid_render_bounds(
    scene: &SpatialScene,
    row: &SceneEntity,
    frame: SpatialFrame,
    meshes: &mut MeshSources<'_>,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<SpatialBoundsHint<[f32; 3]>> {
    let mut bounds = None;
    if let Some(source) = row
        .typed::<Mesh3d>()
        .ok()
        .flatten()
        .and_then(|mesh| mesh.0.product_ref())
    {
        match meshes
            .mesh(source)
            .map_err(|error| error.to_string())
            .and_then(|mesh| transformed_bounds(mesh.bounds(), frame.affine))
        {
            Ok(mesh) => include(&mut bounds, mesh.min().to_array(), mesh.max().to_array()),
            Err(error) => bounds_diagnostic::<Mesh3d>(scene, row.id, diagnostics, error),
        }
    }
    if let Some(multi) = row.typed::<MultiMesh3d>().ok().flatten() {
        let instances = multi.visible_instances();
        let mesh_bounds = multi
            .mesh
            .product_ref()
            .filter(|_| instances.iter().any(|instance| instance.bounds.is_none()))
            .and_then(|source| match meshes.mesh(source) {
                Ok(mesh) => Some(mesh.bounds()),
                Err(error) => {
                    bounds_diagnostic::<MultiMesh3d>(scene, row.id, diagnostics, error.to_string());
                    None
                }
            });
        let mut transform_error = None;
        for instance in instances {
            let Some(local_bounds) = instance.bounds.or(mesh_bounds) else {
                continue;
            };
            match transformed_bounds(local_bounds, frame.affine * instance.transform) {
                Ok(world) => include(&mut bounds, world.min().to_array(), world.max().to_array()),
                Err(error) => transform_error = Some(error),
            }
        }
        if let Some(error) = transform_error {
            bounds_diagnostic::<MultiMesh3d>(scene, row.id, diagnostics, error);
        }
    }
    if let Some(source) = row.typed::<ModelScene3dSource>().ok().flatten() {
        let parts = meshes
            .model(source.model)
            .map_err(|error| error.to_string())
            .and_then(|model| {
                let frames = model_frames(&model, frame)
                    .ok_or_else(|| "Cannot resolve model bounds transforms.".to_owned())?;
                for (node, frame) in model.nodes().iter().zip(frames) {
                    for primitive in &node.primitives {
                        let mesh = meshes
                            .mesh(primitive.mesh)
                            .map_err(|error| error.to_string())?;
                        let mesh = transformed_bounds(mesh.bounds(), frame.affine)?;
                        include(&mut bounds, mesh.min().to_array(), mesh.max().to_array());
                    }
                }
                Ok(())
            });
        if let Err(error) = parts {
            bounds_diagnostic::<ModelScene3dSource>(scene, row.id, diagnostics, error);
        }
    }
    bounds
}

fn transformed_bounds(bounds: Aabb3d, transform: Affine3A) -> Result<Aabb3d, String> {
    bounds
        .transformed(transform)
        .ok_or_else(|| "World bounds are outside the finite coordinate range.".into())
}

fn bounds_diagnostic<T: Schema>(
    scene: &SpatialScene,
    entity: EntityUuid,
    diagnostics: &mut Vec<Diagnostic>,
    message: impl Into<String>,
) {
    let mut diagnostic = scene.diagnostic(
        "nara.spatial.bounds_unavailable",
        DiagnosticSeverity::Warning,
        message,
        Some(entity),
    );
    diagnostic.component_id = Some(ComponentTypeId::new(T::COMPONENT_ID));
    diagnostics.push(diagnostic);
}
