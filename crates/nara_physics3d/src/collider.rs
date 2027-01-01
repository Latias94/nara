use std::sync::Arc;

use nara_asset::{convex_hull::ConvexHullSetAsset, model::MeshTopology};
use nara_core::{Affine3A, Mat3, Quat, Vec3};
use nara_ecs::Component;
#[cfg(feature = "rapier")]
use nara_physics::CollisionGroups3d;

use nara_scene::{
    components::{MeshCollider3d, MeshColliderMode},
    spatial::Transform,
};
#[cfg(feature = "rapier")]
use rapier3d::{
    math::{Pose, Vector},
    parry::{shape::TriMeshFlags, utils::Array2},
    prelude::{Group, InteractionGroups, InteractionTestMode, SharedShape},
};

use crate::backend::CompoundCollider3dInner;
#[cfg(feature = "rapier")]
use crate::native_vector;
#[cfg(feature = "rapier")]
use crate::positive_finite;
use crate::{PhysicsError3d, PhysicsPose3d};

mod triangulate;

pub use triangulate::ColliderMesh3d;

/// One collision shape in scene units, centered at the entity's origin by default.
///
/// A parent can change the world translation. Orientation composes the authored rotations along
/// the hierarchy. Collider dimensions are independent of the scene's visual scale and shear.
/// Add [`ColliderOffset3d`] to offset the shape from the entity's origin.
#[derive(Component, Clone, Debug, PartialEq)]
#[component(summary_tick)]
#[require(Transform)]
pub enum Collider3d {
    Cuboid {
        half_extents: Vec3,
    },
    Sphere {
        radius: f32,
    },
    /// `half_height` is half the distance between the cap centers along local Y.
    CapsuleY {
        half_height: f32,
        radius: f32,
    },
    /// `half_height` is half the height along local Y.
    CylinderY {
        half_height: f32,
        radius: f32,
    },
    /// A closed, convex volume computed from local points.
    ConvexHull {
        points: Arc<[Vec3]>,
    },
    /// Indexed local triangles. Attach to a static or kinematic body.
    TriMesh {
        vertices: Arc<[Vec3]>,
        indices: Arc<[[u32; 3]]>,
    },
    /// A height grid centered on the local XZ plane. Attach to a static or kinematic body.
    Heightfield {
        /// Number of samples along Z, at least two.
        rows: usize,
        /// Number of samples along X, at least two.
        columns: usize,
        /// Heights ordered by Z row, then X column, with exactly `rows * columns` samples.
        heights: Arc<[f32]>,
        /// Packed row-major cell mask. Bit zero removes the first XZ cell.
        holes: Option<Arc<[u8]>>,
        /// Full width along X, height multiplier along Y, and full depth along Z.
        scale: Vec3,
    },
}

impl Collider3d {
    /// Canonical row-major cell bits. Invalid lengths and empty masks mean solid ground.
    #[must_use]
    pub fn canonical_heightfield_holes(
        rows: usize,
        columns: usize,
        mask: &[u8],
    ) -> Option<std::borrow::Cow<'_, [u8]>> {
        let cells = rows.checked_sub(1)?.checked_mul(columns.checked_sub(1)?)?;
        if mask.len() != cells.div_ceil(8) {
            return None;
        }
        let (&last, prefix) = mask.split_last()?;
        let tail = cells % 8;
        let clean = if tail == 0 {
            last
        } else {
            last & ((1u8 << tail) - 1)
        };
        if clean == 0 && prefix.iter().all(|&b| b == 0) {
            return None;
        }
        let mut bytes = std::borrow::Cow::Borrowed(mask);
        if clean != last {
            bytes.to_mut()[prefix.len()] = clean;
        }
        Some(bytes)
    }

    /// Creates a cuboid from its full size along each axis.
    #[must_use]
    pub fn cuboid(full_size: Vec3) -> Self {
        Self::cuboid_half(full_size * 0.5)
    }

    /// Creates a cuboid from its half extents along each axis.
    #[must_use]
    pub const fn cuboid_half(half_extents: Vec3) -> Self {
        Self::Cuboid { half_extents }
    }

    #[must_use]
    pub const fn sphere(radius: f32) -> Self {
        Self::Sphere { radius }
    }

    /// Creates a capsule with cap centers at `±half_height` on local Y.
    #[must_use]
    pub const fn capsule_y(half_height: f32, radius: f32) -> Self {
        Self::CapsuleY {
            half_height,
            radius,
        }
    }

    /// Creates a cylinder with a full height of `2 * half_height` on local Y.
    #[must_use]
    pub const fn cylinder_y(half_height: f32, radius: f32) -> Self {
        Self::CylinderY {
            half_height,
            radius,
        }
    }

    /// Builds a local collider and composed world pose from an authored rest-pose mesh collider,
    /// baking the residual non-rigid affine (scale/shear/reflection) identically to fixed physics.
    pub fn from_mesh_collider(
        source: &MeshCollider3d,
        world_from_local: Affine3A,
        world_rotation: Quat,
    ) -> Result<(Self, PhysicsPose3d), PhysicsError3d> {
        let pose =
            PhysicsPose3d::new(world_from_local.translation.into(), world_rotation).validated()?;
        let residual =
            Mat3::from_quat(pose.rotation.conjugate()) * Mat3::from(world_from_local.matrix3);
        let (shape, local_offset) = collider_from_mesh_pose(source, residual)?;
        Ok((shape, pose.compose(local_offset)?))
    }

    pub(crate) fn is_concave(&self) -> bool {
        matches!(self, Self::TriMesh { .. } | Self::Heightfield { .. })
    }

    #[cfg(feature = "rapier")]
    pub(crate) fn native_shape(&self) -> Result<SharedShape, PhysicsError3d> {
        let shape = match self {
            Self::Cuboid { half_extents } if positive_vector(*half_extents) => {
                SharedShape::cuboid(half_extents.x, half_extents.y, half_extents.z)
            }
            Self::Sphere { radius } if positive_finite(*radius) => SharedShape::ball(*radius),
            Self::CapsuleY {
                half_height,
                radius,
            } if positive_finite(*half_height) && positive_finite(*radius) => {
                SharedShape::capsule_y(*half_height, *radius)
            }
            Self::CylinderY {
                half_height,
                radius,
            } if positive_finite(*half_height) && positive_finite(*radius) => {
                SharedShape::cylinder(*half_height, *radius)
            }
            Self::ConvexHull { points }
                if points.len() >= 4 && points.iter().all(|point| point.is_finite()) =>
            {
                let points: Vec<_> = points.iter().copied().map(native_vector).collect();
                SharedShape::convex_hull(&points).ok_or(PhysicsError3d::InvalidCollider)?
            }
            Self::TriMesh { vertices, indices } => trimesh(vertices, indices)?,
            Self::Heightfield {
                holes,
                rows,
                columns,
                heights,
                scale,
            } => heightfield(*rows, *columns, heights, holes.as_deref(), *scale)?,
            _ => return Err(PhysicsError3d::InvalidCollider),
        };
        validate_shape_pose(&shape, &Pose::IDENTITY)?;
        if !self.is_concave() {
            let mass = shape.mass_properties(1.0);
            let inertia = mass.principal_inertia();
            if !positive_finite(mass.mass())
                || !mass.local_com.is_finite()
                || !inertia.is_finite()
                || inertia.min_element() <= 0.0
            {
                return Err(PhysicsError3d::InvalidCollider);
            }
        }
        Ok(shape)
    }
}

#[cfg(test)]
#[test]
fn primitive_constructors_preserve_shape_dimensions() {
    let half_extents = Vec3::new(1.0, 2.0, 3.0);
    let cuboid = Collider3d::Cuboid { half_extents };
    assert_eq!(Collider3d::cuboid(2.0 * half_extents), cuboid);
    assert_eq!(Collider3d::cuboid_half(half_extents), cuboid);
    assert_eq!(Collider3d::sphere(0.5), Collider3d::Sphere { radius: 0.5 });
    assert_eq!(
        Collider3d::capsule_y(1.5, 0.5),
        Collider3d::CapsuleY {
            half_height: 1.5,
            radius: 0.5
        }
    );
    assert_eq!(
        Collider3d::cylinder_y(1.5, 0.5),
        Collider3d::CylinderY {
            half_height: 1.5,
            radius: 0.5
        }
    );
}

/// Moves or rotates a collider relative to its body, in scene units without visual scale.
/// On a mesh bounds collider this pose is composed before the generated bounds offset.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq)]
#[component(summary_tick)]
pub struct ColliderOffset3d(pub PhysicsPose3d);

/// Convex parts attached as a single collider with shared material and collision groups.
#[derive(Component, Clone, Debug)]
#[component(summary_tick)]
#[require(Transform)]
pub struct CompoundCollider3d {
    parts: Arc<[(PhysicsPose3d, Collider3d)]>,
    pub(crate) inner: CompoundCollider3dInner,
}

impl PartialEq for CompoundCollider3d {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.parts, &other.parts) || self.parts == other.parts
    }
}

impl CompoundCollider3d {
    /// Validates and builds a nonempty compound from the parts' local poses and shapes.
    pub fn new(
        parts: impl Into<Arc<[(PhysicsPose3d, Collider3d)]>>,
    ) -> Result<Self, PhysicsError3d> {
        let parts = parts.into();
        if parts.is_empty() || u32::try_from(parts.len()).is_err() {
            return Err(PhysicsError3d::InvalidCollider);
        }
        let inner = CompoundCollider3dInner::new(&parts)?;
        Ok(Self { parts, inner })
    }

    /// Builds a compound from cooked hulls, applying the supplied mesh-to-body affine maps.
    /// Recentering each part keeps the convex hull builder independent of distant mesh origins.
    pub fn from_hull_sets<'a>(
        sets: impl IntoIterator<Item = (&'a ConvexHullSetAsset, Affine3A)>,
    ) -> Result<Self, PhysicsError3d> {
        let parts: Arc<[_]> = sets
            .into_iter()
            .flat_map(|(set, affine)| {
                set.hulls().iter().map(move |hull| {
                    let center = hull.bounds.center();
                    let pose = PhysicsPose3d {
                        translation: affine.transform_point3(center),
                        ..PhysicsPose3d::IDENTITY
                    };
                    let points = hull
                        .vertices
                        .iter()
                        .map(|&vertex| affine.transform_vector3(vertex - center))
                        .collect();
                    (pose, Collider3d::ConvexHull { points })
                })
            })
            .collect();
        Self::new(parts)
    }

    /// Decomposes a triangle soup into a deterministic convex-hull compound using `baryx-vhacd`.
    #[cfg(feature = "baryx")]
    pub fn decompose_trimesh(
        vertices: &[Vec3],
        indices: &[[u32; 3]],
        max_hulls: usize,
    ) -> Result<Self, PhysicsError3d> {
        let bx_verts: Vec<baryx_3d::Vec3> = vertices
            .iter()
            .copied()
            .map(crate::backend::baryx::to_bx_vec3)
            .collect();
        let params = baryx_vhacd::VhacdParams {
            max_convex_hulls: max_hulls.clamp(1, 256),
            ..Default::default()
        };
        let output = baryx_vhacd::decompose_mesh(&bx_verts, indices, &params)
            .map_err(|_| PhysicsError3d::InvalidCollider)?;
        let parts: Vec<(PhysicsPose3d, Collider3d)> = output
            .hulls
            .into_iter()
            .map(|hull| {
                let points: Arc<[Vec3]> = hull
                    .vertices()
                    .iter()
                    .copied()
                    .map(crate::backend::baryx::from_bx_vec3)
                    .collect();
                (PhysicsPose3d::IDENTITY, Collider3d::ConvexHull { points })
            })
            .collect();
        Self::new(parts)
    }

    pub fn parts(&self) -> &[(PhysicsPose3d, Collider3d)] {
        &self.parts
    }

    /// Iterates each convex part paired with its composed world pose.
    pub fn world_parts(
        &self,
        pose: PhysicsPose3d,
    ) -> Result<impl Iterator<Item = (PhysicsPose3d, &Collider3d)> + '_, PhysicsError3d> {
        let world = pose.validated()?;
        Ok(self.parts.iter().map(move |(local, part)| {
            (
                PhysicsPose3d::new(
                    world.translation + world.rotation * local.translation,
                    world.rotation * crate::normalize_rotation(local.rotation),
                ),
                part,
            )
        }))
    }
}

#[cfg(feature = "rapier")]
pub(crate) fn build_rapier_compound(
    parts: &[(PhysicsPose3d, Collider3d)],
) -> Result<SharedShape, PhysicsError3d> {
    let native = parts.iter().map(|(local, part)| {
        if part.is_concave() {
            return Err(PhysicsError3d::InvalidCollider);
        }
        let pose = local.native()?;
        let shape = part.native_shape()?;
        validate_shape_pose(&shape, &pose)?;
        Ok((pose, shape))
    });
    let shape = SharedShape::compound(native.collect::<Result<Vec<_>, _>>()?);
    validate_shape_pose(&shape, &Pose::IDENTITY)?;
    let mass = shape.mass_properties(1.0);
    let inertia = mass.principal_inertia();
    if !positive_finite(mass.mass())
        || !mass.local_com.is_finite()
        || !inertia.is_finite()
        || inertia.min_element() <= 0.0
    {
        return Err(PhysicsError3d::InvalidCollider);
    }
    Ok(shape)
}

#[cfg(feature = "rapier")]
pub(crate) fn collider_from_mesh(
    source: &MeshCollider3d,
    residual: Mat3,
) -> Result<(Collider3d, Pose), PhysicsError3d> {
    let (shape, offset) = collider_from_mesh_pose(source, residual)?;
    Ok((shape, offset.native()?))
}

pub(crate) fn collider_from_mesh_pose(
    source: &MeshCollider3d,
    residual: Mat3,
) -> Result<(Collider3d, PhysicsPose3d), PhysicsError3d> {
    if !residual.is_finite() {
        return Err(PhysicsError3d::InvalidCollider);
    }
    let mesh = &source.mesh;
    match source.mode {
        MeshColliderMode::Bounds => {
            let bounds = mesh
                .bounds()
                .transformed(Affine3A::from_mat3(residual))
                .ok_or(PhysicsError3d::InvalidCollider)?;
            // Keep zero-thickness source bounds queryable, including planar meshes.
            let half_extents = bounds.half_extents().max(Vec3::splat(0.0005));
            let offset = PhysicsPose3d::new(bounds.center(), Quat::IDENTITY);
            Ok((Collider3d::Cuboid { half_extents }, offset))
        }
        MeshColliderMode::TriMesh if mesh.topology() == MeshTopology::TriangleList => {
            let vertices: Arc<[Vec3]> = mesh
                .positions()
                .iter()
                .map(|&vertex| residual * vertex)
                .collect();
            let reflected = residual.determinant() < 0.0;
            let mut indices = mesh.indices().iter();
            let mut triangles = Vec::with_capacity(mesh.indices().len() / 3);
            while let (Some(a), Some(b), Some(c)) = (indices.next(), indices.next(), indices.next())
            {
                let vertex = |index: u32| {
                    vertices
                        .get(index as usize)
                        .copied()
                        .ok_or(PhysicsError3d::InvalidCollider)
                };
                let (va, vb, vc) = (vertex(a)?, vertex(b)?, vertex(c)?);
                let area_squared = (vb - va).cross(vc - va).length_squared();
                if !area_squared.is_finite() {
                    return Err(PhysicsError3d::InvalidCollider);
                }
                if area_squared > 0.0 {
                    triangles.push(if reflected { [a, c, b] } else { [a, b, c] });
                }
            }
            Ok((
                Collider3d::TriMesh {
                    vertices,
                    indices: triangles.into(),
                },
                PhysicsPose3d::IDENTITY,
            ))
        }
        MeshColliderMode::TriMesh => Err(PhysicsError3d::InvalidCollider),
    }
}

#[cfg(feature = "rapier")]
fn positive_vector(value: Vec3) -> bool {
    value.is_finite() && value.min_element() > 0.0
}

#[cfg(feature = "rapier")]
fn trimesh(vertices: &[Vec3], indices: &[[u32; 3]]) -> Result<SharedShape, PhysicsError3d> {
    if u32::try_from(indices.len()).is_err()
        || !nara_scene::components::Collider3dSource::valid_trimesh(vertices, indices)
    {
        return Err(PhysicsError3d::InvalidCollider);
    }
    let vertices = vertices.iter().copied().map(native_vector).collect();
    SharedShape::trimesh_with_flags(vertices, indices.to_vec(), TriMeshFlags::FIX_INTERNAL_EDGES)
        .map_err(|_| PhysicsError3d::InvalidCollider)
}

#[cfg(feature = "rapier")]
fn heightfield(
    rows: usize,
    columns: usize,
    heights: &[f32],
    holes: Option<&[u8]>,
    scale: Vec3,
) -> Result<SharedShape, PhysicsError3d> {
    if rows < 2
        || columns < 2
        || rows.checked_mul(columns) != Some(heights.len())
        || u32::try_from(heights.len()).is_err()
        || !positive_vector(scale)
        || heights.iter().any(|height| !(height * scale.y).is_finite())
    {
        return Err(PhysicsError3d::InvalidCollider);
    }
    let triangles = ((rows - 1) * (columns - 1)).checked_mul(2);
    if triangles.is_none_or(|count| u32::try_from(count).is_err()) {
        return Err(PhysicsError3d::InvalidCollider);
    }
    let samples = Array2::from_fn(rows, columns, |z, x| heights[z * columns + x]);
    use rapier3d::parry::shape::{HeightField, HeightFieldCellStatus};
    let mut field = HeightField::new(samples, native_vector(scale));
    if let Some(mask) = holes {
        let cells = (rows - 1) * (columns - 1);
        if mask.len() != cells.div_ceil(8) {
            return Err(PhysicsError3d::InvalidCollider);
        }
        for i in 0..cells {
            if mask[i / 8] & (1 << (i % 8)) != 0 {
                field.set_cell_status(
                    i / (columns - 1),
                    i % (columns - 1),
                    HeightFieldCellStatus::CELL_REMOVED,
                );
            }
        }
    }
    Ok(SharedShape::new(field))
}

#[cfg(feature = "rapier")]
pub(crate) fn validate_shape_pose(shape: &SharedShape, pose: &Pose) -> Result<(), PhysicsError3d> {
    let bounds = shape.compute_aabb(pose);
    let extents = bounds.extents();
    let required_axes = if shape.is_convex() { 3 } else { 2 };
    if bounds.mins.is_finite()
        && bounds.maxs.is_finite()
        && bounds.center().is_finite()
        && nara_physics::has_finite_squared_length(extents.to_array())
        && extents.min_element() >= 0.0
        && extents.cmpgt(Vector::ZERO).bitmask().count_ones() >= required_axes
    {
        Ok(())
    } else {
        Err(PhysicsError3d::InvalidCollider)
    }
}

#[cfg(feature = "rapier")]
pub(crate) fn native_groups(groups: CollisionGroups3d) -> InteractionGroups {
    InteractionGroups::new(
        Group::from_bits_retain(groups.memberships.0),
        Group::from_bits_retain(groups.filters.0),
        InteractionTestMode::And,
    )
}
