use std::collections::BTreeMap;

use nara_core::{Aabb3d, Affine3A, EntityUuid, Ray3d, Vec3};
use nara_reflect::Schema;
use nara_scene::{
    authoring::{AuthoringSpatialSnapshot, SceneDocument, SceneEntity, SpatialSnapshotEntity},
    components::{Collider3dSource, Sensor3d},
    spatial::Transform,
};

mod contacts;
mod raycast;
use contacts::{segment_to_shape, shapes_overlap_depth};
use raycast::raycast_colliders;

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
        let sample = |step: usize| {
            let t = step as f32 / sample_count as f32;
            let center = start_center.lerp(end_center, t);
            self.check_capsule_against(
                &colliders,
                CapsuleProbe3d::new(center, half_height, radius),
                ignore,
            )
        };
        let mut tightest = sample(0);
        for step in 1..=sample_count {
            if !tightest.clear {
                break;
            }
            let report = sample(step);
            if !report.clear || report.clearance < tightest.clearance {
                tightest = report;
            }
        }
        tightest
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
        let seg_a = probe.center - Vec3::Y * probe.half_height;
        let seg_b = probe.center + Vec3::Y * probe.half_height;
        let mut worst_clearance = f32::INFINITY;
        let mut nearest = None;

        for collider in colliders {
            if Some(collider.entity) == ignore {
                continue;
            }
            let (_, contact) = segment_to_shape(seg_a, seg_b, &collider.shape);
            let clearance = contact.signed_distance - probe.radius;
            if clearance < worst_clearance {
                worst_clearance = clearance;
                nearest = Some((collider.entity, contact));
            }
        }
        let block = nearest.filter(|_| worst_clearance < -self.overlap_tolerance);
        CapsuleClearanceReport3d {
            probe_center: probe.center,
            clear: block.is_none(),
            clearance: worst_clearance,
            clearance_deficit: if block.is_some() {
                (-worst_clearance).max(0.0)
            } else {
                0.0
            },
            blocking_entity: nearest.map(|(id, _)| id),
            contact_point: block.map(|(_, contact)| contact.closest_point),
            contact_normal: block.map(|(_, contact)| contact.outward_normal),
            block_kind: block.map(|(_, contact)| classify_clearance_block(contact.outward_normal)),
        }
    }
}

impl SpatialQueryProvider for LocalSceneSpatialQuery {
    fn support(&self, placement: PlacementQuery<'_>) -> SpatialQueryResult {
        SceneGeometry::new(*self, placement).support(placement)
    }

    fn overlap(&self, placement: PlacementQuery<'_>) -> SpatialQueryResult {
        SceneGeometry::new(*self, placement).overlap(placement)
    }

    fn reachability(&self, placement: PlacementQuery<'_>) -> SpatialQueryResult {
        NoopSpatialQueryProvider.reachability(placement)
    }
}

/// The frame map is consumed during construction. Keep solid colliders in scene order
/// for deterministic ray ties, and retain the disposition of non-solid targets.
pub(super) struct SceneGeometry {
    query: LocalSceneSpatialQuery,
    colliders: Vec<LocalCollider3d>,
    targets: BTreeMap<EntityUuid, Result<usize, SpatialQueryResult>>,
}

impl SceneGeometry {
    pub(super) fn new(query: LocalSceneSpatialQuery, placement: PlacementQuery<'_>) -> Self {
        let scene = placement.proposed_scene;
        let frames = snapshot_world_affines(scene, placement.proposed);
        let mut colliders = Vec::new();
        let mut targets = BTreeMap::new();
        for row in &scene.entities {
            let entry = match build_entity_collider(row, frames.get(&row.id).copied().flatten()) {
                EntityColliderState::Resolved(collider) => {
                    let index = colliders.len();
                    colliders.push(collider);
                    Ok(index)
                }
                EntityColliderState::Missing => continue,
                EntityColliderState::Sensor => Err(SpatialQueryResult::Clear),
                EntityColliderState::ExternalMesh => Err(SpatialQueryResult::Unknown {
                    reason: "entity uses external mesh collider unavailable to local CPU query"
                        .into(),
                }),
                EntityColliderState::Invalid(reason) => Err(SpatialQueryResult::Unknown { reason }),
            };
            targets.insert(row.id, entry);
        }
        Self {
            query,
            colliders,
            targets,
        }
    }

    fn target(&self, entity: EntityUuid) -> Result<&LocalCollider3d, SpatialQueryResult> {
        match self.targets.get(&entity) {
            Some(Ok(index)) => Ok(&self.colliders[*index]),
            Some(Err(result)) => Err(result.clone()),
            None => Err(SpatialQueryResult::Unknown {
                reason: "entity has no authored 3D collider geometry".into(),
            }),
        }
    }
}

impl SpatialQueryProvider for SceneGeometry {
    fn reachability(&self, placement: PlacementQuery<'_>) -> SpatialQueryResult {
        self.query.reachability(placement)
    }

    fn support(&self, placement: PlacementQuery<'_>) -> SpatialQueryResult {
        let entity = placement.entity.entity;
        let target = match self.target(entity) {
            Ok(target) => target,
            Err(result) => return result,
        };
        if self.colliders.len() <= 1 {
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
        let max_dist = self.query.max_support_gap.max(0.0) + lift;
        if let Some(hit) = raycast_colliders(&self.colliders, ray, max_dist, Some(entity))
            && hit.normal.y >= 0.5
        {
            return SpatialQueryResult::Clear;
        }
        SpatialQueryResult::Conflict {
            detail: format!(
                "no supporting surface within {:.2}m below entity",
                self.query.max_support_gap
            ),
        }
    }

    fn overlap(&self, placement: PlacementQuery<'_>) -> SpatialQueryResult {
        let entity = placement.entity.entity;
        let target = match self.target(entity) {
            Ok(target) => target,
            Err(result) => return result,
        };
        let mut uncertain = false;
        let mut deepest: Option<(&LocalCollider3d, f32)> = None;
        for other in &self.colliders {
            if other.entity == entity {
                continue;
            }
            let depth = shapes_overlap_depth(&target.shape, &other.shape);
            if depth > self.query.overlap_tolerance {
                if target.sheared || other.sheared {
                    uncertain = true;
                } else if deepest.is_none_or(|(_, best)| depth > best) {
                    deepest = Some((other, depth));
                }
            }
        }
        if let Some((other, depth)) = deepest {
            SpatialQueryResult::Conflict {
                detail: format!(
                    "overlaps '{}' ({}) by {depth:.3}m",
                    other.name, other.entity
                ),
            }
        } else if uncertain {
            SpatialQueryResult::Unknown {
                reason: "sheared collider bounds overlap without an exact narrow-phase test".into(),
            }
        } else {
            SpatialQueryResult::Clear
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
    Cylinder(LocalCylinder3d),
}

#[derive(Debug, Clone, Copy)]
struct LocalCylinder3d {
    center: Vec3,
    axes: [Vec3; 3],
    half_height: f32,
    radius: f32,
}

impl LocalCylinder3d {
    fn half_extents(self) -> Vec3 {
        Vec3::new(self.radius, self.half_height, self.radius)
    }
}

fn project_axes(vector: Vec3, axes: [Vec3; 3]) -> Vec3 {
    Vec3::new(
        vector.dot(axes[0]),
        vector.dot(axes[1]),
        vector.dot(axes[2]),
    )
}

impl LocalColliderShape3d {
    fn world_aabb(&self) -> Aabb3d {
        let (center, extent) = match *self {
            Self::Obb {
                center,
                axes,
                half_extents,
            } => (center, box_extent(axes, half_extents)),
            Self::Sphere { center, radius } => (center, Vec3::splat(radius)),
            Self::Capsule { a, b, radius } => {
                let min = a.min(b) - Vec3::splat(radius);
                let max = a.max(b) + Vec3::splat(radius);
                return Aabb3d::new(min, max)
                    .unwrap_or_else(|| Aabb3d::new(a, a).expect("finite endpoint"));
            }
            Self::Cylinder(c) => (c.center, box_extent(c.axes, c.half_extents())),
        };
        Aabb3d::from_center_half_extents(center, extent)
            .unwrap_or_else(|| Aabb3d::new(center, center).expect("finite center"))
    }
}

fn box_extent(axes: [Vec3; 3], half: Vec3) -> Vec3 {
    axes[0].abs() * half.x + axes[1].abs() * half.y + axes[2].abs() * half.z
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

#[cfg(test)]
thread_local! {
    pub(super) static SCENE_PREPARATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn snapshot_world_affines(
    scene: &SceneDocument,
    snapshot: &AuthoringSpatialSnapshot,
) -> BTreeMap<EntityUuid, Option<Affine3A>> {
    #[cfg(test)]
    SCENE_PREPARATIONS.set(SCENE_PREPARATIONS.get() + 1);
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
    resolve_world_transforms(scene, frames)
}

fn resolve_world_transforms(
    scene: &SceneDocument,
    mut resolved: BTreeMap<EntityUuid, Option<Affine3A>>,
) -> BTreeMap<EntityUuid, Option<Affine3A>> {
    let by_id: BTreeMap<EntityUuid, &SceneEntity> =
        scene.entities.iter().map(|row| (row.id, row)).collect();
    let mut chain = Vec::new();

    for row in &scene.entities {
        if resolved.contains_key(&row.id) {
            continue;
        }
        let mut cursor = Some(row.id);
        let mut base = Some(Affine3A::IDENTITY);
        while let Some(id) = cursor {
            if let Some(&cached) = resolved.get(&id) {
                base = cached;
                break;
            }
            let Some(&entity_row) = by_id.get(&id) else {
                base = None;
                break;
            };
            // A second visit before unwinding marks a cycle. All its descendants stay unresolved.
            resolved.insert(id, None);
            chain.push(entity_row);
            cursor = entity_row.parent;
        }
        let mut current = base;
        for entity_row in chain.drain(..).rev() {
            current = current.and_then(|parent| {
                let local = match entity_row.typed::<Transform>() {
                    Ok(Some(transform)) => transform,
                    Ok(None) => Transform::IDENTITY,
                    Err(_) => return None,
                };
                let composed = parent * local.affine();
                composed.is_finite().then_some(composed)
            });
            resolved.insert(entity_row.id, current);
        }
    }
    resolved
}

fn extract_scene_colliders(scene: &SceneDocument) -> Vec<LocalCollider3d> {
    let frames = resolve_world_transforms(scene, BTreeMap::new());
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
        "cuboid" if orthogonal => LocalColliderShape3d::Obb {
            center,
            axes,
            half_extents: source.half_extents * Vec3::new(sx, sy, sz),
        },
        "cylinder_y" if orthogonal => LocalColliderShape3d::Cylinder(LocalCylinder3d {
            center,
            axes,
            half_height: source.half_height * sy,
            radius: source.radius * sx.max(sz),
        }),
        "cuboid" | "cylinder_y" => {
            let (kind, half) = if source.shape == "cuboid" {
                ("cuboid", source.half_extents)
            } else {
                (
                    "cylinder",
                    Vec3::new(source.radius, source.half_height, source.radius),
                )
            };
            let Some(aabb) = Aabb3d::from_center_half_extents(Vec3::ZERO, half)
                .and_then(|bounds| bounds.transformed(world))
            else {
                return EntityColliderState::Invalid(format!("non-finite {kind} collider bounds"));
            };
            LocalColliderShape3d::Obb {
                center: aabb.center(),
                axes: [Vec3::X, Vec3::Y, Vec3::Z],
                half_extents: aabb.half_extents(),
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
