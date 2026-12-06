use std::{collections::BTreeSet, ops::Range, sync::Arc};

use nara::{
    asset::{
        Assets,
        model::{Indices, MaterialAlphaMode, MeshAsset, MeshTopology, ModelAsset},
    },
    core::{Aabb3d, Affine3A, EntityUuid, Vec3},
    ecs::{Entity, EntityRef, Or, With, World},
    render_core::ExtractedView,
    render3d::{
        Camera3d, CameraShading3d, Gpu3dPass, LodGroup3d, Material3d, Mesh3d, ModelInstance3d,
        ModelScene3d, RenderLayers, StandardMaterial,
    },
    scene::{
        SceneManager,
        spatial::{ChildOf, Children, Frustum, GlobalTransform3d, InheritedVisibility},
    },
};

use crate::wire::{
    CaptureMissingMatProbe, CaptureMissingMaterial, CaptureMissingMaterialReason, CaptureSomMapping,
};

const MAX_MATERIAL_FINDINGS: usize = 256;

pub struct SceneMeshes {
    meshes: Vec<SceneMesh>,
}

#[derive(Clone)]
pub struct SceneMesh {
    pub entity: Entity,
    pub uuid: Option<EntityUuid>,
    pub mesh: Option<Arc<MeshAsset>>,
    pub transform: Affine3A,
    bounds: Option<Aabb3d>,
    layers: RenderLayers,
    pub unsupported_geometry: bool,
    pub blended: bool,
    pub cull_back: bool,
    unassigned_material: bool,
    custom_material: bool,
}

impl SceneMeshes {
    pub fn freeze(world: &mut World) -> Self {
        let mut query = world.query_filtered::<EntityRef, Or<(With<Mesh3d>, With<LodGroup3d>)>>();
        let unassigned = model_primitives_using_default(world);
        let manager = world.resource::<SceneManager>();
        let mut meshes: Vec<_> = query
            .iter(world)
            .filter_map(|entity| {
                let transform = entity.get::<GlobalTransform3d>()?.affine();
                if !transform.is_finite()
                    || entity
                        .get::<InheritedVisibility>()
                        .is_some_and(|visibility| !visibility.get())
                {
                    return None;
                }
                let mesh = entity.get::<Mesh3d>().map(|mesh| Arc::clone(&mesh.0));
                let base = entity
                    .get::<StandardMaterial>()
                    .map(|material| material.0.descriptor());
                let custom_material = entity.contains::<Material3d>();
                let uuid = std::iter::successors(Some(entity.id()), |&child| {
                    world.get::<ChildOf>(child).map(ChildOf::parent)
                })
                .find_map(|ancestor| {
                    manager
                        .address_of(world, ancestor)
                        .map(|address| address.entity)
                });
                let unsupported_geometry = entity.contains::<LodGroup3d>()
                    || custom_material
                    || mesh.as_ref().is_some_and(|mesh| {
                        mesh.topology() != MeshTopology::TriangleList
                            || mesh.attributes().skin.is_some()
                            || !mesh.morph_targets().is_empty()
                    });
                let bounds = (!unsupported_geometry)
                    .then(|| mesh.as_ref()?.bounds().transformed(transform))
                    .flatten();
                Some(SceneMesh {
                    entity: entity.id(),
                    uuid,
                    mesh,
                    transform,
                    bounds,
                    layers: entity.get::<RenderLayers>().copied().unwrap_or_default(),
                    unsupported_geometry,
                    blended: base.is_some_and(|material| {
                        matches!(material.alpha_mode, MaterialAlphaMode::Blend)
                    }),
                    cull_back: base.is_none_or(|material| !material.double_sided),
                    unassigned_material: !custom_material
                        && (base.is_none() || unassigned.contains(&entity.id())),
                    custom_material,
                })
            })
            .collect();
        meshes.sort_unstable_by_key(|mesh| (mesh.uuid, mesh.entity.to_bits()));
        Self { meshes }
    }

    /// Mirrors the stock layer and rigid-mesh frustum filters. Dynamic geometry is kept for
    /// coverage diagnostics without guessing its animated or per-view bounds.
    pub fn visible<'a>(
        &'a self,
        world: &World,
        view: &ExtractedView,
    ) -> impl Iterator<Item = &'a SceneMesh> + use<'a> {
        let layers = world
            .get::<RenderLayers>(view.camera_entity)
            .copied()
            .unwrap_or_default();
        let frustum = view
            .mapping_3d()
            .and_then(|mapping| Frustum::from_clip_matrix(mapping.world_to_clip_matrix()));
        self.meshes.iter().filter(move |mesh| {
            mesh.layers.intersects(layers)
                && mesh
                    .bounds
                    .zip(frustum)
                    .is_none_or(|(bounds, frustum)| frustum.intersects_aabb(bounds))
        })
    }

    pub fn mapping(&self) -> Vec<CaptureSomMapping> {
        let uuids: BTreeSet<_> = self.meshes.iter().filter_map(|mesh| mesh.uuid).collect();
        uuids
            .into_iter()
            .enumerate()
            .map(|(index, entity_uuid)| CaptureSomMapping {
                id: (index + 1) as u32,
                entity_uuid,
            })
            .collect()
    }

    pub fn missing_materials(
        &self,
        world: &World,
        view: &ExtractedView,
        renderer: &Gpu3dPass,
    ) -> CaptureMissingMatProbe {
        let mut report = CaptureMissingMatProbe::default();
        if view.mapping_3d().is_none() {
            report.unavailable_reason =
                Some("material fallback inspection requires a 3D mesh view".into());
            return report;
        }
        for mesh in self.visible(world, view) {
            report.checked_meshes += 1;
            let reason = if mesh.custom_material
                && renderer.material_pipeline_error(mesh.entity).is_some()
            {
                report.fallback_pipeline_meshes += 1;
                CaptureMissingMaterialReason::FallbackPipeline
            } else if mesh.unassigned_material && mesh.mesh.is_some() {
                report.unassigned_meshes += 1;
                CaptureMissingMaterialReason::Unassigned
            } else if mesh.mesh.is_none() {
                report.unresolved_meshes += 1;
                CaptureMissingMaterialReason::LodUnobserved
            } else {
                continue;
            };
            if report.findings.len() < MAX_MATERIAL_FINDINGS {
                report.findings.push(CaptureMissingMaterial {
                    entity_uuid: mesh.uuid.map(|uuid| uuid.to_string()),
                    reason,
                });
            } else {
                report.truncated = true;
            }
        }
        report
    }
}

fn model_primitives_using_default(world: &mut World) -> BTreeSet<Entity> {
    let mut query = world.query::<(&ModelScene3d, &ModelInstance3d)>();
    let models = world.resource::<Assets<ModelAsset>>();
    let mut missing = BTreeSet::new();
    for (model, instance) in query.iter(world) {
        if model.overrides.material.is_some() {
            continue;
        }
        let Some(asset) = models.get(model.model) else {
            continue;
        };
        for node in asset.nodes() {
            let Some(children) = instance
                .node(node.id)
                .and_then(|node| world.get::<Children>(node))
            else {
                continue;
            };
            // ModelScene3d publishes the node's primitives in source order among its children.
            let draws = children
                .iter()
                .copied()
                .filter(|&child| world.get::<Mesh3d>(child).is_some());
            for (draw, primitive) in draws.zip(&node.primitives) {
                if primitive.material.is_none() {
                    missing.insert(draw);
                }
            }
        }
    }
    missing
}

pub fn wireframe(world: &World, view: &ExtractedView) -> bool {
    world
        .get::<Camera3d>(view.camera_entity)
        .is_some_and(|camera| camera.shading == CameraShading3d::Wireframe)
}

impl SceneMesh {
    pub fn triangles(&self) -> impl Iterator<Item = (u32, [Vec3; 3])> + '_ {
        self.mesh.iter().flat_map(move |mesh| {
            let index_at = |index: usize| match mesh.indices() {
                Indices::U16(indices) => usize::from(indices[index]),
                Indices::U32(indices) => indices[index] as usize,
            };
            draw_ranges(mesh).flat_map(move |range| {
                range.step_by(3).map(move |first| {
                    let points = [first, first + 1, first + 2].map(|index| {
                        self.transform
                            .transform_point3(mesh.positions()[index_at(index as usize)])
                    });
                    (first / 3, points)
                })
            })
        })
    }
}

fn draw_ranges(mesh: &MeshAsset) -> impl Iterator<Item = Range<u32>> + '_ {
    mesh.submeshes()
        .is_empty()
        .then_some(0..mesh.indices().len() as u32)
        .into_iter()
        .chain(
            mesh.submeshes()
                .iter()
                .map(|range| range.first_index..range.first_index + range.index_count),
        )
}
