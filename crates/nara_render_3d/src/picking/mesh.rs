use std::cell::RefCell;

use nara_asset::model::{Indices, MaterialAlphaMode, MeshAsset, MeshTopology};
use nara_core::{Aabb3d, Affine3A, Mat3, Ray3d, Vec3};
use nara_ecs::{Component, Entity, Local, Query, SystemParam, With, bevy_ecs::query::Has};
use nara_render_core::RenderLayers;
use nara_scene::spatial::{GlobalTransform3d, InheritedVisibility};

use super::RayPickHit3d;
use crate::{Mesh3d, StandardMaterial, lod::LodCulled3d};

/// Opts a visible [`Mesh3d`] into ray picking using its propagated world transform.
///
/// Picking reads the current [`GlobalTransform3d`] and requires visible [`InheritedVisibility`].
/// Both modes use the asset's bind-pose positions, without skinning or morph deformation.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Pickable3d {
    /// Intersects the mesh's local AABB. Normals point outward, and rays starting inside
    /// report the exit surface.
    #[default]
    Bounds,
    /// Intersects indexed triangles from either side, with geometric normals opposing the ray
    /// direction. Non-triangle topologies are skipped.
    Triangles,
}

type MeshInstance = (
    Entity,
    &'static Mesh3d,
    &'static GlobalTransform3d,
    &'static InheritedVisibility,
    Option<&'static StandardMaterial>,
    Option<&'static RenderLayers>,
    Has<LodCulled3d>,
);

#[derive(SystemParam)]
pub(super) struct MeshPicker<'w, 's> {
    meshes: Query<'w, 's, MeshInstance>,
    pickable: Query<'w, 's, (Entity, &'static Pickable3d), With<Mesh3d>>,
    candidates: Local<'s, RefCell<Vec<Candidate>>>,
}

#[derive(Clone, Copy)]
enum Surface {
    Bounds,
    Triangles { double_sided: bool },
}

struct Candidate {
    entry: f32,
    entity: Entity,
    surface: Surface,
}

impl MeshPicker<'_, '_> {
    /// Uses an inclusive limit and orders equal reported distances by entity.
    pub(super) fn cast(
        &self,
        ray: Ray3d,
        max_distance: f32,
        layers: Option<RenderLayers>,
    ) -> Option<RayPickHit3d> {
        let meshes = self.pickable.iter().filter_map(|(entity, precision)| {
            let (_, mesh, global, visibility, _, mesh_layers, lod_culled) =
                self.meshes.get(entity).ok()?;
            if !visibility.get()
                || lod_culled
                || layers.is_some_and(|view_layers| {
                    !mesh_layers
                        .copied()
                        .unwrap_or_default()
                        .intersects(view_layers)
                })
            {
                return None;
            }
            let surface = match precision {
                Pickable3d::Bounds => Surface::Bounds,
                Pickable3d::Triangles => Surface::Triangles { double_sided: true },
            };
            Some((entity, mesh, global, surface))
        });
        self.closest(ray, max_distance, meshes)
    }

    /// Tests opaque bind-pose triangles with the material's face culling, including the default
    /// material used by the renderer for a bare mesh. Gameplay bounds may enclose empty space.
    /// Masked and blended materials are skipped because CPU raycasts cannot evaluate fragment
    /// coverage. A visible solid collider can still occlude a panel through its own shape.
    pub(super) fn occluder_distance(
        &self,
        ray: Ray3d,
        max_distance: f32,
        layers: RenderLayers,
    ) -> Option<f32> {
        let meshes = self.meshes.iter().filter_map(
            |(entity, mesh, global, visibility, material, mesh_layers, lod_culled)| {
                let material = material.map(|material| material.0.descriptor());
                if !visibility.get()
                    || lod_culled
                    || !mesh_layers.copied().unwrap_or_default().intersects(layers)
                    || material.is_some_and(|desc| desc.alpha_mode != MaterialAlphaMode::Opaque)
                {
                    return None;
                }
                let double_sided = material.is_some_and(|desc| desc.double_sided);
                Some((entity, mesh, global, Surface::Triangles { double_sided }))
            },
        );
        self.closest(ray, max_distance, meshes)
            .map(|hit| hit.distance)
    }

    fn closest<'a>(
        &self,
        ray: Ray3d,
        max_distance: f32,
        meshes: impl Iterator<Item = (Entity, &'a Mesh3d, &'a GlobalTransform3d, Surface)>,
    ) -> Option<RayPickHit3d> {
        if !max_distance.is_finite() || max_distance < 0.0 {
            return None;
        }
        let origin = ray.origin().as_dvec3().to_array();
        let direction = ray.direction().as_dvec3().to_array();
        let limit = f64::from(max_distance.next_up());
        let mut candidates = self.candidates.borrow_mut();
        candidates.clear();
        candidates.extend(meshes.filter_map(|(entity, mesh, global, surface)| {
            if matches!(surface, Surface::Triangles { .. })
                && mesh.0.topology() != MeshTopology::TriangleList
            {
                return None;
            }
            let entry = match mesh.0.bounds().transformed(global.affine()) {
                Some(bounds) => intersect_bounds(bounds, origin, direction, limit)?
                    .enter
                    .0
                    .max(0.0) as f32,
                // An enclosing world AABB may overflow even when part of the mesh is reachable.
                None => 0.0,
            };
            Some(Candidate {
                entry,
                entity,
                surface,
            })
        }));
        candidates
            .sort_unstable_by(|a, b| a.entry.total_cmp(&b.entry).then(a.entity.cmp(&b.entity)));

        let mut closest: Option<RayPickHit3d> = None;
        for candidate in &*candidates {
            let limit = closest.map_or(max_distance, |hit| hit.distance);
            if candidate.entry > limit {
                break;
            }
            let Ok((_, mesh, global, _, _, _, _)) = self.meshes.get(candidate.entity) else {
                continue;
            };
            let Some(hit) = cast_mesh(
                candidate.entity,
                &mesh.0,
                candidate.surface,
                global.affine(),
                ray,
                limit,
            ) else {
                continue;
            };
            if closest.as_ref().is_none_or(|best_hit| {
                hit.distance
                    .total_cmp(&best_hit.distance)
                    .then_with(|| hit.entity.cmp(&best_hit.entity))
                    .is_lt()
            }) {
                closest = Some(hit);
            }
        }
        closest
    }
}

fn cast_mesh(
    entity: Entity,
    mesh: &MeshAsset,
    surface: Surface,
    world_from_local: Affine3A,
    ray: Ray3d,
    max_distance: f32,
) -> Option<RayPickHit3d> {
    if !world_from_local.is_finite() {
        return None;
    }

    // Widen before taking the determinant so tiny or large scales stay queryable.
    let linear = Mat3::from(world_from_local.matrix3).as_dmat3();
    let determinant = linear.determinant();
    if !determinant.is_finite() || determinant == 0.0 {
        return None;
    }
    let local_from_world = linear.inverse();
    if !local_from_world.is_finite() {
        return None;
    }

    let world_origin = ray.origin().as_dvec3();
    let world_direction = ray.direction().as_dvec3();
    let local_origin = local_from_world * (world_origin - world_from_local.translation.as_dvec3());
    // Preserve the ray parameter in world units through nonuniform scale and shear.
    let local_direction = local_from_world * world_direction;
    if !local_origin.is_finite()
        || !local_direction.is_finite()
        || local_direction == Vec3::ZERO.as_dvec3()
    {
        return None;
    }

    // The final limit and entity tie-break use the same precision as the reported hit.
    let limit = f64::from(max_distance.next_up());
    let bounds = intersect_bounds(
        mesh.bounds(),
        local_origin.to_array(),
        local_direction.to_array(),
        limit,
    )?;
    let (distance, normal) = match surface {
        Surface::Bounds => {
            let (distance, normal) = bounds.surface(limit)?;
            (distance, normal.as_dvec3())
        }
        Surface::Triangles { double_sided } => {
            let mut closest = None;
            for [first, second, third] in triangles(mesh) {
                let first = first.as_dvec3();
                let first_edge = second.as_dvec3() - first;
                let second_edge = third.as_dvec3() - first;
                let normal = first_edge.cross(second_edge);
                let determinant = -normal.dot(local_direction);
                if !determinant.is_finite()
                    || determinant == 0.0
                    || (!double_sided && determinant < 0.0)
                {
                    continue;
                }

                let offset = local_origin - first;
                let distance = normal.dot(offset) / determinant;
                if !(0.0..=limit).contains(&distance)
                    || closest.is_some_and(|(best, _)| distance >= best)
                {
                    continue;
                }
                // Keep barycentric weights scaled by the determinant at shared edges.
                let side = determinant.signum();
                let first_weight = offset.dot(local_direction.cross(second_edge)) * side;
                let second_weight = local_direction.dot(offset.cross(first_edge)) * side;
                if first_weight >= 0.0
                    && second_weight >= 0.0
                    && first_weight + second_weight <= determinant.abs()
                {
                    closest = Some((distance, normal * side));
                }
            }
            closest?
        }
    };

    let normal = local_from_world.transpose() * normal;
    let max_component = normal.abs().max_element();
    if !normal.is_finite() || max_component == 0.0 {
        return None;
    }
    let normal = (normal / max_component).normalize().as_vec3();
    let distance = distance.abs();
    let point = (world_origin + world_direction * distance).as_vec3();
    let distance = distance as f32;
    (distance <= max_distance && point.is_finite()).then_some(RayPickHit3d {
        entity,
        point,
        normal,
        distance,
    })
}

struct BoundsIntersection {
    enter: (f64, Vec3),
    exit: (f64, Vec3),
}

impl BoundsIntersection {
    fn surface(self, limit: f64) -> Option<(f64, Vec3)> {
        let face = if self.enter.0 >= 0.0 {
            self.enter
        } else {
            self.exit
        };
        (0.0..=limit).contains(&face.0).then_some(face)
    }
}

fn intersect_bounds(
    bounds: Aabb3d,
    origin: [f64; 3],
    direction: [f64; 3],
    limit: f64,
) -> Option<BoundsIntersection> {
    let lower = bounds.min().as_dvec3().to_array();
    let upper = bounds.max().as_dvec3().to_array();
    let mut hit = BoundsIntersection {
        enter: (f64::NEG_INFINITY, Vec3::ZERO),
        exit: (f64::INFINITY, Vec3::ZERO),
    };
    for (axis, normal) in [Vec3::X, Vec3::Y, Vec3::Z].into_iter().enumerate() {
        let speed = direction[axis];
        if speed == 0.0 {
            if !(lower[axis]..=upper[axis]).contains(&origin[axis]) {
                return None;
            }
            continue;
        }
        let (near, far, inward) = if speed > 0.0 {
            (lower[axis], upper[axis], normal)
        } else {
            (upper[axis], lower[axis], -normal)
        };
        let enter = (near - origin[axis]) / speed;
        let exit = (far - origin[axis]) / speed;
        if enter > hit.enter.0 {
            hit.enter = (enter, -inward);
        }
        if exit < hit.exit.0 {
            hit.exit = (exit, inward);
        }
        if hit.enter.0 > hit.exit.0 || hit.exit.0 < 0.0 || hit.enter.0 > limit {
            return None;
        }
    }
    Some(hit)
}

fn triangles(mesh: &MeshAsset) -> impl Iterator<Item = [Vec3; 3]> + '_ {
    mesh.submeshes()
        .is_empty()
        .then(|| 0..mesh.indices().len())
        .into_iter()
        .chain(mesh.submeshes().iter().map(|range| {
            let first = range.first_index as usize;
            first..first + range.index_count as usize
        }))
        .flat_map(|range| {
            let (short, wide) = match mesh.indices() {
                Indices::U16(indices) => (indices[range].as_chunks::<3>().0, &[][..]),
                Indices::U32(indices) => (&[][..], indices[range].as_chunks::<3>().0),
            };
            short
                .iter()
                .map(|triangle| triangle.map(u32::from))
                .chain(wide.iter().copied())
        })
        .map(|triangle| triangle.map(|index| mesh.positions()[index as usize]))
}

#[cfg(test)]
mod tests;
