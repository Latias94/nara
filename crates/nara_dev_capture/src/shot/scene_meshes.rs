use std::{
    collections::{BTreeSet, HashMap},
    ops::Range,
    sync::Arc,
};

use nara_animation::ModelInstance3d;

use nara_asset::{
    AssetResolver, AssetSnapshots, Assets, Handle,
    model::{AlphaMode, Indices, MeshAsset, MeshTopology, ModelAsset},
};
use nara_core::{Aabb3d, Affine3A, EntityUuid, Vec3};
use nara_ecs::{Entity, EntityRef, Or, With, World};
use nara_render_3d::{
    Camera, CameraShading3d, Gpu3dPass, LodGroup3d, MaterialBindingError, Mesh3d, ModelScene3d,
    RenderLayers, ShaderMaterial3d, StandardMaterial,
};
use nara_render_core::gpu::{
    GpuContext, RenderPassContext, RenderPresentationHook, RenderViewPass, Renderer, ViewGraph,
    ViewPassResources, ViewStepId, WgpuRenderError, wgpu,
};
use nara_render_core::{
    ExtractedView, RenderFramePacket, RenderFrameTarget, RenderImage2d, RenderViewId,
    ViewPipelineId,
};
use nara_scene::{
    SceneManager,
    spatial::{ChildOf, Children, Frustum, GlobalTransform, InheritedVisibility},
};

use crate::shot::wire::{
    CaptureMissingMatProbe, CaptureMissingMaterial, CaptureMissingMaterialReason, CaptureSomMapping,
};

const MAX_MATERIAL_FINDINGS: usize = 256;

#[derive(Default)]
pub struct SceneMeshes {
    visibility: HashMap<RenderViewId, nara_render_3d::ViewVisibility>,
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
    pub alpha_mode: AlphaMode,
    pub cull_back: bool,
    unassigned_material: bool,
    custom_material: bool,
    custom_issue: Option<CaptureMissingMaterialReason>,
}

impl SceneMeshes {
    pub fn freeze(world: &mut World) -> Self {
        let mut query = world.query_filtered::<EntityRef, Or<(With<Mesh3d>, With<LodGroup3d>)>>();
        let unassigned = model_primitives_using_default(world);
        let manager = world.resource::<SceneManager>();
        let presentation = world.get_resource::<nara_render_data::CameraPresentationPoses>();
        let mut snapshots = AssetSnapshots::default();
        let mut meshes: Vec<_> = query
            .iter(world)
            .filter_map(|entity| {
                let global = entity.get::<GlobalTransform>()?;
                let transform = presentation.map_or_else(
                    || global.affine(),
                    |poses| poses.resolve(entity.id(), global),
                );
                if !transform.is_finite()
                    || entity
                        .get::<InheritedVisibility>()
                        .is_some_and(|visibility| !visibility.get())
                {
                    return None;
                }
                let lod = entity.contains::<LodGroup3d>();
                let mesh = (!lod)
                    .then(|| entity.get::<Mesh3d>())
                    .flatten()
                    .and_then(|mesh| snapshots.resolve(world, &mesh.0));
                let base = entity
                    .get::<StandardMaterial>()
                    .and_then(|material| AssetResolver::resolve(world, Some(&material.0)).value)
                    .map(|material| material.descriptor());
                let explicit = entity.get::<ShaderMaterial3d>();
                let binding = base
                    .and_then(|m| m.custom_shader.as_ref())
                    .filter(|_| explicit.is_none());
                let (candidate, custom_issue) = match binding
                    .map(|b| ShaderMaterial3d::descriptor_candidate(world, b))
                {
                    Some(Ok(None)) => (None, Some(CaptureMissingMaterialReason::MissingResource)),
                    Some(Err(_)) => (None, Some(CaptureMissingMaterialReason::InvalidResource)),
                    Some(Ok(shader)) => (shader, None),
                    None => (None, None),
                };
                let custom = explicit.or(candidate.as_ref());
                let custom_material = custom.is_some() || binding.is_some();
                let uuid = std::iter::successors(Some(entity.id()), |&child| {
                    world.get::<ChildOf>(child).map(ChildOf::parent)
                })
                .take(world.entities().len() as usize)
                .find_map(|ancestor| {
                    manager
                        .address_of(world, ancestor)
                        .map(|address| address.entity)
                });
                let dynamic = lod
                    || mesh.as_ref().is_some_and(|mesh| {
                        mesh.attributes().skin.is_some() || !mesh.morph_targets().is_empty()
                    });
                let bounds = (!dynamic)
                    .then(|| {
                        let bounds = mesh.as_ref()?.bounds().transformed(transform)?;
                        let padding = Vec3::splat(
                            custom.map_or(0.0, |material| material.options().vertex_bounds_padding),
                        );
                        Aabb3d::new(bounds.min() - padding, bounds.max() + padding)
                    })
                    .flatten();
                let unsupported_geometry = dynamic
                    || custom_material
                    || mesh
                        .as_ref()
                        .is_some_and(|mesh| mesh.topology() != MeshTopology::TriangleList);
                Some(SceneMesh {
                    entity: entity.id(),
                    uuid,
                    mesh,
                    transform,
                    bounds,
                    layers: entity.get::<RenderLayers>().copied().unwrap_or_default(),
                    unsupported_geometry,
                    alpha_mode: base.map_or(AlphaMode::Opaque, |material| material.alpha_mode),
                    cull_back: base.is_none_or(|material| !material.double_sided),
                    unassigned_material: !custom_material
                        && (base.is_none() || unassigned.contains(&entity.id())),
                    custom_material,
                    custom_issue,
                })
            })
            .collect();
        meshes.sort_unstable_by_key(|mesh| (mesh.uuid, mesh.entity.to_bits()));
        let visibility = world
            .get_resource::<nara_render_core::ExtractedViews>()
            .into_iter()
            .flat_map(|views| views.as_slice())
            .filter(|view| view.mapping_3d().is_some())
            .map(|view| {
                (
                    view.id,
                    nara_render_3d::ViewVisibility::capture(world, view),
                )
            })
            .collect();
        Self { meshes, visibility }
    }

    /// Mirrors the stock layer and rigid-mesh frustum filters. Dynamic geometry is kept for
    /// coverage diagnostics without guessing its animated or per-view bounds.
    pub fn visible<'a>(
        &'a self,
        view: &ExtractedView,
    ) -> impl Iterator<Item = &'a SceneMesh> + use<'a> {
        let visibility = self
            .visibility
            .get(&view.id)
            .cloned()
            .unwrap_or_else(|| RenderLayers(view.view_layers).into());
        let frustum = view
            .mapping_3d()
            .and_then(|mapping| Frustum::from_clip_matrix(mapping.world_to_clip_matrix()));
        self.meshes.iter().filter(move |mesh| {
            visibility.sees(mesh.entity, mesh.layers)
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

    pub(super) fn missing_materials(
        &self,
        view: &ExtractedView,
        rejection: impl Fn(Entity) -> Option<CaptureMissingMaterialReason>,
    ) -> CaptureMissingMatProbe {
        let mut report = CaptureMissingMatProbe::default();
        for mesh in self.visible(view) {
            report.checked_meshes += 1;
            let reason = if mesh.mesh.is_none() {
                CaptureMissingMaterialReason::LodUnobserved
            } else if mesh.custom_material
                && let Some(reason) = mesh.custom_issue.or_else(|| rejection(mesh.entity))
            {
                reason
            } else if mesh.unassigned_material {
                CaptureMissingMaterialReason::Unassigned
            } else {
                continue;
            };
            record_finding(&mut report, mesh.uuid, reason);
        }
        report
    }
}

fn record_finding(
    report: &mut CaptureMissingMatProbe,
    uuid: Option<EntityUuid>,
    reason: CaptureMissingMaterialReason,
) {
    match reason {
        CaptureMissingMaterialReason::Unassigned => report.unassigned_meshes += 1,
        CaptureMissingMaterialReason::MissingResource => report.missing_resource_meshes += 1,
        CaptureMissingMaterialReason::InvalidResource => report.invalid_resource_meshes += 1,
        CaptureMissingMaterialReason::PipelineRejected => report.rejected_pipeline_meshes += 1,
        CaptureMissingMaterialReason::OtherRejection
        | CaptureMissingMaterialReason::LodUnobserved => report.unresolved_meshes += 1,
    }
    if report.findings.len() < MAX_MATERIAL_FINDINGS {
        report.findings.push(CaptureMissingMaterial {
            entity_uuid: uuid.map(|uuid| uuid.to_string()),
            reason,
        });
    } else {
        report.truncated = true;
    }
}

struct RecordedTargetProbe {
    target: RenderFrameTarget,
    view: ExtractedView,
    rejections: HashMap<Entity, CaptureMissingMaterialReason>,
}

/// Owns the stock view pass while recording material diagnostics for the capture frame.
pub struct MaterialProbePass {
    renderer: Gpu3dPass,
    meshes: Arc<SceneMeshes>,
    recording_enabled: bool,
    recorded: Vec<RecordedTargetProbe>,
    reports: Vec<(RenderFrameTarget, CaptureMissingMatProbe)>,
}

impl MaterialProbePass {
    pub fn stock_pass(&self) -> &Gpu3dPass {
        &self.renderer
    }

    pub fn install(renderer: &mut Renderer) -> Result<(), WgpuRenderError> {
        let passes = renderer.passes_mut();
        let stock = passes
            .view_pass_mut::<Gpu3dPass>(ViewPipelineId::RENDER_3D)
            .ok_or(WgpuRenderError::InvalidTarget(
                "material inspection requires the stock 3D mesh renderer",
            ))?;
        // The registry runs on_removed when freeing the slot. Move the live pass out first.
        let renderer = std::mem::take(stock);
        drop(passes.remove_view_pass(ViewPipelineId::RENDER_3D));
        passes.register_view_pass(
            ViewPipelineId::RENDER_3D,
            Self {
                renderer,
                meshes: Arc::default(),
                recording_enabled: false,
                recorded: Vec::new(),
                reports: Vec::new(),
            },
        )
    }

    pub fn enable_recording(&mut self, meshes: Arc<SceneMeshes>) {
        self.meshes = meshes;
        self.recording_enabled = true;
    }

    pub fn finish(&mut self) {
        for probe in self.recorded.drain(..) {
            let report = self
                .meshes
                .missing_materials(&probe.view, |entity| probe.rejections.get(&entity).copied());
            if let Some((_, existing)) = self
                .reports
                .iter_mut()
                .find(|(saved, _)| *saved == probe.target)
            {
                *existing = report;
            } else {
                self.reports.push((probe.target, report));
            }
        }
    }

    fn snapshot_rejections(&self) -> HashMap<Entity, CaptureMissingMaterialReason> {
        let mut rejections = HashMap::new();
        for mesh in &self.meshes.meshes {
            if mesh.custom_material
                && let Some(error) = self.renderer.material_pipeline_error(mesh.entity)
            {
                rejections.insert(mesh.entity, material_rejection(error));
            }
        }
        rejections
    }

    pub fn take(&mut self, target: RenderFrameTarget) -> Option<CaptureMissingMatProbe> {
        let index = self
            .reports
            .iter()
            .position(|(saved, _)| *saved == target)?;
        Some(self.reports.swap_remove(index).1)
    }
}

impl RenderViewPass for MaterialProbePass {
    fn prepare_device(&mut self, gpu: &GpuContext) {
        self.renderer.prepare_device(gpu);
    }

    fn begin_frame_extraction(
        &mut self,
        world: &World,
        frames: &[&RenderFramePacket],
        complete: bool,
    ) {
        self.renderer
            .begin_frame_extraction(world, frames, complete);
    }

    fn finish_frame_extraction(&mut self, submitted: bool) {
        self.renderer.finish_frame_extraction(submitted);
    }

    fn on_removed(&mut self) {
        self.renderer.on_removed();
    }

    fn begin_frame(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.recorded.clear();
        self.reports.clear();
        self.renderer.begin_frame(world, frames);
    }

    fn begin_target(&mut self, target: RenderFrameTarget) {
        self.renderer.begin_target(target);
    }

    fn abort_frame(&mut self) {
        self.recorded.clear();
        self.reports.clear();
        self.renderer.abort_frame();
    }

    fn finish_unpresented_target(&mut self, frame: &RenderFramePacket, submitted: bool) {
        self.renderer.finish_unpresented_target(frame, submitted);
    }

    fn extract(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        has_consumer: &dyn Fn(RenderViewId, &'static str) -> bool,
    ) {
        self.renderer.extract(world, frame, has_consumer);
    }

    fn frame_image_reads(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        device: &wgpu::Device,
        has_consumer: &dyn Fn(RenderViewId, &'static str) -> bool,
        read: &mut dyn FnMut(Handle<RenderImage2d>),
    ) -> Result<(), WgpuRenderError> {
        self.renderer
            .frame_image_reads(world, frame, device, has_consumer, read)
    }

    fn requires_linear_scene(&self) -> bool {
        self.renderer.requires_linear_scene()
    }

    fn needs_hdr(&self) -> bool {
        self.renderer.needs_hdr()
    }

    fn plan(&self, graph: &mut ViewGraph<'_>, view: &ExtractedView) -> Result<(), WgpuRenderError> {
        self.renderer.plan(graph, view)
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        step: ViewStepId,
        pass: ViewPassResources<'_>,
    ) -> Result<(), WgpuRenderError> {
        self.renderer.record(context, view, step, pass)?;
        if !self.recording_enabled {
            return Ok(());
        }
        let target = context.frame.target();
        let rejections = self.snapshot_rejections();
        if let Some(existing) = self
            .recorded
            .iter_mut()
            .find(|probe| probe.target == target)
        {
            existing.view = *view;
            existing.rejections = rejections;
        } else {
            self.recorded.push(RecordedTargetProbe {
                target,
                view: *view,
                rejections,
            });
        }
        Ok(())
    }

    fn presentation_hook(&mut self) -> Option<&mut dyn RenderPresentationHook> {
        self.renderer.presentation_hook()
    }

    fn clear_caches(&mut self) {
        self.renderer.clear_caches();
    }
}

fn material_rejection(error: &WgpuRenderError) -> CaptureMissingMaterialReason {
    match error {
        WgpuRenderError::Pass(error) => match error.downcast_ref::<MaterialBindingError>() {
            Some(MaterialBindingError::Missing { .. }) => {
                CaptureMissingMaterialReason::MissingResource
            }
            Some(_) => CaptureMissingMaterialReason::InvalidResource,
            None => CaptureMissingMaterialReason::OtherRejection,
        },
        WgpuRenderError::Validation(_) => CaptureMissingMaterialReason::PipelineRejected,
        _ => CaptureMissingMaterialReason::OtherRejection,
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
        .get::<Camera>(view.camera_entity)
        .and_then(Camera::pbr)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_material_details_preserve_counts_across_all_failure_reasons() {
        use CaptureMissingMaterialReason::*;
        let mut report = CaptureMissingMatProbe::default();
        for _ in 0..MAX_MATERIAL_FINDINGS {
            record_finding(&mut report, None, Unassigned);
        }
        assert!(!report.truncated);
        assert_eq!(report.omitted_findings(), 0);
        for reason in [
            MissingResource,
            InvalidResource,
            PipelineRejected,
            OtherRejection,
            LodUnobserved,
        ] {
            record_finding(&mut report, None, reason);
        }
        assert!(report.truncated);
        assert_eq!(report.findings.len(), MAX_MATERIAL_FINDINGS);
        assert!(
            report
                .findings
                .iter()
                .all(|finding| matches!(finding.reason, Unassigned))
        );
        assert_eq!(report.unresolved_meshes, 2);
        assert_eq!(report.total_findings(), MAX_MATERIAL_FINDINGS as u64 + 5);
        assert_eq!(report.omitted_findings(), 5);
    }

    #[test]
    fn cyclic_parents_leave_unmanaged_mesh_without_a_scene_address() {
        let mut world = World::new();
        world.init_resource::<SceneManager>();
        world.init_resource::<Assets<ModelAsset>>();
        let mesh = nara_render_3d::geometry::quad(nara_core::Vec2::ONE).unwrap();
        let a = world
            .spawn((GlobalTransform::IDENTITY, Mesh3d::from_mesh(mesh)))
            .id();
        let b = world.spawn(ChildOf(a)).id();
        world.entity_mut(a).insert(ChildOf(b));
        let snapshot = SceneMeshes::freeze(&mut world);
        assert_eq!(snapshot.meshes.len(), 1);
        assert_eq!(snapshot.meshes[0].uuid, None);
    }

    #[test]
    fn descriptor_only_shader_marks_geometry_unsupported_and_reports_waiting() {
        use nara_asset::{
            AssetProductRef,
            model::{CustomShaderBinding3d, Material3dAsset, Material3dDescriptor},
        };
        let mut world = World::new();
        world.init_resource::<SceneManager>();
        world.init_resource::<Assets<ModelAsset>>();
        let asset = Material3dAsset::new(Material3dDescriptor {
            custom_shader: Some(Box::new(CustomShaderBinding3d {
                shader: AssetProductRef::from_bytes([32; 32]).unwrap(),
                interface_digest: None,
                parameters: Default::default(),
                textures: vec![],
            })),
            ..Default::default()
        })
        .unwrap();
        let mesh = nara_render_3d::geometry::quad(nara_core::Vec2::ONE).unwrap();
        world.spawn((
            GlobalTransform::IDENTITY,
            Mesh3d::from_mesh(mesh),
            StandardMaterial::from_asset(Arc::new(asset)),
        ));
        let snapshot = SceneMeshes::freeze(&mut world);
        let mesh = &snapshot.meshes[0];
        assert!(mesh.custom_material && mesh.unsupported_geometry);
        assert!(matches!(
            mesh.custom_issue,
            Some(CaptureMissingMaterialReason::MissingResource)
        ));
    }

    #[test]
    fn distinguishes_missing_material_resources_from_rejected_pipelines() {
        let missing = MaterialBindingError::Missing {
            binding: 4,
            kind: "texture",
        }
        .into();
        assert!(matches!(
            material_rejection(&missing),
            CaptureMissingMaterialReason::MissingResource
        ));
        let too_large = MaterialBindingError::BufferLimit {
            binding: 0,
            size: 32,
            limit: 16,
        }
        .into();
        assert!(matches!(
            material_rejection(&too_large),
            CaptureMissingMaterialReason::InvalidResource
        ));
        let validation = WgpuRenderError::Validation("incompatible shader layout".into());
        assert!(matches!(
            material_rejection(&validation),
            CaptureMissingMaterialReason::PipelineRejected
        ));
    }
}
