pub(super) mod bvh;
mod multi;
use nara_asset::{
    Asset, AssetResolver, AssetServer, AssetSlot, AssetStates, Assets,
    model::{AlphaMode, Material3dAsset, MeshAsset, MeshTopology},
};
use nara_core::{Aabb3d, Affine3A, Mat3, Ray3d, Vec3};
use nara_ecs::{
    Entity, Has, Query, Res, SystemParam,
    bevy_ecs::system::{ParamBuilder, SystemParamBuilder},
};
use nara_render_data::{CameraPresentationPoses, RenderLayers};
use nara_render_frame::{
    PresentedMeshDraw, PresentedMeshPick3d, PresentedMeshes3d, PresentedRay3d,
};
use nara_scene::spatial::{GlobalTransform, InheritedVisibility, MorphWeights3d};

use super::{PresentedSceneView, RayPickHit3d};
use crate::origin::OriginDomains;
use nara_render_data_3d::{LodGroup3d, Mesh3d, MultiMesh3d, SkinnedMesh, StandardMaterial};

pub use nara_render_data_3d::Pickable3d;

type MeshInstance = (
    Entity,
    &'static Mesh3d,
    &'static GlobalTransform,
    &'static InheritedVisibility,
    Option<&'static StandardMaterial>,
    Option<&'static RenderLayers>,
    Has<LodGroup3d>,
);

type MultiMeshHost = (
    Entity,
    &'static MultiMesh3d,
    &'static GlobalTransform,
    &'static InheritedVisibility,
    Option<&'static StandardMaterial>,
    Option<&'static RenderLayers>,
    Option<&'static MorphWeights3d>,
    Option<&'static SkinnedMesh>,
);

#[derive(SystemParam)]
#[system_param(builder)]
pub(super) struct MeshPicker<'w, 's> {
    meshes: Query<'w, 's, MeshInstance>,
    multi_meshes: Query<'w, 's, MultiMeshHost>,
    mesh_assets: Option<Res<'w, Assets<MeshAsset>>>,
    material_assets: Option<Res<'w, Assets<Material3dAsset>>>,
    asset_server: Option<Res<'w, AssetServer>>,
    asset_states: Option<Res<'w, AssetStates>>,
    pickable: Query<'w, 's, &'static Pickable3d>,
    pub(super) enabled: Query<'w, 's, Entity>,
    presented: Option<Res<'w, PresentedMeshes3d>>,
    presentation: Option<Res<'w, CameraPresentationPoses>>,
    pub(super) origins: OriginDomains<'w, 's>,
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
    pub(super) fn builder() -> impl SystemParamBuilder<MeshPicker<'static, 'static>> + Send + Sync {
        MeshPickerBuilder {
            meshes: ParamBuilder,
            multi_meshes: ParamBuilder,
            mesh_assets: ParamBuilder,
            material_assets: ParamBuilder,
            asset_server: ParamBuilder,
            asset_states: ParamBuilder,
            pickable: ParamBuilder,
            enabled: ParamBuilder,
            presented: ParamBuilder,
            presentation: ParamBuilder,
            origins: OriginDomains::builder(),
        }
    }

    pub(super) fn instance_revision(&self, entity: Entity, index: usize) -> Option<u64> {
        let (_, multi, ..) = self.multi_meshes.get(entity).ok()?;
        (index < multi.visible_instances().len()).then(|| multi.instances.revision())
    }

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
        presented: Option<PresentedSceneView>,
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
        presented: Option<PresentedSceneView>,
    ) -> Option<f32> {
        self.closest_view(ray, max_distance, Some(layers), presented, true)
            .map(|hit| hit.distance)
    }

    fn closest_view(
        &self,
        ray: Ray3d,
        max_distance: f32,
        layers: Option<RenderLayers>,
        presented: Option<PresentedSceneView>,
        depth: bool,
    ) -> Option<RayPickHit3d> {
        if !max_distance.is_finite() || max_distance < 0.0 {
            return None;
        }
        let mut closest = Closest {
            ray: MeshRay::direct(ray),
            distance: max_distance,
            hit: None,
            trees: bvh::QueryBvhs::default(),
        };
        if let Some(PresentedSceneView {
            ray: ray_info,
            draws: Some(draws),
            shift,
            ..
        }) = presented
        {
            closest.ray.source = ray_info.ray;
            closest.ray.submitted = true;
            let candidates = draws.iter().filter_map(|draw| {
                if (!depth && !self.enabled.contains(draw.entity()))
                    || layers.is_some_and(|layers| !draw.layers().intersects(layers.into()))
                    || !draw.covers_pixel(ray_info.raster_position)
                {
                    return None;
                }
                // Depth still describes the displayed frame. Only selectable identities need to
                // resolve against the current instance buffer.
                let index = draw.instance_index().map(|index| index as usize);
                if !depth
                    && let Some(index) = index
                    && self.instance_revision(draw.entity(), index) != draw.instance_revision()
                {
                    return None;
                }
                Some((
                    Candidate {
                        entity: draw.entity(),
                        mesh: draw.mesh(),
                        transform: draw.transform(),
                        surface: Self::surface(
                            draw.pickable().map(|mode| match mode {
                                PresentedMeshPick3d::Bounds => Pickable3d::Bounds,
                                PresentedMeshPick3d::Triangles => Pickable3d::Triangles,
                            }),
                            depth,
                            draw.alpha(),
                            draw.double_sided(),
                        )?,
                    },
                    index.zip(draw.instance_revision()),
                ))
            });
            for (candidate, index) in candidates {
                closest.ray.shift = shift.for_entity(candidate.entity, &self.origins);
                closest.test(candidate, index);
            }
        } else {
            for candidate in self.authored(layers, depth, presented.is_some()) {
                closest.ray.shift = presented.map_or([0.; 3], |view| {
                    view.shift.for_entity(candidate.entity, &self.origins)
                });
                closest.test(candidate, None);
            }
            self.authored_instances(layers, depth, &mut closest, presented);
        }
        closest.hit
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
                let surface = Self::surface(
                    self.pickable.get(entity).ok().copied(),
                    depth,
                    material.map_or(AlphaMode::Opaque, |material| material.alpha_mode),
                    material.is_some_and(|material| material.double_sided),
                )?;
                Some(Candidate {
                    entity,
                    mesh,
                    transform: self
                        .presentation
                        .as_deref()
                        .map_or_else(|| global.affine(), |poses| poses.resolve(entity, global)),
                    surface,
                })
            },
        )
    }

    fn authored_instances(
        &self,
        layers: Option<RenderLayers>,
        depth: bool,
        closest: &mut Closest,
        presented: Option<PresentedSceneView>,
    ) {
        for (entity, multi, global, visibility, standard, render_layers, weights, skin) in
            &self.multi_meshes
        {
            // A manual view has no frozen instance records. After a revision
            // change only other hosts may receive this already sampled edge.
            if presented.is_some_and(|view| view.stale_instances == Some(entity))
                || !visibility.get()
                || multi.visible_instances().is_empty()
                || layers.is_some_and(|layers| {
                    !render_layers
                        .copied()
                        .unwrap_or(RenderLayers(multi.layers))
                        .intersects(layers)
                })
            {
                continue;
            }
            let assets = self.mesh_assets.as_deref();
            let resolved = AssetResolver::resolve_from(
                Some(&multi.mesh),
                self.asset_server.as_deref(),
                self.asset_states.as_deref(),
                assets,
            );
            let Some(mesh) = resolved.value else {
                continue;
            };
            let material = self
                .resident_asset(self.material_assets.as_deref(), multi.material.as_ref())
                .or_else(|| {
                    self.resident_asset(
                        self.material_assets.as_deref(),
                        standard.map(|material| &material.0),
                    )
                })
                .map(Material3dAsset::descriptor);
            let Some(surface) = Self::surface(
                self.pickable.get(entity).ok().copied(),
                depth,
                material.map_or(AlphaMode::Opaque, |material| material.alpha_mode),
                material.is_some_and(|material| material.double_sided),
            ) else {
                continue;
            };
            let host = Candidate {
                entity,
                mesh,
                transform: self
                    .presentation
                    .as_deref()
                    .map_or_else(|| global.affine(), |poses| poses.resolve(entity, global)),
                surface,
            };
            let revision = resolved
                .handle
                .filter(|_| !mesh.morph_targets().is_empty())
                .zip(assets)
                .map(|(handle, assets)| assets.slot_revision(handle));
            closest.ray.shift =
                presented.map_or([0.; 3], |view| view.shift.for_entity(entity, &self.origins));
            multi::visit(closest, host, multi, weights, skin, revision);
        }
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
        precision: Option<Pickable3d>,
        depth: bool,
        alpha: AlphaMode,
        double_sided: bool,
    ) -> Option<Surface> {
        if depth {
            return (alpha == AlphaMode::Opaque).then_some(Surface::Triangles { double_sided });
        }
        Some(match precision? {
            Pickable3d::Bounds => Surface::Bounds,
            Pickable3d::Triangles => Surface::Triangles { double_sided: true },
        })
    }
}

/// Read-only diagnostic cast for a host whose pose and layers the caller already resolved.
/// Uses the same opt-in precision as pointer picks.
pub fn cast_multi_mesh_3d(
    world: &nara_ecs::World,
    entity: Entity,
    transform: Affine3A,
    ray: Ray3d,
    max_distance: f32,
) -> Option<RayPickHit3d> {
    let surface = MeshPicker::surface(
        world.get::<Pickable3d>(entity).copied(),
        false,
        AlphaMode::Opaque,
        false,
    )?;
    cast_multi_surface(world, entity, transform, ray, max_distance, surface)
}

/// Sightlines test opaque geometry independently of pointer pickability.
pub fn cast_multi_mesh_occluder_3d(
    world: &nara_ecs::World,
    entity: Entity,
    transform: Affine3A,
    ray: Ray3d,
    max_distance: f32,
) -> Option<RayPickHit3d> {
    let multi = world.get::<MultiMesh3d>(entity)?;
    let material = AssetResolver::resolve(world, multi.material.as_ref())
        .value
        .or_else(|| {
            AssetResolver::resolve(world, world.get::<StandardMaterial>(entity).map(|m| &m.0)).value
        })
        .map(Material3dAsset::descriptor);
    let surface = MeshPicker::surface(
        None,
        true,
        material.map_or(AlphaMode::Opaque, |m| m.alpha_mode),
        material.is_some_and(|m| m.double_sided),
    )?;
    cast_multi_surface(world, entity, transform, ray, max_distance, surface)
}

fn cast_multi_surface(
    world: &nara_ecs::World,
    entity: Entity,
    transform: Affine3A,
    ray: Ray3d,
    max_distance: f32,
    surface: Surface,
) -> Option<RayPickHit3d> {
    if !max_distance.is_finite() || max_distance < 0. {
        return None;
    }
    let multi = crate::enabled_entity(world, entity)?.get::<MultiMesh3d>()?;
    let resolved = AssetResolver::resolve(world, Some(&multi.mesh));
    let mesh = resolved.value?;
    let revision = resolved
        .handle
        .filter(|_| !mesh.morph_targets().is_empty())
        .zip(world.get_resource::<Assets<MeshAsset>>())
        .map(|(handle, assets)| assets.slot_revision(handle));
    let mut closest = Closest {
        ray: MeshRay::direct(ray),
        distance: max_distance,
        hit: None,
        trees: bvh::QueryBvhs::default(),
    };
    multi::visit(
        &mut closest,
        Candidate {
            entity,
            mesh,
            transform,
            surface,
        },
        multi,
        world.get::<MorphWeights3d>(entity),
        world.get::<SkinnedMesh>(entity),
        revision,
    );
    closest.hit
}

#[derive(Clone, Copy)]
struct MeshRay {
    source: Ray3d,
    shift: [f64; 3],
    submitted: bool,
}

impl MeshRay {
    fn direct(source: Ray3d) -> Self {
        Self {
            source,
            shift: [0.; 3],
            submitted: false,
        }
    }

    // Frozen draws intersect in the presentation basis. Authored geometry already
    // lives in the new basis, including its broad-phase instance bounds.
    fn geometry_origin(self) -> [f64; 3] {
        let origin = self.source.origin().as_dvec3().to_array();
        if self.submitted {
            origin
        } else {
            crate::origin::add(origin, self.shift)
        }
    }
}

struct Closest {
    ray: MeshRay,
    distance: f32,
    hit: Option<RayPickHit3d>,
    trees: bvh::QueryBvhs,
}

impl Closest {
    // Unrepresentable bounds cannot safely reject geometry. Use the same inclusive limit at
    // every level, including when the exact distance rounds down to the current best f32.
    fn overlaps(&self, world: Option<Aabb3d>) -> bool {
        world.is_none_or(|bounds| {
            intersect_bounds(
                bounds,
                self.ray.geometry_origin(),
                self.ray.source.direction().as_dvec3().to_array(),
                f64::from(self.distance.next_up()),
            )
            .is_some()
        })
    }

    fn test(&mut self, candidate: Candidate<'_>, instance: Option<(usize, u64)>) {
        if matches!(candidate.surface, Surface::Triangles { .. })
            && candidate.mesh.topology() != MeshTopology::TriangleList
        {
            return;
        }
        if !self.overlaps(candidate.mesh.bounds().transformed(candidate.transform)) {
            return;
        }
        let Some(mut hit) = cast_mesh(candidate, Some(&mut self.trees), self.ray, self.distance)
        else {
            return;
        };
        if let Some((index, revision)) = instance {
            hit.instance_index = Some(index);
            hit.instance_revision = Some(revision);
        }
        if self.hit.is_none_or(|best| {
            hit.distance
                .total_cmp(&best.distance)
                .then(hit.entity.cmp(&best.entity))
                .then(hit.instance_index.cmp(&best.instance_index))
                .is_lt()
        }) {
            self.distance = hit.distance;
            self.hit = Some(hit);
        }
    }
}

fn cast_mesh(
    Candidate {
        entity,
        mesh,
        surface,
        transform: world_from_local,
    }: Candidate<'_>,
    trees: Option<&mut bvh::QueryBvhs>,
    ray: MeshRay,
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

    let world_direction = ray.source.direction().as_dvec3();
    let relative = crate::origin::subtract(
        ray.geometry_origin(),
        world_from_local.translation.as_dvec3().to_array(),
    );
    let local_origin = local_from_world.mul_vec3(relative.into());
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
            let mut test = |ordinal: u32, vertices: [u32; 3], best_t: &mut f64| {
                let [first, second, third] = vertices.map(|index| mesh.positions()[index as usize]);
                let first = first.as_dvec3();
                let first_edge = second.as_dvec3() - first;
                let second_edge = third.as_dvec3() - first;
                let normal = first_edge.cross(second_edge);
                let determinant = -normal.dot(local_direction);
                if !determinant.is_finite()
                    || determinant == 0.0
                    || (!double_sided && determinant < 0.0)
                {
                    return;
                }

                let offset = local_origin - first;
                let distance = normal.dot(offset) / determinant;
                if !(0.0..=limit).contains(&distance)
                    || closest.is_some_and(|(best, _, index)| {
                        distance > best || (distance == best && ordinal >= index)
                    })
                {
                    return;
                }
                // Keep barycentric weights scaled by the determinant at shared edges.
                let side = determinant.signum();
                let first_weight = offset.dot(local_direction.cross(second_edge)) * side;
                let second_weight = local_direction.dot(offset.cross(first_edge)) * side;
                if first_weight >= 0.0
                    && second_weight >= 0.0
                    && first_weight + second_weight <= determinant.abs()
                {
                    closest = Some((distance, normal * side, ordinal));
                    *best_t = distance;
                }
            };
            if let Some(trees) = trees
                && bvh::eligible(mesh)
            {
                trees.visit(
                    mesh,
                    local_origin.to_array(),
                    local_direction.to_array(),
                    limit,
                    test,
                );
            } else {
                let mut best_t = limit;
                for (ordinal, vertices) in mesh.draw_triangles().enumerate() {
                    test(ordinal as u32, vertices, &mut best_t);
                }
            }
            let (distance, normal, _) = closest?;
            (distance, normal)
        }
    };

    let normal = local_from_world.transpose() * normal;
    let max_component = normal.abs().max_element();
    if !normal.is_finite() || max_component == 0.0 {
        return None;
    }
    let normal = (normal / max_component).normalize().as_vec3();
    let distance = distance.abs();
    let point = super::shifted_point(ray.source, distance, ray.shift);
    let distance = distance as f32;
    (distance <= max_distance && point.is_finite()).then_some(RayPickHit3d {
        entity,
        instance_index: None,
        instance_revision: None,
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

#[cfg(test)]
#[path = "../../tests/unit/picking3d/mesh/tests.rs"]
pub(super) mod tests;
