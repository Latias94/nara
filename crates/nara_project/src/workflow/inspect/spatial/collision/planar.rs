use std::collections::BTreeMap;

use nara_asset::{
    TILESET_IMPORTER,
    tilemap::{MAX_TILESET_SOURCE_BYTES, TileSetAsset},
};
use nara_core::{Affine2, EntityUuid, Vec2};
use nara_physics::{RigidBodyMode, parented_collider_rotation_2d};
use nara_physics2d::{
    Collider2d, GravityScale2d, PhysicsPose2d, RigidBody2d, Sensor2d, merge_solid_grid_rects,
    stateless::{rapier::prelude::Collider, shape_collider},
};
use nara_reflect::Schema;
use nara_scene::{
    authoring::SceneEntity,
    components::{ColliderGeometrySource, ColliderShapeSource, ColliderSource, TilemapSource},
    spatial::Transform2d,
};

use super::{Geometry, GeometryProblem, Motion, SpatialScene, has, typed, world_frames};
use crate::workflow::diagnostics::Diagnostic;

pub(in super::super) fn frames_2d(scene: &SpatialScene) -> BTreeMap<EntityUuid, Option<Affine2>> {
    world_frames(scene, Affine2::IDENTITY, |parent, row| {
        let affine = match row.local_transform_2d {
            Some(local) => parent * local.affine(),
            None if row
                .component_types
                .iter()
                .any(|id| id == Transform2d::COMPONENT_ID) =>
            {
                return None;
            }
            None => parent,
        };
        affine.is_finite().then_some(affine)
    })
}

pub(in super::super) fn has_2d_geometry(row: &SceneEntity) -> bool {
    has::<ColliderGeometrySource>(row)
        || has::<ColliderSource>(row)
        || has::<RigidBody2d>(row)
        || has::<TilemapSource>(row)
}

pub(in super::super) fn gather_2d(
    scene: &SpatialScene,
    diagnostics: &mut Vec<Diagnostic>,
) -> Geometry<Collider> {
    let frames = frames_2d(scene);
    let mut result = Geometry::new(
        scene,
        &[
            Transform2d::COMPONENT_ID,
            ColliderSource::COMPONENT_ID,
            ColliderGeometrySource::COMPONENT_ID,
            TilemapSource::COMPONENT_ID,
            RigidBody2d::COMPONENT_ID,
            GravityScale2d::COMPONENT_ID,
            Sensor2d::COMPONENT_ID,
        ],
    );
    for row in &scene.document().entities {
        let frame = frames.get(&row.id).copied().flatten();
        if has::<TilemapSource>(row) {
            let colliders = typed::<TilemapSource>(row).and_then(|map| {
                map.map_or_else(|| Ok(Vec::new()), |map| tile_colliders(scene, &map, frame))
            });
            result.generated(scene, diagnostics, row.id, colliders);
        }
        if !(has::<ColliderGeometrySource>(row)
            || has::<ColliderSource>(row)
            || has::<RigidBody2d>(row))
        {
            continue;
        }
        match typed::<Sensor2d>(row) {
            Ok(Some(_)) => continue,
            Ok(None) => {}
            Err(problem) => {
                result.missing_motion(scene, diagnostics, row.id, problem);
                continue;
            }
        }
        let motion = match motion(row) {
            Ok(motion) => motion,
            Err(problem) => {
                result.missing_motion(scene, diagnostics, row.id, problem);
                continue;
            }
        };
        let geometry = if has::<ColliderGeometrySource>(row) {
            typed::<ColliderGeometrySource>(row).map(|source| {
                source.map(|geometry| {
                    build_collider::<ColliderGeometrySource>(scene, row.id, geometry.shape, frame)
                })
            })
        } else {
            typed::<ColliderSource>(row).map(|source| {
                source.map(|basic| {
                    build_collider::<ColliderSource>(scene, row.id, basic.into(), frame)
                })
            })
        };
        match geometry {
            Ok(Some(collider)) => result.record(scene, diagnostics, row.id, motion, collider),
            Ok(None) if motion.mode == RigidBodyMode::Static => {}
            Ok(None) => result.problem(
                scene,
                diagnostics,
                row.id,
                motion,
                GeometryProblem::unavailable::<ColliderSource>(
                    "Moving body has no authored 2D collider.",
                ),
            ),
            Err(problem) => result.problem(scene, diagnostics, row.id, motion, problem),
        }
    }
    result
}

fn motion(row: &SceneEntity) -> Result<Motion, GeometryProblem> {
    let mode = typed::<RigidBody2d>(row)?.unwrap_or_default().mode;
    Motion::from_scene::<RigidBody2d>(row, mode, || {
        Ok(typed::<GravityScale2d>(row)?.unwrap_or_default().0)
    })
}

fn build_collider<T: Schema>(
    scene: &SpatialScene,
    entity: EntityUuid,
    source: ColliderShapeSource,
    frame: Option<Affine2>,
) -> Result<Collider, GeometryProblem> {
    let invalid_pose =
        || GeometryProblem::invalid::<Transform2d>("Cannot resolve the collider's world pose.");
    let frame = frame.ok_or_else(invalid_pose)?;
    let row = scene.snapshot.entity(entity).ok_or_else(invalid_pose)?;
    let local = row.local_transform_2d.unwrap_or_default();
    let rotation = if row.parent.is_none() {
        local.rotation
    } else {
        parented_collider_rotation_2d(frame, local.scale).ok_or_else(invalid_pose)?
    };
    let shape = nara_physics2d::resolve_authored_shape(&source, &local)
        .map_err(GeometryProblem::invalid::<T>)?;
    shape_collider(&shape, PhysicsPose2d::new(frame.translation, rotation))
        .map_err(GeometryProblem::invalid::<T>)
}

fn tile_colliders(
    scene: &SpatialScene,
    map: &TilemapSource,
    frame: Option<Affine2>,
) -> Result<Vec<Collider>, GeometryProblem> {
    map.validate()
        .map_err(GeometryProblem::invalid::<TilemapSource>)?;
    if map.cells.0.iter().all(|&cell| cell == 0) {
        return Ok(Vec::new());
    }
    let asset = scene
        .index
        .record_for_id(map.tileset)
        .and_then(|row| scene.index.indexed_asset(row))
        .filter(|asset| asset.meta().importer() == TILESET_IMPORTER)
        .ok_or_else(|| {
            GeometryProblem::unavailable::<TilemapSource>(format!(
                "Tileset {} is unavailable.",
                map.tileset
            ))
        })?;
    let bytes = asset
        .read(&scene.index.source(), MAX_TILESET_SOURCE_BYTES as u64)
        .map_err(|error| {
            GeometryProblem::asset::<TilemapSource>(asset.locate(Diagnostic::error(
                "nara.spatial.collision_asset_read",
                "spatial",
                error.to_string(),
            )))
        })?;
    let text = std::str::from_utf8(&bytes).map_err(GeometryProblem::invalid::<TilemapSource>)?;
    let tiles = TileSetAsset::from_ron(text).map_err(GeometryProblem::invalid::<TilemapSource>)?;
    map.validate_tile_indices(tiles.tiles.len())
        .map_err(GeometryProblem::invalid::<TilemapSource>)?;
    let frame = frame.ok_or_else(|| {
        GeometryProblem::invalid::<Transform2d>("Cannot resolve the tilemap's world pose.")
    })?;
    let x = frame.matrix2.x_axis;
    let y = frame.matrix2.y_axis;
    let scale = x
        .length()
        .is_finite()
        .then(|| Vec2::new(x.length(), y.length()));
    let orientation = x
        .try_normalize()
        .zip(y.try_normalize())
        .filter(|(x, y)| x.dot(*y).abs() <= 1e-5);
    let (Some(scale), Some((right, _))) = (scale, orientation) else {
        return Err(GeometryProblem::invalid::<TilemapSource>(
            "Tile collision requires finite orthogonal map axes.",
        ));
    };
    let rotation = right.y.atan2(right.x);
    // Use the runtime's grid merger for the authored solid footprint. One-way tiles occupy
    // the same physical box volume in a geometry query, irrespective of character movement rules.
    let rectangles = merge_solid_grid_rects(map.width, map.height, |x, y| {
        let cell = map.cells.0[y as usize * map.width as usize + x as usize];
        cell.checked_sub(1).is_some_and(|tile| {
            let tile = &tiles.tiles[usize::from(tile)];
            tile.solid || tile.one_way
        })
    });
    let origin = Vec2::new(map.origin_x as f32, map.origin_y as f32);
    rectangles
        .into_iter()
        .map(|rect| {
            let half = Vec2::new(rect.width as f32, rect.height as f32) * 0.5;
            let local = (origin + Vec2::new(rect.x as f32, rect.y as f32) + half) * map.tile_size;
            let pose = PhysicsPose2d::new(frame.transform_point2(local), rotation);
            let shape = Collider2d::Box {
                half_extents: half * map.tile_size * scale,
            };
            shape_collider(&shape, pose).map_err(GeometryProblem::invalid::<TilemapSource>)
        })
        .collect()
}
