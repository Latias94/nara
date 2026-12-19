//! A reverse-Z selection image for post-processing and offscreen inspection.
use crate::{
    Camera3d, Material3dAsset, Mesh3d, SkinnedMesh, StandardMaterial, StandardMaterial3d,
    ViewVisibility,
};
use nara_animation::MeshSkin3d;
use nara_asset::{
    AssetSnapshots, Handle,
    model::{MeshAsset, MeshTopology},
};
use nara_ecs::{Entity, World};
use nara_render_core::{
    Extent2d, FrozenFeatureFrame, RenderFramePacket, RenderImage2d, RenderTarget, ViewMapping3d,
    ViewportRect,
    gpu::{
        GpuEpoch, PooledTextureDescriptor, RasterPipeline, RenderPass, RenderPassContext,
        WgpuRenderError, begin_raster_pass, bind_group, binding, color_attachment,
        depth_attachment, mesh_asset, post_process::BindingCache,
    },
};
use nara_scene::spatial::{GlobalTransform3d, InheritedVisibility};
use std::sync::Arc;

const LABEL: &str = "3d.selection_mask";
const DEPTH: wgpu::TextureFormat = wgpu::TextureFormat::Depth32Float;

#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
#[repr(C)]
struct Draw {
    clip: [[f32; 4]; 4],
    skin: [u32; 4],
}

/// Resolved mesh and stock surface inputs for selection and occlusion.
pub struct SelectionMesh3d {
    pub entity: Entity,
    pub mesh: Arc<MeshAsset>,
    pub transform: nara_core::Mat4,
    pub material: Option<Arc<Material3dAsset>>,
    pub surface: StandardMaterial3d,
    selected: bool,
    joint_offset: u32,
    joint_count: u32,
}

/// All data required to prepare a selection mask, including the extracted skin palettes.
pub struct SelectionSnapshot3d {
    pub frame: RenderFramePacket,
    pub camera_entity: Entity,
    pub camera: Option<ViewMapping3d>,
    classify_material: Option<fn(&SelectionMesh3d) -> bool>,
    meshes: Vec<SelectionMesh3d>,
    joints: Vec<[[f32; 4]; 4]>,
}

impl SelectionSnapshot3d {
    /// Plan selections and occluders in the same order as the frozen mesh buffers.
    pub fn plan(&self) -> impl ExactSizeIterator<Item = (&SelectionMesh3d, bool)> {
        self.meshes.iter().map(move |mesh| {
            let selected = self
                .classify_material
                .map_or(mesh.selected, |classify| classify(mesh));
            (mesh, selected)
        })
    }

    fn prepare(&self, draws: &mut Vec<Draw>) {
        draws.clear();
        let Some(camera) = self.camera else { return };
        draws.extend(self.plan().map(|(mesh, selected)| Draw {
            clip: (camera.world_to_clip_matrix() * mesh.transform).to_cols_array_2d(),
            skin: [mesh.joint_offset, mesh.joint_count, selected.into(), 0],
        }));
    }
}

enum Classifier {
    Entity(fn(&World, Entity) -> Option<bool>),
    Material(fn(&SelectionMesh3d) -> bool),
}

/// Register as an overlay on a mask image, then composite with `SelectionOutline::from_frame_image`.
/// Mesh buffers use the same device residency and vertex layout as the main renderer.
pub struct SelectionMask3dPass {
    clock: nara_render_core::gpu::SubmissionSequence,
    image: Handle<RenderImage2d>,
    camera: Entity,
    classify: Classifier,
    snapshots: AssetSnapshots<MeshAsset>,
    materials: AssetSnapshots<Material3dAsset>,
    prepared: Option<FrozenFeatureFrame<SelectionSnapshot3d>>,
    draws: Vec<Draw>,
    pipeline: Option<(GpuEpoch, wgpu::TextureFormat, wgpu::RenderPipeline)>,
    groups: BindingCache<(wgpu::Buffer, wgpu::Buffer), wgpu::BindGroup>,
}

impl SelectionMask3dPass {
    /// The classifier returns `Some(true)` for selections, `Some(false)` for occluders,
    /// and `None` for unrelated geometry.
    pub fn new(
        image: Handle<RenderImage2d>,
        camera: Entity,
        classify: fn(&World, Entity) -> Option<bool>,
    ) -> Self {
        Self::with_classifier(image, camera, Classifier::Entity(classify))
    }

    /// Select meshes by their frozen material during planning. Other visible meshes occlude them.
    pub fn from_materials(
        image: Handle<RenderImage2d>,
        camera: Entity,
        classify: fn(&SelectionMesh3d) -> bool,
    ) -> Self {
        Self::with_classifier(image, camera, Classifier::Material(classify))
    }

    fn with_classifier(image: Handle<RenderImage2d>, camera: Entity, classify: Classifier) -> Self {
        Self {
            image,
            camera,
            classify,
            snapshots: Default::default(),
            materials: Default::default(),
            prepared: None,
            draws: vec![],
            pipeline: None,
            groups: Default::default(),
            clock: Default::default(),
        }
    }

    /// Capture one target without retaining any ECS borrows.
    pub fn extract(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        gpu_epoch: u64,
    ) -> FrozenFeatureFrame<SelectionSnapshot3d> {
        self.snapshots.prune();
        self.materials.prune();
        let camera = world
            .get::<Camera3d>(self.camera)
            .zip(world.get::<GlobalTransform3d>(self.camera))
            .and_then(|(camera, pose)| {
                camera.view_mapping(
                    pose.matrix(),
                    ViewportRect::from_extent(frame.target().extent())?,
                )
            });
        let mut snapshot = SelectionSnapshot3d {
            frame: frame.clone(),
            camera_entity: self.camera,
            camera,
            classify_material: match self.classify {
                Classifier::Entity(_) => None,
                Classifier::Material(classify) => Some(classify),
            },
            meshes: Vec::new(),
            joints: Vec::new(),
        };
        if camera.is_some() && frame.logical_target() == RenderTarget::Image(self.image) {
            self.extract_meshes(world, &mut snapshot);
        }
        frame.freeze_feature(snapshot, gpu_epoch)
    }

    fn extract_meshes(&mut self, world: &World, snapshot: &mut SelectionSnapshot3d) {
        let visibility = ViewVisibility::capture(world, self.camera);
        let Some(mut query) =
            world.try_query::<(Entity, &Mesh3d, &GlobalTransform3d, &InheritedVisibility)>()
        else {
            return;
        };
        let mut palette = Vec::new();
        snapshot
            .joints
            .push(nara_core::Mat4::IDENTITY.to_cols_array_2d());
        for (entity, mesh, pose, visible) in query.iter(world) {
            if !visible.get()
                || !visibility.sees(
                    entity,
                    world
                        .get::<nara_render_data::RenderLayers>(entity)
                        .copied()
                        .unwrap_or_default(),
                )
            {
                continue;
            }
            let selected = match self.classify {
                Classifier::Entity(classify) => {
                    let Some(selected) = classify(world, entity) else {
                        continue;
                    };
                    selected
                }
                Classifier::Material(_) => false,
            };
            let Some(mesh) = self
                .snapshots
                .resolve(world, &mesh.0)
                .filter(|m| m.topology() == MeshTopology::TriangleList)
            else {
                continue;
            };
            let offset = snapshot.joints.len();
            if mesh.attributes().skin.is_some() {
                let matrices = if let Some(skin) = world.get::<MeshSkin3d>(entity)
                    && let Some(inverse) = pose.matrix().try_inverse()
                {
                    skin.write_palette(world, inverse, &mut palette);
                    palette.as_slice()
                } else {
                    world
                        .get::<SkinnedMesh>(entity)
                        .map(SkinnedMesh::joint_matrices)
                        .unwrap_or_default()
                };
                snapshot
                    .joints
                    .extend(matrices.iter().map(|m| m.to_cols_array_2d()));
            }
            snapshot.meshes.push(SelectionMesh3d {
                entity,
                mesh,
                transform: pose.matrix(),
                material: world
                    .get::<StandardMaterial>(entity)
                    .and_then(|base| self.materials.resolve(world, &base.0)),
                surface: world
                    .get::<StandardMaterial3d>(entity)
                    .copied()
                    .unwrap_or_default(),
                selected,
                joint_offset: offset as u32,
                joint_count: (snapshot.joints.len() - offset) as u32,
            });
        }
    }

    pub fn prepare_frozen(&mut self, frozen: FrozenFeatureFrame<SelectionSnapshot3d>) {
        frozen.snapshot().prepare(&mut self.draws);
        self.prepared = Some(frozen);
    }
}

impl RenderPass for SelectionMask3dPass {
    fn begin_frame(&mut self) {
        self.groups.prune(self.clock.advance());
    }
    fn scratch_textures(
        &self,
        _: &World,
        frame: &RenderFramePacket,
        extent: Extent2d,
        _: wgpu::TextureFormat,
    ) -> Vec<PooledTextureDescriptor> {
        if frame.logical_target() != RenderTarget::Image(self.image) {
            return vec![];
        }
        vec![PooledTextureDescriptor {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            ..PooledTextureDescriptor::target(extent, DEPTH)
        }]
    }
    fn prepare(&mut self, world: &World, frame: &RenderFramePacket) {
        if frame.logical_target() != RenderTarget::Image(self.image) {
            return;
        }
        let epoch = frame.gpu_epoch().map_or(0, |epoch| epoch.get());
        let frozen = self.extract(world, frame, epoch);
        self.prepare_frozen(frozen);
    }

    fn execute(&mut self, ctx: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
        if ctx.frame.logical_target() != RenderTarget::Image(self.image) {
            return Ok(());
        }
        let clear = wgpu::LoadOp::Clear(wgpu::Color::BLACK);
        let Some(frozen) = self.prepared.take().filter(|frozen| {
            let snapshot = frozen.snapshot();
            snapshot.camera_entity == self.camera && ctx.accepts_overlay(frozen, &snapshot.frame)
        }) else {
            drop(ctx.begin_color_pass(LABEL, clear));
            return Ok(());
        };
        let snapshot = frozen.snapshot();
        if !self.draws.iter().any(|d| d.skin[2] != 0) {
            drop(ctx.begin_color_pass(LABEL, clear));
            return Ok(());
        }
        let buffers = snapshot
            .meshes
            .iter()
            .map(|mesh| ctx.mesh_buffers(&mesh.mesh))
            .collect::<Result<Vec<_>, _>>()?;
        let draws = ctx.upload_buffer(
            LABEL,
            wgpu::BufferUsages::STORAGE,
            bytemuck::cast_slice(&self.draws),
        )?;
        let joints = ctx.upload_buffer(
            LABEL,
            wgpu::BufferUsages::STORAGE,
            bytemuck::cast_slice(&snapshot.joints),
        )?;
        let format = ctx.target.format;
        if self
            .pipeline
            .as_ref()
            .is_none_or(|(epoch, f, _)| *epoch != ctx.epoch || *f != format)
        {
            self.groups.clear();
            let shader = ctx
                .device
                .create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some(LABEL),
                    source: wgpu::ShaderSource::Wgsl(crate::shader::builtin::SELECTION().into()),
                });
            self.pipeline = Some((
                ctx.epoch,
                format,
                RasterPipeline {
                    vertex: (&shader, "vs"),
                    buffers: &[Some(mesh_asset::Vertex::LAYOUT)],
                    depth: Some(nara_render_core::gpu::depth_state(
                        DEPTH,
                        true,
                        wgpu::CompareFunction::GreaterEqual,
                    )),
                    ..RasterPipeline::fullscreen(LABEL, &shader, "fs", &[Some(format.into())])
                }
                .create(ctx.device),
            ));
        }
        let pipeline = &self.pipeline.as_ref().unwrap().2;
        let frame = self.clock.current();
        let group = self
            .groups
            .get_or_create(&(draws.clone(), joints.clone()), frame, || {
                bind_group(
                    ctx.device,
                    LABEL,
                    &pipeline.get_bind_group_layout(0),
                    &[
                        binding(0, draws.as_entire_binding()),
                        binding(1, joints.as_entire_binding()),
                    ],
                )
            });
        let depth = ctx.scratch_texture(0)?.target.view;
        let mut pass = begin_raster_pass(
            ctx.encoder,
            LABEL,
            &[color_attachment(ctx.target.view, clear, None)],
            Some(depth_attachment(
                depth,
                Some(wgpu::LoadOp::Clear(0.0)),
                wgpu::StoreOp::Discard,
            )),
        );
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, group, &[]);
        let mut calls = 0;
        for band in [0, 1] {
            for (i, mesh) in buffers
                .iter()
                .enumerate()
                .filter(|(i, _)| self.draws[*i].skin[2] == band)
            {
                let Some(indices) = &mesh.indices else {
                    continue;
                };
                pass.set_vertex_buffer(0, mesh.vertex_buffer.slice(..));
                pass.set_index_buffer(indices.buffer.slice(..), indices.format);
                for range in mesh_asset::index_ranges(&snapshot.meshes[i].mesh) {
                    pass.draw_indexed(range, 0, i as u32..i as u32 + 1);
                    calls += 1;
                }
            }
        }
        drop(pass);
        ctx.record_draw_calls(calls);
        Ok(())
    }
    fn clear_caches(&mut self) {
        self.groups.clear();
        self.pipeline = None;
    }
}
