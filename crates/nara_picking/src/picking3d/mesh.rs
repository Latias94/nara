use nara_asset::{
    Asset, AssetResolver, AssetServer, AssetSlot, AssetStates, Assets,
    model::{AlphaMode, Indices, Material3dAsset, MeshAsset, MeshTopology},
};
use nara_core::{Aabb3d, Affine3A, Mat3, Ray3d, Vec3};
use nara_ecs::{Component, Entity, Has, Query, Res, SystemParam, bevy_ecs::entity::Entities};
use nara_render_core::{PresentedMeshDraw, PresentedMeshes3d, PresentedRay3d};
use nara_render_data::RenderLayers;
use nara_scene::spatial::{GlobalTransform3d, InheritedVisibility};

use super::RayPickHit3d;
use nara_render_data::{LodGroup3d, Mesh3d, MultiMesh3d, StandardMaterial};

/// Opts a visible mesh into ray picking. Submitted views use their recorded draw geometry.
/// Direct world rays use the authored mesh and its propagated world transform.
/// Visible `MultiMesh3d` instances report their host entity.
/// Both modes use bind-pose positions without skinning or morph deformation.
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
    Has<LodGroup3d>,
);

type MultiMeshHost = (
    Entity,
    &'static MultiMesh3d,
    &'static GlobalTransform3d,
    &'static InheritedVisibility,
    Option<&'static StandardMaterial>,
    Option<&'static RenderLayers>,
);

#[derive(SystemParam)]
pub(super) struct MeshPicker<'w, 's> {
    meshes: Query<'w, 's, MeshInstance>,
    multi_meshes: Query<'w, 's, MultiMeshHost>,
    mesh_assets: Option<Res<'w, Assets<MeshAsset>>>,
    material_assets: Option<Res<'w, Assets<Material3dAsset>>>,
    asset_server: Option<Res<'w, AssetServer>>,
    asset_states: Option<Res<'w, AssetStates>>,
    pickable: Query<'w, 's, (Entity, &'static Pickable3d)>,
    entities: &'w Entities,
    presented: Option<Res<'w, PresentedMeshes3d>>,
}

#[derive(Clone, Copy)]
enum Surface {
    Bounds,
    Triangles { double_sided: bool },
}

#[derive(Clone, Copy)]
struct Candidate<'a> {
    entity: Entity,
    mesh: &'a MeshAsset,
    transform: Affine3A,
    surface: Surface,
}

impl MeshPicker<'_, '_> {
    /// Reads the geometry and basis of a matching submitted view under a single lock.
    pub(super) fn with_presented_draws<R>(
        &self,
        ray: PresentedRay3d,
        query: impl FnOnce(&[PresentedMeshDraw], [f64; 3]) -> R,
    ) -> Option<R> {
        self.presented.as_ref()?.with_view(ray, query)
    }

    /// Uses an inclusive limit and orders equal reported distances by entity.
    pub(super) fn cast(
        &self,
        ray: Ray3d,
        max_distance: f32,
        layers: Option<RenderLayers>,
        presented: Option<(PresentedRay3d, Option<&[PresentedMeshDraw]>)>,
    ) -> Option<RayPickHit3d> {
        self.closest_view(ray, max_distance, layers, presented, false)
    }

    /// Tests opaque bind-pose triangles with the material's face culling. Masked and blended
    /// materials are skipped. A solid collider can independently occlude through its shape.
    pub(super) fn occluder_distance(
        &self,
        ray: Ray3d,
        max_distance: f32,
        layers: RenderLayers,
        presented: Option<(PresentedRay3d, Option<&[PresentedMeshDraw]>)>,
    ) -> Option<f32> {
        self.closest_view(ray, max_distance, Some(layers), presented, true)
            .map(|hit| hit.distance)
    }

    fn closest_view(
        &self,
        ray: Ray3d,
        max_distance: f32,
        layers: Option<RenderLayers>,
        presented: Option<(PresentedRay3d, Option<&[PresentedMeshDraw]>)>,
        depth: bool,
    ) -> Option<RayPickHit3d> {
        if let Some((ray_info, Some(draws))) = presented {
            let candidates = draws.iter().filter_map(|draw| {
                if !self.entities.contains(draw.entity())
                    || layers.is_some_and(|layers| !draw.layers().intersects(layers.into()))
                    || !draw.covers_pixel(ray_info.raster_position)
                {
                    return None;
                }
                Some(Candidate {
                    entity: draw.entity(),
                    mesh: draw.mesh(),
                    transform: draw.transform(),
                    surface: self.surface(
                        draw.entity(),
                        depth,
                        draw.alpha(),
                        draw.double_sided(),
                    )?,
                })
            });
            return self.closest(ray_info.ray, ray.origin(), max_distance, candidates);
        }
        self.closest(
            ray,
            ray.origin(),
            max_distance,
            self.authored(layers, depth, presented.is_some())
                .chain(self.authored_instances(layers, depth)),
        )
    }

    fn authored(
        &self,
        layers: Option<RenderLayers>,
        depth: bool,
        skip_lod: bool,
    ) -> impl Iterator<Item = Candidate<'_>> {
        self.meshes.iter().filter_map(
            move |(entity, mesh, global, visibility, material, mesh_layers, lod)| {
                if !visibility.get()
                    || (lod && skip_lod)
                    || layers.is_some_and(|layers| {
                        !mesh_layers.copied().unwrap_or_default().intersects(layers)
                    })
                {
                    return None;
                }
                let mesh = self.resident_asset(self.mesh_assets.as_deref(), Some(&mesh.0))?;
                let material = self
                    .resident_asset(
                        self.material_assets.as_deref(),
                        material.map(|material| &material.0),
                    )
                    .map(Material3dAsset::descriptor);
                let surface = self.surface(
                    entity,
                    depth,
                    material.map_or(AlphaMode::Opaque, |material| material.alpha_mode),
                    material.is_some_and(|material| material.double_sided),
                )?;
                Some(Candidate {
                    entity,
                    mesh,
                    transform: global.affine(),
                    surface,
                })
            },
        )
    }

    fn authored_instances(
        &self,
        layers: Option<RenderLayers>,
        depth: bool,
    ) -> impl Iterator<Item = Candidate<'_>> {
        self.multi_meshes
            .iter()
            .filter_map(
                move |(entity, multi, global, visibility, standard, render_layers)| {
                    let instances = multi.visible_instances();
                    if !visibility.get()
                        || instances.is_empty()
                        || layers.is_some_and(|layers| {
                            !render_layers
                                .copied()
                                .unwrap_or(RenderLayers(multi.layers))
                                .intersects(layers)
                        })
                    {
                        return None;
                    }
                    let mesh =
                        self.resident_asset(self.mesh_assets.as_deref(), Some(&multi.mesh))?;
                    let material = self
                        .resident_asset(self.material_assets.as_deref(), multi.material.as_ref())
                        .or_else(|| {
                            self.resident_asset(
                                self.material_assets.as_deref(),
                                standard.map(|material| &material.0),
                            )
                        })
                        .map(Material3dAsset::descriptor);
                    let surface = self.surface(
                        entity,
                        depth,
                        material.map_or(AlphaMode::Opaque, |material| material.alpha_mode),
                        material.is_some_and(|material| material.double_sided),
                    )?;
                    let parent = global.affine();
                    Some(instances.iter().map(move |instance| Candidate {
                        entity,
                        mesh,
                        transform: parent * instance.transform,
                        surface,
                    }))
                },
            )
            .flatten()
    }

    fn resident_asset<'a, T: Asset>(
        &self,
        assets: Option<&'a Assets<T>>,
        slot: Option<&'a AssetSlot<T>>,
    ) -> Option<&'a T> {
        AssetResolver::resolve_from(
            slot,
            self.asset_server.as_deref(),
            self.asset_states.as_deref(),
            assets,
        )
        .value
    }

    fn surface(
        &self,
        entity: Entity,
        depth: bool,
        alpha: AlphaMode,
        double_sided: bool,
    ) -> Option<Surface> {
        if depth {
            return (alpha == AlphaMode::Opaque).then_some(Surface::Triangles { double_sided });
        }
        let (_, precision) = self.pickable.get(entity).ok()?;
        Some(match precision {
            Pickable3d::Bounds => Surface::Bounds,
            Pickable3d::Triangles => Surface::Triangles { double_sided: true },
        })
    }

    fn closest<'a>(
        &self,
        ray: Ray3d,
        hit_origin: Vec3,
        max_distance: f32,
        meshes: impl Iterator<Item = Candidate<'a>>,
    ) -> Option<RayPickHit3d> {
        if !max_distance.is_finite() || max_distance < 0.0 {
            return None;
        }
        let origin = ray.origin().as_dvec3().to_array();
        let direction = ray.direction().as_dvec3().to_array();
        let limit = f64::from(max_distance.next_up());
        let mut closest: Option<RayPickHit3d> = None;
        for candidate in meshes {
            if matches!(candidate.surface, Surface::Triangles { .. })
                && candidate.mesh.topology() != MeshTopology::TriangleList
            {
                continue;
            }
            let distance = closest.map_or(max_distance, |hit| hit.distance);
            if candidate
                .mesh
                .bounds()
                .transformed(candidate.transform)
                .is_some_and(|bounds| {
                    intersect_bounds(
                        bounds,
                        origin,
                        direction,
                        limit.min(f64::from(distance.next_up())),
                    )
                    .is_none()
                })
            {
                continue;
            }
            let Some(hit) = cast_mesh(
                candidate.entity,
                candidate.mesh,
                candidate.surface,
                candidate.transform,
                ray,
                hit_origin,
                distance,
            ) else {
                continue;
            };
            if closest.is_none_or(|best| {
                hit.distance
                    .total_cmp(&best.distance)
                    .then(hit.entity.cmp(&best.entity))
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
    hit_origin: Vec3,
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
    let point = (hit_origin.as_dvec3() + world_direction * distance).as_vec3();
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
#[path = "../../tests/unit/picking3d/mesh/tests.rs"]
pub(super) mod tests;
