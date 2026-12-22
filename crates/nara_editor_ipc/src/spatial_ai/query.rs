use std::collections::BTreeMap;

use nara_core::{Aabb3d, Affine3A, EntityUuid, Ray3d, Vec3};
use nara_reflect::Schema;
use nara_scene::{
    authoring::{AuthoringSpatialSnapshot, SceneDocument, SceneEntity, SpatialSnapshotEntity},
    components::{Collider3dSource, Sensor3d},
    spatial::Transform,
};

/// A missing backend, unresolved geometry or unsupported query must be reported as unknown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SpatialQueryResult {
    Clear,
    Conflict { detail: String },
    Unknown { reason: String },
}

/// The candidate placement and the immutable projected scenes on either side of the edit.
#[derive(Clone, Copy)]
pub struct PlacementQuery<'a> {
    pub entity: &'a SpatialSnapshotEntity,
    pub before: &'a AuthoringSpatialSnapshot,
    pub proposed: &'a AuthoringSpatialSnapshot,
    /// Projected component data, including changes to geometry at an unchanged pose.
    pub before_scene: &'a SceneDocument,
    pub proposed_scene: &'a SceneDocument,
}

/// Host-supplied spatial checks. Implementations serve the editor tick from local data.
pub trait SpatialQueryProvider: Send + Sync {
    fn support(&self, placement: PlacementQuery<'_>) -> SpatialQueryResult;
    fn overlap(&self, placement: PlacementQuery<'_>) -> SpatialQueryResult;
    fn reachability(&self, placement: PlacementQuery<'_>) -> SpatialQueryResult;
}

#[derive(Default)]
pub struct NoopSpatialQueryProvider;

impl SpatialQueryProvider for NoopSpatialQueryProvider {
    fn support(&self, _: PlacementQuery<'_>) -> SpatialQueryResult {
        SpatialQueryResult::Unknown {
            reason: "no support geometry provider".into(),
        }
    }

    fn overlap(&self, _: PlacementQuery<'_>) -> SpatialQueryResult {
        SpatialQueryResult::Unknown {
            reason: "no collision geometry provider".into(),
        }
    }

    fn reachability(&self, _: PlacementQuery<'_>) -> SpatialQueryResult {
        SpatialQueryResult::Unknown {
            reason: "no navigation mesh provider installed".into(),
        }
    }
}

/// Check results for one entity in the candidate projection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlacementChecks {
    pub entity: EntityUuid,
    pub support: SpatialQueryResult,
    pub overlap: SpatialQueryResult,
    pub reachability: SpatialQueryResult,
}

impl PlacementChecks {
    pub(super) fn results(&self) -> [&SpatialQueryResult; 3] {
        [&self.support, &self.overlap, &self.reachability]
    }
}

/// Classification of a character capsule obstruction at a doorway or obstacle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClearanceBlockKind {
    /// Horizontal jamb/wall opening is narrower than the character capsule radius.
    Radius,
    /// Overhead lintel/ceiling clearance is shorter than the character capsule height.
    Headroom,
    /// Floor/solid penetration or combined vertical and horizontal overlap.
    SolidOverlap,
}

/// Upright Y-aligned character capsule probe in world space.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CapsuleProbe3d {
    /// Center of the capsule in world space.
    pub center: Vec3,
    /// Half-height of the cylindrical middle segment (total height = `2 * (half_height + radius)`).
    pub half_height: f32,
    /// Capsule radius in world units.
    pub radius: f32,
}

impl CapsuleProbe3d {
    #[must_use]
    pub const fn new(center: Vec3, half_height: f32, radius: f32) -> Self {
        Self {
            center,
            half_height,
            radius,
        }
    }

    /// Creates a capsule standing on `foot_position` (`y = foot_position.y`).
    #[must_use]
    pub fn standing_at(foot_position: Vec3, half_height: f32, radius: f32) -> Self {
        Self {
            center: foot_position + Vec3::Y * (half_height + radius),
            half_height,
            radius,
        }
    }

    #[must_use]
    pub fn is_valid(self) -> bool {
        self.center.is_finite()
            && self.half_height.is_finite()
            && self.half_height >= 0.0
            && self.radius.is_finite()
            && self.radius > 0.0
    }

    #[must_use]
    pub fn total_height(self) -> f32 {
        2.0 * (self.half_height + self.radius)
    }
}

/// Result of testing a character capsule against local scene collision geometry.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CapsuleClearanceReport3d {
    /// World center where this clearance measurement was evaluated.
    pub probe_center: Vec3,
    /// True when the capsule fits without obstructing any solid scene collider.
    pub clear: bool,
    /// Signed clearance in world units (`>= 0.0` when clear, `< 0.0` when penetrating).
    pub clearance: f32,
    /// Positive clearance deficit (`0.0` when clear, `> 0.0` when blocked).
    pub clearance_deficit: f32,
    /// Closest or blocking solid entity in the scene.
    pub blocking_entity: Option<EntityUuid>,
    /// Contact point on the blocking surface when obstructed.
    pub contact_point: Option<Vec3>,
    /// Outward surface normal pointing away from the blocking obstacle.
    pub contact_normal: Option<Vec3>,
    /// Classification distinguishing narrow doorways (`Radius`) from low lintels (`Headroom`).
    pub block_kind: Option<ClearanceBlockKind>,
}

/// Closest solid raycast hit over local scene colliders.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LocalRaycastHit3d {
    pub entity: EntityUuid,
    pub distance: f32,
    pub point: Vec3,
    pub normal: Vec3,
}

/// Pure-CPU local geometric spatial query provider operating directly over a [`SceneDocument`]'s
/// authored [`Transform`] hierarchy (including parent chains and negative scale) and
/// [`Collider3dSource`] shapes (boxes, spheres, capsules, cylinders, inline hulls/trimeshes).
///
/// Navigation reachability always reports [`SpatialQueryResult::Unknown`] with an explicit
/// `"no navigation mesh provider installed"` reason rather than guessing passability.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LocalSceneSpatialQuery {
    /// Maximum vertical gap below an entity's bottom still considered supported.
    pub max_support_gap: f32,
    /// Minimum overlap penetration depth considered a solid conflict.
    pub overlap_tolerance: f32,
}

impl Default for LocalSceneSpatialQuery {
    fn default() -> Self {
        Self {
            max_support_gap: 0.25,
            overlap_tolerance: 1.0e-3,
        }
    }
}

impl LocalSceneSpatialQuery {
    /// Tests whether an upright character capsule fits cleanly at `probe.center` against all
    /// solid `Collider3dSource` entities in `scene` (optionally ignoring one entity).
    #[must_use]
    pub fn check_capsule_clearance(
        &self,
        scene: &SceneDocument,
        probe: CapsuleProbe3d,
        ignore: Option<EntityUuid>,
    ) -> CapsuleClearanceReport3d {
        if !probe.is_valid() {
            return CapsuleClearanceReport3d {
                probe_center: probe.center,
                clear: false,
                clearance: f32::NEG_INFINITY,
                clearance_deficit: f32::INFINITY,
                blocking_entity: None,
                contact_point: None,
                contact_normal: None,
                block_kind: Some(ClearanceBlockKind::SolidOverlap),
            };
        }
        let colliders = extract_scene_colliders(scene);
        self.check_capsule_against(&colliders, probe, ignore)
    }

    /// Sweeps an upright character capsule along the segment `start_center -> end_center` to
    /// pinpoint the exact position where a doorway or corridor blocks the capsule.
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn probe_capsule_path(
        &self,
        scene: &SceneDocument,
        start_center: Vec3,
        end_center: Vec3,
        half_height: f32,
        radius: f32,
        steps: usize,
        ignore: Option<EntityUuid>,
    ) -> CapsuleClearanceReport3d {
        let colliders = extract_scene_colliders(scene);
        let sample_count = steps.max(1);
        let mut tightest_clear: Option<CapsuleClearanceReport3d> = None;
        for step in 0..=sample_count {
            let t = step as f32 / sample_count as f32;
            let center = start_center.lerp(end_center, t);
            let report = self.check_capsule_against(
                &colliders,
                CapsuleProbe3d::new(center, half_height, radius),
                ignore,
            );
            if !report.clear {
                return report;
            }
            if tightest_clear.is_none_or(|best| report.clearance < best.clearance) {
                tightest_clear = Some(report);
            }
        }
        tightest_clear.unwrap_or(CapsuleClearanceReport3d {
            probe_center: start_center,
            clear: true,
            clearance: f32::INFINITY,
            clearance_deficit: 0.0,
            blocking_entity: None,
            contact_point: None,
            contact_normal: None,
            block_kind: None,
        })
    }

    /// Casts a ray against all solid local `Collider3dSource` geometry in `scene`.
    #[must_use]
    pub fn raycast(
        &self,
        scene: &SceneDocument,
        ray: Ray3d,
        max_distance: f32,
        ignore: Option<EntityUuid>,
    ) -> Option<LocalRaycastHit3d> {
        if !max_distance.is_finite() || max_distance < 0.0 {
            return None;
        }
        let colliders = extract_scene_colliders(scene);
        raycast_colliders(&colliders, ray, max_distance, ignore)
    }

    fn check_capsule_against(
        &self,
        colliders: &[LocalCollider3d],
        probe: CapsuleProbe3d,
        ignore: Option<EntityUuid>,
    ) -> CapsuleClearanceReport3d {
        let seg_a = probe.center - Vec3::Y * probe.half_height;
        let seg_b = probe.center + Vec3::Y * probe.half_height;
        let mut worst_clearance = f32::INFINITY;
        let mut worst_block: Option<(EntityUuid, SurfaceContact, ClearanceBlockKind)> = None;
        let mut closest_entity: Option<EntityUuid> = None;

        for collider in colliders {
            if Some(collider.entity) == ignore {
                continue;
            }
            let (_, contact) = segment_to_shape(seg_a, seg_b, &collider.shape);
            let clearance = contact.signed_distance - probe.radius;
            if clearance < worst_clearance {
                worst_clearance = clearance;
                closest_entity = Some(collider.entity);
                if clearance < -self.overlap_tolerance {
                    let kind = classify_clearance_block(contact.outward_normal);
                    worst_block = Some((collider.entity, contact, kind));
                }
            }
        }

        if let Some((entity, contact, block_kind)) = worst_block {
            CapsuleClearanceReport3d {
                probe_center: probe.center,
                clear: false,
                clearance: worst_clearance,
                clearance_deficit: (-worst_clearance).max(0.0),
                blocking_entity: Some(entity),
                contact_point: Some(contact.closest_point),
                contact_normal: Some(contact.outward_normal),
                block_kind: Some(block_kind),
            }
        } else {
            CapsuleClearanceReport3d {
                probe_center: probe.center,
                clear: true,
                clearance: worst_clearance,
                clearance_deficit: 0.0,
                blocking_entity: closest_entity,
                contact_point: None,
                contact_normal: None,
                block_kind: None,
            }
        }
    }
}

impl SpatialQueryProvider for LocalSceneSpatialQuery {
    fn support(&self, placement: PlacementQuery<'_>) -> SpatialQueryResult {
        let entity = placement.entity.entity;
        let frames = snapshot_world_affines(placement.proposed_scene, placement.proposed);
        let target = match extract_entity_collider(placement.proposed_scene, &frames, entity) {
            EntityColliderState::Resolved(collider) => collider,
            EntityColliderState::Missing => {
                return SpatialQueryResult::Unknown {
                    reason: "entity has no authored 3D collider geometry".into(),
                };
            }
            EntityColliderState::Sensor => return SpatialQueryResult::Clear,
            EntityColliderState::ExternalMesh => {
                return SpatialQueryResult::Unknown {
                    reason: "entity uses external mesh collider unavailable to local CPU query"
                        .into(),
                };
            }
            EntityColliderState::Invalid(reason) => return SpatialQueryResult::Unknown { reason },
        };

        let others: Vec<_> = extract_scene_colliders_with_frames(placement.proposed_scene, &frames)
            .into_iter()
            .filter(|collider| collider.entity != entity)
            .collect();
        if others.is_empty() {
            return SpatialQueryResult::Unknown {
                reason: "no other solid support geometry in scene".into(),
            };
        }

        let bounds = target.shape.world_aabb();
        let center = bounds.center();
        let bottom_y = bounds.min().y;
        let lift = 0.05_f32;
        let origin = Vec3::new(center.x, bottom_y + lift, center.z);
        let Some(ray) = Ray3d::new(origin, Vec3::NEG_Y) else {
            return SpatialQueryResult::Unknown {
                reason: "could not construct downward support ray".into(),
            };
        };
        let max_dist = self.max_support_gap.max(0.0) + lift;
        if let Some(hit) = raycast_colliders(&others, ray, max_dist, Some(entity))
            && hit.normal.y >= 0.5
        {
            return SpatialQueryResult::Clear;
        }
        SpatialQueryResult::Conflict {
            detail: format!(
                "no supporting surface within {:.2}m below entity",
                self.max_support_gap
            ),
        }
    }

    fn overlap(&self, placement: PlacementQuery<'_>) -> SpatialQueryResult {
        let entity = placement.entity.entity;
        let frames = snapshot_world_affines(placement.proposed_scene, placement.proposed);
        let target = match extract_entity_collider(placement.proposed_scene, &frames, entity) {
            EntityColliderState::Resolved(collider) => collider,
            EntityColliderState::Missing => {
                return SpatialQueryResult::Unknown {
                    reason: "entity has no authored 3D collider geometry".into(),
                };
            }
            EntityColliderState::Sensor => return SpatialQueryResult::Clear,
            EntityColliderState::ExternalMesh => {
                return SpatialQueryResult::Unknown {
                    reason: "entity uses external mesh collider unavailable to local CPU query"
                        .into(),
                };
            }
            EntityColliderState::Invalid(reason) => return SpatialQueryResult::Unknown { reason },
        };

        let others = extract_scene_colliders_with_frames(placement.proposed_scene, &frames);
        let mut uncertain = false;
        let mut deepest: Option<(EntityUuid, String, f32)> = None;
        for other in &others {
            if other.entity == entity {
                continue;
            }
            let depth = shapes_overlap_depth(&target.shape, &other.shape);
            if depth > self.overlap_tolerance && (target.sheared || other.sheared) {
                uncertain = true;
                continue;
            }
            if depth > self.overlap_tolerance
                && deepest.as_ref().is_none_or(|(_, _, best)| depth > *best)
            {
                deepest = Some((other.entity, other.name.clone(), depth));
            }
        }
        if let Some((other_id, other_name, depth)) = deepest {
            SpatialQueryResult::Conflict {
                detail: format!("overlaps '{other_name}' ({other_id}) by {depth:.3}m"),
            }
        } else if uncertain {
            SpatialQueryResult::Unknown {
                reason: "sheared collider bounds overlap without an exact narrow-phase test".into(),
            }
        } else {
            SpatialQueryResult::Clear
        }
    }

    fn reachability(&self, _: PlacementQuery<'_>) -> SpatialQueryResult {
        SpatialQueryResult::Unknown {
            reason: "no navigation mesh provider installed".into(),
        }
    }
}

#[derive(Debug, Clone)]
struct LocalCollider3d {
    sheared: bool,
    entity: EntityUuid,
    name: String,
    shape: LocalColliderShape3d,
}

#[derive(Debug, Clone, Copy)]
enum LocalColliderShape3d {
    Obb {
        center: Vec3,
        axes: [Vec3; 3],
        half_extents: Vec3,
    },
    Sphere {
        center: Vec3,
        radius: f32,
    },
    Capsule {
        a: Vec3,
        b: Vec3,
        radius: f32,
    },
    Cylinder {
        center: Vec3,
        axes: [Vec3; 3],
        half_height: f32,
        radius: f32,
    },
}

impl LocalColliderShape3d {
    fn world_aabb(&self) -> Aabb3d {
        match *self {
            Self::Obb {
                center,
                axes,
                half_extents,
            } => {
                let extent = axes[0].abs() * half_extents.x
                    + axes[1].abs() * half_extents.y
                    + axes[2].abs() * half_extents.z;
                Aabb3d::from_center_half_extents(center, extent)
                    .unwrap_or_else(|| Aabb3d::new(center, center).expect("finite center"))
            }
            Self::Sphere { center, radius } => {
                Aabb3d::from_center_half_extents(center, Vec3::splat(radius))
                    .unwrap_or_else(|| Aabb3d::new(center, center).expect("finite center"))
            }
            Self::Capsule { a, b, radius } => {
                let min = a.min(b) - Vec3::splat(radius);
                let max = a.max(b) + Vec3::splat(radius);
                Aabb3d::new(min, max).unwrap_or_else(|| Aabb3d::new(a, a).expect("finite endpoint"))
            }
            Self::Cylinder {
                center,
                axes,
                half_height,
                radius,
            } => {
                let extent =
                    axes[0].abs() * radius + axes[1].abs() * half_height + axes[2].abs() * radius;
                Aabb3d::from_center_half_extents(center, extent)
                    .unwrap_or_else(|| Aabb3d::new(center, center).expect("finite center"))
            }
        }
    }
}

enum EntityColliderState {
    Resolved(LocalCollider3d),
    Missing,
    Sensor,
    ExternalMesh,
    Invalid(String),
}

#[derive(Debug, Clone, Copy)]
struct SurfaceContact {
    signed_distance: f32,
    closest_point: Vec3,
    outward_normal: Vec3,
}

fn classify_clearance_block(outward_normal: Vec3) -> ClearanceBlockKind {
    if outward_normal.y < -0.5 {
        ClearanceBlockKind::Headroom
    } else if outward_normal.y.abs() <= 0.5 {
        ClearanceBlockKind::Radius
    } else {
        ClearanceBlockKind::SolidOverlap
    }
}

fn snapshot_world_affines(
    scene: &SceneDocument,
    snapshot: &AuthoringSpatialSnapshot,
) -> BTreeMap<EntityUuid, Option<Affine3A>> {
    let frames = snapshot
        .entities
        .iter()
        .filter(|row| {
            row.component_types
                .iter()
                .any(|component| component == Transform::COMPONENT_ID)
        })
        .map(|row| (row.entity, row.world_affine))
        .collect();
    resolve_world_transforms_with_frames(scene, frames)
}

fn resolve_world_transforms(scene: &SceneDocument) -> BTreeMap<EntityUuid, Option<Affine3A>> {
    resolve_world_transforms_with_frames(scene, BTreeMap::new())
}

fn resolve_world_transforms_with_frames(
    scene: &SceneDocument,
    mut resolved: BTreeMap<EntityUuid, Option<Affine3A>>,
) -> BTreeMap<EntityUuid, Option<Affine3A>> {
    let by_id: BTreeMap<EntityUuid, &SceneEntity> =
        scene.entities.iter().map(|row| (row.id, row)).collect();
    let max_depth = scene.entities.len();

    for row in &scene.entities {
        if resolved.contains_key(&row.id) {
            continue;
        }
        let mut chain = Vec::new();
        let mut cursor = Some(row.id);
        let mut base = Some(Affine3A::IDENTITY);
        while let Some(id) = cursor {
            if let Some(&cached) = resolved.get(&id) {
                base = cached;
                break;
            }
            if chain.contains(&id) || chain.len() > max_depth {
                base = None;
                break;
            }
            let Some(&entity_row) = by_id.get(&id) else {
                base = None;
                break;
            };
            chain.push(id);
            cursor = entity_row.parent;
        }
        let mut current = base;
        for id in chain.into_iter().rev() {
            let entity_row = by_id[&id];
            current = current.and_then(|parent| {
                let local = match entity_row.typed::<Transform>() {
                    Ok(Some(transform)) => transform,
                    Ok(None) => Transform::IDENTITY,
                    Err(_) => return None,
                };
                let composed = parent * local.affine();
                composed.is_finite().then_some(composed)
            });
            resolved.insert(id, current);
        }
    }
    resolved
}

fn extract_scene_colliders(scene: &SceneDocument) -> Vec<LocalCollider3d> {
    let frames = resolve_world_transforms(scene);
    extract_scene_colliders_with_frames(scene, &frames)
}

fn extract_scene_colliders_with_frames(
    scene: &SceneDocument,
    frames: &BTreeMap<EntityUuid, Option<Affine3A>>,
) -> Vec<LocalCollider3d> {
    scene
        .entities
        .iter()
        .filter_map(|row| {
            match build_entity_collider(row, frames.get(&row.id).copied().flatten()) {
                EntityColliderState::Resolved(collider) => Some(collider),
                _ => None,
            }
        })
        .collect()
}

fn extract_entity_collider(
    scene: &SceneDocument,
    frames: &BTreeMap<EntityUuid, Option<Affine3A>>,
    entity: EntityUuid,
) -> EntityColliderState {
    let Some(row) = scene.entities.iter().find(|row| row.id == entity) else {
        return EntityColliderState::Missing;
    };
    build_entity_collider(row, frames.get(&entity).copied().flatten())
}

fn build_entity_collider(row: &SceneEntity, frame: Option<Affine3A>) -> EntityColliderState {
    if matches!(row.typed::<Sensor3d>(), Ok(Some(_))) {
        return EntityColliderState::Sensor;
    }
    let source = match row.typed::<Collider3dSource>() {
        Ok(Some(source)) => source,
        Ok(None) => return EntityColliderState::Missing,
        Err(error) => return EntityColliderState::Invalid(error.to_string()),
    };
    if let Err(error) = source.validate() {
        return EntityColliderState::Invalid(error.to_string());
    }
    let Some(world) = frame else {
        return EntityColliderState::Invalid("could not resolve world Transform".into());
    };
    if !world.is_finite() || world.matrix3.as_dmat3().determinant() == 0.0 {
        return EntityColliderState::Invalid("singular or non-finite world Transform".into());
    }

    let col_x = Vec3::from(world.matrix3.x_axis);
    let col_y = Vec3::from(world.matrix3.y_axis);
    let col_z = Vec3::from(world.matrix3.z_axis);
    let sx = col_x.length();
    let sy = col_y.length();
    let sz = col_z.length();
    if ![sx, sy, sz]
        .into_iter()
        .all(|s| s.is_finite() && s > 1.0e-6)
    {
        return EntityColliderState::Invalid("degenerate world Transform scale".into());
    }
    let axes = [col_x / sx, col_y / sy, col_z / sz];
    let center = Vec3::from(world.translation);
    let orthogonal = axes[0].dot(axes[1]).abs() < 1.0e-3
        && axes[0].dot(axes[2]).abs() < 1.0e-3
        && axes[1].dot(axes[2]).abs() < 1.0e-3;

    let shape = match source.shape.as_str() {
        "cuboid" => {
            if orthogonal {
                LocalColliderShape3d::Obb {
                    center,
                    axes,
                    half_extents: Vec3::new(
                        source.half_extents.x * sx,
                        source.half_extents.y * sy,
                        source.half_extents.z * sz,
                    ),
                }
            } else if let Some(aabb) =
                Aabb3d::from_center_half_extents(Vec3::ZERO, source.half_extents)
                    .and_then(|box_aabb| box_aabb.transformed(world))
            {
                LocalColliderShape3d::Obb {
                    center: aabb.center(),
                    axes: [Vec3::X, Vec3::Y, Vec3::Z],
                    half_extents: aabb.half_extents(),
                }
            } else {
                return EntityColliderState::Invalid("non-finite cuboid collider bounds".into());
            }
        }
        "sphere" => LocalColliderShape3d::Sphere {
            center,
            radius: source.radius * sx.max(sy).max(sz),
        },
        "capsule_y" => {
            let a = world.transform_point3(Vec3::NEG_Y * source.half_height);
            let b = world.transform_point3(Vec3::Y * source.half_height);
            if !a.is_finite() || !b.is_finite() {
                return EntityColliderState::Invalid("non-finite capsule endpoints".into());
            }
            LocalColliderShape3d::Capsule {
                a,
                b,
                radius: source.radius * sx.max(sz),
            }
        }
        "cylinder_y" => {
            if orthogonal {
                LocalColliderShape3d::Cylinder {
                    center,
                    axes,
                    half_height: source.half_height * sy,
                    radius: source.radius * sx.max(sz),
                }
            } else if let Some(aabb) = Aabb3d::from_center_half_extents(
                Vec3::ZERO,
                Vec3::new(source.radius, source.half_height, source.radius),
            )
            .and_then(|box_aabb| box_aabb.transformed(world))
            {
                LocalColliderShape3d::Obb {
                    center: aabb.center(),
                    axes: [Vec3::X, Vec3::Y, Vec3::Z],
                    half_extents: aabb.half_extents(),
                }
            } else {
                return EntityColliderState::Invalid("non-finite cylinder collider bounds".into());
            }
        }
        "convex_hull" | "trimesh" => {
            let points = source
                .vertices
                .iter()
                .map(|&v| world.transform_point3(v))
                .collect::<Vec<_>>();
            let Some(aabb) = Aabb3d::from_points(&points) else {
                return EntityColliderState::Invalid("empty or non-finite inline mesh".into());
            };
            LocalColliderShape3d::Obb {
                center: aabb.center(),
                axes: [Vec3::X, Vec3::Y, Vec3::Z],
                half_extents: aabb.half_extents().max(Vec3::splat(1.0e-4)),
            }
        }
        "mesh_bounds" | "mesh_trimesh" | "convex_hull_set" | "heightfield" => {
            return EntityColliderState::ExternalMesh;
        }
        other => {
            return EntityColliderState::Invalid(format!("unsupported collider shape '{other}'"));
        }
    };

    EntityColliderState::Resolved(LocalCollider3d {
        sheared: !orthogonal,
        entity: row.id,
        name: row.name.clone(),
        shape,
    })
}

fn point_to_shape(point: Vec3, shape: &LocalColliderShape3d) -> SurfaceContact {
    match *shape {
        LocalColliderShape3d::Obb {
            center,
            axes,
            half_extents,
        } => {
            let rel = point - center;
            let local = Vec3::new(rel.dot(axes[0]), rel.dot(axes[1]), rel.dot(axes[2]));
            let clamped = local.clamp(-half_extents, half_extents);
            let closest_world =
                center + axes[0] * clamped.x + axes[1] * clamped.y + axes[2] * clamped.z;
            let diff = point - closest_world;
            let dist_sq = diff.length_squared();
            if dist_sq > 1.0e-12 {
                let dist = dist_sq.sqrt();
                SurfaceContact {
                    signed_distance: dist,
                    closest_point: closest_world,
                    outward_normal: diff / dist,
                }
            } else {
                // Inside or on the surface: push out along the shallowest face normal.
                let margins = [
                    half_extents.x - local.x.abs(),
                    half_extents.y - local.y.abs(),
                    half_extents.z - local.z.abs(),
                ];
                let mut best_axis = 0;
                if margins[1] < margins[best_axis] {
                    best_axis = 1;
                }
                if margins[2] < margins[best_axis] {
                    best_axis = 2;
                }
                let sign = if local[best_axis] >= 0.0 { 1.0 } else { -1.0 };
                let normal = axes[best_axis] * sign;
                let depth = margins[best_axis].max(0.0);
                SurfaceContact {
                    signed_distance: -depth,
                    closest_point: point + normal * depth,
                    outward_normal: normal,
                }
            }
        }
        LocalColliderShape3d::Sphere { center, radius } => {
            let diff = point - center;
            let dist = diff.length();
            let normal = if dist > 1.0e-6 { diff / dist } else { Vec3::Y };
            SurfaceContact {
                signed_distance: dist - radius,
                closest_point: center + normal * radius,
                outward_normal: normal,
            }
        }
        LocalColliderShape3d::Capsule { a, b, radius } => {
            let closest_axis = closest_point_on_segment(point, a, b);
            let diff = point - closest_axis;
            let dist = diff.length();
            let normal = if dist > 1.0e-6 { diff / dist } else { Vec3::Y };
            SurfaceContact {
                signed_distance: dist - radius,
                closest_point: closest_axis + normal * radius,
                outward_normal: normal,
            }
        }
        LocalColliderShape3d::Cylinder {
            center,
            axes,
            half_height,
            radius,
        } => {
            let rel = point - center;
            let x = rel.dot(axes[0]);
            let y = rel.dot(axes[1]);
            let z = rel.dot(axes[2]);
            let radial = (x * x + z * z).sqrt();
            let dr = radial - radius;
            let dy = y.abs() - half_height;
            let clamped_y = y.clamp(-half_height, half_height);
            let radial_dir = if radial > 1.0e-6 {
                (axes[0] * x + axes[2] * z) / radial
            } else {
                axes[0]
            };
            if dr > 0.0 || dy > 0.0 {
                let clamped_r = radial.min(radius);
                let closest_world = center + radial_dir * clamped_r + axes[1] * clamped_y;
                let diff = point - closest_world;
                let dist = diff.length();
                let normal = if dist > 1.0e-6 {
                    diff / dist
                } else if dy >= dr {
                    axes[1] * if y >= 0.0 { 1.0 } else { -1.0 }
                } else {
                    radial_dir
                };
                SurfaceContact {
                    signed_distance: dist,
                    closest_point: closest_world,
                    outward_normal: normal,
                }
            } else if dr > dy {
                // Closer to side wall than cap.
                let depth = -dr;
                SurfaceContact {
                    signed_distance: dr,
                    closest_point: point + radial_dir * depth,
                    outward_normal: radial_dir,
                }
            } else {
                let sign = if y >= 0.0 { 1.0 } else { -1.0 };
                let normal = axes[1] * sign;
                let depth = -dy;
                SurfaceContact {
                    signed_distance: dy,
                    closest_point: point + normal * depth,
                    outward_normal: normal,
                }
            }
        }
    }
}

fn closest_point_on_segment(point: Vec3, a: Vec3, b: Vec3) -> Vec3 {
    let ab = b - a;
    let len_sq = ab.length_squared();
    if len_sq <= 1.0e-12 {
        return a;
    }
    let t = ((point - a).dot(ab) / len_sq).clamp(0.0, 1.0);
    a + ab * t
}

fn closest_points_between_segments(a0: Vec3, a1: Vec3, b0: Vec3, b1: Vec3) -> (Vec3, Vec3) {
    let d1 = a1 - a0;
    let d2 = b1 - b0;
    let r = a0 - b0;
    let a = d1.dot(d1);
    let e = d2.dot(d2);
    let f = d2.dot(r);
    let (s, t) = if a <= 1.0e-12 && e <= 1.0e-12 {
        (0.0, 0.0)
    } else if a <= 1.0e-12 {
        (0.0, (f / e).clamp(0.0, 1.0))
    } else {
        let c = d1.dot(r);
        if e <= 1.0e-12 {
            ((-c / a).clamp(0.0, 1.0), 0.0)
        } else {
            let b = d1.dot(d2);
            let denom = a * e - b * b;
            let mut s = if denom != 0.0 {
                ((b * f - c * e) / denom).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let mut t = (b * s + f) / e;
            if t < 0.0 {
                t = 0.0;
                s = (-c / a).clamp(0.0, 1.0);
            } else if t > 1.0 {
                t = 1.0;
                s = ((b - c) / a).clamp(0.0, 1.0);
            }
            (s, t)
        }
    };
    (a0 + d1 * s, b0 + d2 * t)
}

fn segment_to_shape(
    seg_a: Vec3,
    seg_b: Vec3,
    shape: &LocalColliderShape3d,
) -> (Vec3, SurfaceContact) {
    if (seg_b - seg_a).length_squared() <= 1.0e-12 {
        return (seg_a, point_to_shape(seg_a, shape));
    }
    match *shape {
        LocalColliderShape3d::Sphere { center, .. } => {
            let pt = closest_point_on_segment(center, seg_a, seg_b);
            (pt, point_to_shape(pt, shape))
        }
        LocalColliderShape3d::Capsule { a, b, radius } => {
            let (p_seg, p_other) = closest_points_between_segments(seg_a, seg_b, a, b);
            let diff = p_seg - p_other;
            let dist = diff.length();
            let normal = if dist > 1.0e-6 { diff / dist } else { Vec3::Y };
            (
                p_seg,
                SurfaceContact {
                    signed_distance: dist - radius,
                    closest_point: p_other + normal * radius,
                    outward_normal: normal,
                },
            )
        }
        LocalColliderShape3d::Obb {
            center,
            axes,
            half_extents,
        } => {
            let eval = |t: f32| {
                let pt = seg_a.lerp(seg_b, t);
                (pt, point_to_shape(pt, shape))
            };
            let mut best = eval(0.0);
            let mut consider = |t: f32| {
                let cand = eval(t.clamp(0.0, 1.0));
                if cand.1.signed_distance < best.1.signed_distance {
                    best = cand;
                }
            };
            consider(1.0);
            consider(0.5);

            // Check exact local-slab plane crossings and interior overlap interval.
            let rel_a = seg_a - center;
            let rel_b = seg_b - center;
            let la = Vec3::new(rel_a.dot(axes[0]), rel_a.dot(axes[1]), rel_a.dot(axes[2]));
            let lb = Vec3::new(rel_b.dot(axes[0]), rel_b.dot(axes[1]), rel_b.dot(axes[2]));
            let ld = lb - la;
            let mut t_enter = 0.0_f32;
            let mut t_exit = 1.0_f32;
            for axis in 0..3 {
                let h = half_extents[axis];
                if ld[axis].abs() > 1.0e-8 {
                    let t0 = (-h - la[axis]) / ld[axis];
                    let t1 = (h - la[axis]) / ld[axis];
                    consider(t0);
                    consider(t1);
                    t_enter = t_enter.max(t0.min(t1));
                    t_exit = t_exit.min(t0.max(t1));
                } else if !(-h..=h).contains(&la[axis]) {
                    t_enter = 2.0;
                    t_exit = -1.0;
                }
            }
            if t_enter <= t_exit {
                consider(t_enter);
                consider(t_exit);
                consider(0.5 * (t_enter + t_exit));
            }

            // Golden-section search over [0, 1] minimizes the convex distance function globally.
            const INV_PHI: f32 = 0.618_033_95;
            let mut lo = 0.0_f32;
            let mut hi = 1.0_f32;
            let mut c = hi - INV_PHI * (hi - lo);
            let mut d = lo + INV_PHI * (hi - lo);
            let mut fc = eval(c);
            let mut fd = eval(d);
            for _ in 0..32 {
                if fc.1.signed_distance <= fd.1.signed_distance {
                    hi = d;
                    d = c;
                    fd = fc;
                    c = hi - INV_PHI * (hi - lo);
                    fc = eval(c);
                } else {
                    lo = c;
                    c = d;
                    fc = fd;
                    d = lo + INV_PHI * (hi - lo);
                    fd = eval(d);
                }
            }
            consider(0.5 * (lo + hi));
            if fc.1.signed_distance < best.1.signed_distance {
                best = fc;
            }
            if fd.1.signed_distance < best.1.signed_distance {
                best = fd;
            }
            best
        }
        LocalColliderShape3d::Cylinder { .. } => {
            let eval = |t: f32| {
                let pt = seg_a.lerp(seg_b, t);
                (pt, point_to_shape(pt, shape))
            };
            const INV_PHI: f32 = 0.618_033_95;
            let mut best = eval(0.0);
            let end = eval(1.0);
            if end.1.signed_distance < best.1.signed_distance {
                best = end;
            }
            let mut lo = 0.0_f32;
            let mut hi = 1.0_f32;
            let mut c = hi - INV_PHI * (hi - lo);
            let mut d = lo + INV_PHI * (hi - lo);
            let mut fc = eval(c);
            let mut fd = eval(d);
            for _ in 0..32 {
                if fc.1.signed_distance <= fd.1.signed_distance {
                    hi = d;
                    d = c;
                    fd = fc;
                    c = hi - INV_PHI * (hi - lo);
                    fc = eval(c);
                } else {
                    lo = c;
                    c = d;
                    fc = fd;
                    d = lo + INV_PHI * (hi - lo);
                    fd = eval(d);
                }
            }
            let mid = eval(0.5 * (lo + hi));
            for cand in [fc, fd, mid] {
                if cand.1.signed_distance < best.1.signed_distance {
                    best = cand;
                }
            }
            best
        }
    }
}

fn shapes_overlap_depth(a: &LocalColliderShape3d, b: &LocalColliderShape3d) -> f32 {
    match (*a, *b) {
        (
            LocalColliderShape3d::Sphere {
                center: ca,
                radius: ra,
            },
            LocalColliderShape3d::Sphere {
                center: cb,
                radius: rb,
            },
        ) => (ra + rb) - (ca - cb).length(),
        (LocalColliderShape3d::Sphere { center, radius }, other) => {
            radius - point_to_shape(center, &other).signed_distance
        }
        (other, LocalColliderShape3d::Sphere { center, radius }) => {
            radius - point_to_shape(center, &other).signed_distance
        }
        (
            LocalColliderShape3d::Capsule {
                a: a0,
                b: a1,
                radius,
            },
            other,
        ) => radius - segment_to_shape(a0, a1, &other).1.signed_distance,
        (
            other,
            LocalColliderShape3d::Capsule {
                a: b0,
                b: b1,
                radius,
            },
        ) => radius - segment_to_shape(b0, b1, &other).1.signed_distance,
        (
            LocalColliderShape3d::Obb {
                center: ca,
                axes: axes_a,
                half_extents: ha,
            },
            LocalColliderShape3d::Obb {
                center: cb,
                axes: axes_b,
                half_extents: hb,
            },
        ) => obb_obb_overlap_depth(ca, axes_a, ha, cb, axes_b, hb),
        (
            LocalColliderShape3d::Cylinder {
                center,
                axes,
                half_height,
                radius,
            },
            other,
        )
        | (
            other,
            LocalColliderShape3d::Cylinder {
                center,
                axes,
                half_height,
                radius,
            },
        ) => {
            // Exact bounding OBB SAT fallback for cylinder-OBB pairs and conservative broadphase
            // for cylinder-cylinder pairs (with exact narrowphase for parallel-axis cylinders).
            let cyl_extents = Vec3::new(radius, half_height, radius);
            match other {
                LocalColliderShape3d::Obb {
                    center: cb,
                    axes: axes_b,
                    half_extents: hb,
                } => obb_obb_overlap_depth(center, axes, cyl_extents, cb, axes_b, hb),
                LocalColliderShape3d::Cylinder {
                    center: cb,
                    axes: axes_b,
                    half_height: h2,
                    radius: r2,
                } => cylinder_cylinder_overlap_depth(
                    LocalCylinder3d {
                        center,
                        axes,
                        half_height,
                        radius,
                    },
                    LocalCylinder3d {
                        center: cb,
                        axes: axes_b,
                        half_height: h2,
                        radius: r2,
                    },
                ),
                _ => 0.0,
            }
        }
    }
}

#[derive(Clone, Copy)]
struct LocalCylinder3d {
    center: Vec3,
    axes: [Vec3; 3],
    half_height: f32,
    radius: f32,
}

fn cylinder_cylinder_overlap_depth(a: LocalCylinder3d, b: LocalCylinder3d) -> f32 {
    let obb_depth = obb_obb_overlap_depth(
        a.center,
        a.axes,
        Vec3::new(a.radius, a.half_height, a.radius),
        b.center,
        b.axes,
        Vec3::new(b.radius, b.half_height, b.radius),
    );
    if obb_depth <= 0.0 {
        return obb_depth;
    }

    let axis_a = a.axes[1];
    let axis_b = b.axes[1];
    let dot = axis_a.dot(axis_b);
    if dot.abs() >= 0.9999 {
        let aligned_b = if dot >= 0.0 { axis_b } else { -axis_b };
        let axis = (axis_a + aligned_b).try_normalize().unwrap_or(axis_a);
        let delta = b.center - a.center;
        let axial_offset = delta.dot(axis);
        let axial_overlap = (a.half_height + b.half_height) - axial_offset.abs();
        let radial_dist = (delta - axis * axial_offset).length();
        let radial_overlap = (a.radius + b.radius) - radial_dist;
        return if axial_overlap <= 0.0 && radial_overlap <= 0.0 {
            -(-axial_overlap).hypot(-radial_overlap)
        } else {
            axial_overlap.min(radial_overlap)
        };
    }

    obb_depth
}

fn obb_obb_overlap_depth(
    ca: Vec3,
    axes_a: [Vec3; 3],
    ha: Vec3,
    cb: Vec3,
    axes_b: [Vec3; 3],
    hb: Vec3,
) -> f32 {
    let delta = cb - ca;
    let mut min_overlap = f32::INFINITY;
    let mut test_axis = |axis: Vec3| -> bool {
        let len_sq = axis.length_squared();
        if len_sq < 1.0e-10 {
            return true;
        }
        let n = axis / len_sq.sqrt();
        let proj_a = ha.x * axes_a[0].dot(n).abs()
            + ha.y * axes_a[1].dot(n).abs()
            + ha.z * axes_a[2].dot(n).abs();
        let proj_b = hb.x * axes_b[0].dot(n).abs()
            + hb.y * axes_b[1].dot(n).abs()
            + hb.z * axes_b[2].dot(n).abs();
        let dist = delta.dot(n).abs();
        let overlap = (proj_a + proj_b) - dist;
        if overlap < min_overlap {
            min_overlap = overlap;
        }
        overlap > 0.0
    };

    for axis in axes_a {
        if !test_axis(axis) {
            return min_overlap;
        }
    }
    for axis in axes_b {
        if !test_axis(axis) {
            return min_overlap;
        }
    }
    for a in axes_a {
        for b in axes_b {
            if !test_axis(a.cross(b)) {
                return min_overlap;
            }
        }
    }
    min_overlap
}

fn raycast_colliders(
    colliders: &[LocalCollider3d],
    ray: Ray3d,
    max_distance: f32,
    ignore: Option<EntityUuid>,
) -> Option<LocalRaycastHit3d> {
    let mut best: Option<LocalRaycastHit3d> = None;
    for collider in colliders {
        if Some(collider.entity) == ignore {
            continue;
        }
        let limit = best.map_or(max_distance, |hit| hit.distance);
        if let Some((distance, point, normal)) = ray_vs_shape(ray, limit, &collider.shape) {
            best = Some(LocalRaycastHit3d {
                entity: collider.entity,
                distance,
                point,
                normal,
            });
        }
    }
    best
}

fn ray_vs_shape(
    ray: Ray3d,
    max_distance: f32,
    shape: &LocalColliderShape3d,
) -> Option<(f32, Vec3, Vec3)> {
    match *shape {
        LocalColliderShape3d::Obb {
            center,
            axes,
            half_extents,
        } => {
            let rel = ray.origin() - center;
            let lo = Vec3::new(rel.dot(axes[0]), rel.dot(axes[1]), rel.dot(axes[2]));
            let ld = Vec3::new(
                ray.direction().dot(axes[0]),
                ray.direction().dot(axes[1]),
                ray.direction().dot(axes[2]),
            );
            let mut t_near = 0.0_f32;
            let mut t_far = max_distance;
            let mut hit_normal = -ray.direction();
            for axis in 0..3 {
                let h = half_extents[axis];
                if ld[axis].abs() <= 1.0e-8 {
                    if !(-h..=h).contains(&lo[axis]) {
                        return None;
                    }
                } else {
                    let inv = 1.0 / ld[axis];
                    let mut t1 = (-h - lo[axis]) * inv;
                    let mut t2 = (h - lo[axis]) * inv;
                    let mut normal = -axes[axis];
                    if t1 > t2 {
                        std::mem::swap(&mut t1, &mut t2);
                        normal = axes[axis];
                    }
                    if t1 > t_near {
                        t_near = t1;
                        hit_normal = normal;
                    }
                    t_far = t_far.min(t2);
                    if t_near > t_far {
                        return None;
                    }
                }
            }
            if t_near > max_distance {
                return None;
            }
            Some((t_near, ray.point_at(t_near), hit_normal))
        }
        LocalColliderShape3d::Sphere { center, radius } => {
            let oc = ray.origin() - center;
            let b = oc.dot(ray.direction());
            let c = oc.dot(oc) - radius * radius;
            let disc = b * b - c;
            if disc < 0.0 {
                return None;
            }
            let sqrt_d = disc.sqrt();
            let t = if -b - sqrt_d >= 0.0 {
                -b - sqrt_d
            } else if -b + sqrt_d >= 0.0 {
                0.0
            } else {
                return None;
            };
            if t > max_distance {
                return None;
            }
            let pt = ray.point_at(t);
            let normal = (pt - center).try_normalize().unwrap_or(-ray.direction());
            Some((t, pt, normal))
        }
        LocalColliderShape3d::Capsule { a, b, radius } => {
            let ab = b - a;
            let len_sq = ab.length_squared();
            if len_sq <= 1.0e-10 {
                return ray_vs_shape(
                    ray,
                    max_distance,
                    &LocalColliderShape3d::Sphere { center: a, radius },
                );
            }
            let axis = ab / len_sq.sqrt();
            let height = len_sq.sqrt();
            let mut best: Option<(f32, Vec3, Vec3)> = None;

            // Infinite cylinder body clamped to [0, height].
            let d_perp = ray.direction() - axis * ray.direction().dot(axis);
            let oa = ray.origin() - a;
            let oa_perp = oa - axis * oa.dot(axis);
            let qa = d_perp.dot(d_perp);
            let qb = 2.0 * oa_perp.dot(d_perp);
            let qc = oa_perp.dot(oa_perp) - radius * radius;
            if qa > 1.0e-10 {
                let disc = qb * qb - 4.0 * qa * qc;
                if disc >= 0.0 {
                    let t = (-qb - disc.sqrt()) / (2.0 * qa);
                    if (0.0..=max_distance).contains(&t) {
                        let pt = ray.point_at(t);
                        let proj = (pt - a).dot(axis);
                        if (0.0..=height).contains(&proj) {
                            let normal = (pt - (a + axis * proj))
                                .try_normalize()
                                .unwrap_or(-ray.direction());
                            best = Some((t, pt, normal));
                        }
                    }
                }
            }
            // End hemispheres.
            for end in [a, b] {
                let limit = best.map_or(max_distance, |hit| hit.0);
                if let Some(hit) = ray_vs_shape(
                    ray,
                    limit,
                    &LocalColliderShape3d::Sphere {
                        center: end,
                        radius,
                    },
                ) {
                    best = Some(hit);
                }
            }
            best
        }
        LocalColliderShape3d::Cylinder {
            center,
            axes,
            half_height,
            radius,
        } => {
            let rel = ray.origin() - center;
            let lo = Vec3::new(rel.dot(axes[0]), rel.dot(axes[1]), rel.dot(axes[2]));
            let ld = Vec3::new(
                ray.direction().dot(axes[0]),
                ray.direction().dot(axes[1]),
                ray.direction().dot(axes[2]),
            );
            let mut best: Option<(f32, Vec3, Vec3)> = None;
            // Side wall.
            let qa = ld.x * ld.x + ld.z * ld.z;
            let qb = 2.0 * (lo.x * ld.x + lo.z * ld.z);
            let qc = lo.x * lo.x + lo.z * lo.z - radius * radius;
            if qa > 1.0e-10 {
                let disc = qb * qb - 4.0 * qa * qc;
                if disc >= 0.0 {
                    let t = (-qb - disc.sqrt()) / (2.0 * qa);
                    if (0.0..=max_distance).contains(&t) {
                        let y = lo.y + ld.y * t;
                        if y.abs() <= half_height {
                            let lx = lo.x + ld.x * t;
                            let lz = lo.z + ld.z * t;
                            let normal = (axes[0] * lx + axes[2] * lz)
                                .try_normalize()
                                .unwrap_or(-ray.direction());
                            best = Some((t, ray.point_at(t), normal));
                        }
                    }
                }
            }
            // Top & bottom caps.
            if ld.y.abs() > 1.0e-8 {
                for sign in [-1.0_f32, 1.0] {
                    let cap_y = sign * half_height;
                    let t = (cap_y - lo.y) / ld.y;
                    let limit = best.map_or(max_distance, |hit| hit.0);
                    if (0.0..=limit).contains(&t) {
                        let lx = lo.x + ld.x * t;
                        let lz = lo.z + ld.z * t;
                        if lx * lx + lz * lz <= radius * radius {
                            best = Some((t, ray.point_at(t), axes[1] * sign));
                        }
                    }
                }
            }
            best
        }
    }
}
