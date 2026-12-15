//! A reverse-Z selection image for post-processing and offscreen inspection.
use crate::{Camera3d, Mesh3d, SkinnedMesh, ViewVisibility};
use nara_animation::MeshSkin3d;
use nara_asset::{
    AssetSnapshots, Handle,
    model::{MeshAsset, MeshTopology},
};
use nara_ecs::{Entity, World};
use nara_render_core::{
    Extent2d, RenderFramePacket, RenderImage2d, RenderTarget, ViewportRect,
    gpu::{
        PooledTextureDescriptor, RasterPipeline, RenderPass, RenderPassContext, WgpuRenderError,
        begin_raster_pass, bind_group, binding, color_attachment, depth_attachment, mesh_asset,
        post_process::BindingCache,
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

/// Register as an overlay on a mask image, then composite with `SelectionOutline::from_frame_image`.
/// Mesh buffers use the same device residency and vertex layout as the main renderer.
pub struct SelectionMask3dPass {
    image: Handle<RenderImage2d>,
    camera: Entity,
    classify: fn(&World, Entity) -> Option<bool>,
    snapshots: AssetSnapshots<MeshAsset>,
    meshes: Vec<Arc<MeshAsset>>,
    draws: Vec<Draw>,
    joints: Vec<[[f32; 4]; 4]>,
    pipeline: Option<(wgpu::TextureFormat, wgpu::RenderPipeline)>,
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
        Self {
            image,
            camera,
            classify,
            snapshots: Default::default(),
            meshes: vec![],
            draws: vec![],
            joints: vec![],
            pipeline: None,
            groups: Default::default(),
        }
    }
}

impl RenderPass for SelectionMask3dPass {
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
        self.meshes.clear();
        self.draws.clear();
        self.joints.clear();
        self.snapshots.prune();
        let Some(mapping) = world
            .get::<Camera3d>(self.camera)
            .zip(world.get::<GlobalTransform3d>(self.camera))
            .and_then(|(camera, pose)| {
                camera.view_mapping(
                    pose.matrix(),
                    ViewportRect::from_extent(frame.target().extent())?,
                )
            })
        else {
            return;
        };
        let visibility = ViewVisibility::capture(world, self.camera);
        let Some(mut query) =
            world.try_query::<(Entity, &Mesh3d, &GlobalTransform3d, &InheritedVisibility)>()
        else {
            return;
        };
        let mut palette = Vec::new();
        self.joints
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
            let Some(selected) = (self.classify)(world, entity) else {
                continue;
            };
            let Some(mesh) = self
                .snapshots
                .resolve(world, &mesh.0)
                .filter(|m| m.topology() == MeshTopology::TriangleList)
            else {
                continue;
            };
            let offset = self.joints.len();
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
                self.joints
                    .extend(matrices.iter().map(|m| m.to_cols_array_2d()));
            }
            self.draws.push(Draw {
                clip: (mapping.world_to_clip_matrix() * pose.matrix()).to_cols_array_2d(),
                skin: [
                    offset as u32,
                    (self.joints.len() - offset) as u32,
                    selected.into(),
                    0,
                ],
            });
            self.meshes.push(mesh);
        }
    }
    fn execute(&mut self, ctx: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
        if ctx.frame.logical_target() != RenderTarget::Image(self.image) {
            return Ok(());
        }
        let clear = wgpu::LoadOp::Clear(wgpu::Color::BLACK);
        if !self.draws.iter().any(|d| d.skin[2] != 0) {
            drop(ctx.begin_color_pass(LABEL, clear));
            return Ok(());
        }
        let buffers = self
            .meshes
            .iter()
            .map(|mesh| ctx.mesh_buffers(mesh))
            .collect::<Result<Vec<_>, _>>()?;
        let draws = ctx.upload_buffer(
            LABEL,
            wgpu::BufferUsages::STORAGE,
            bytemuck::cast_slice(&self.draws),
        )?;
        let joints = ctx.upload_buffer(
            LABEL,
            wgpu::BufferUsages::STORAGE,
            bytemuck::cast_slice(&self.joints),
        )?;
        let format = ctx.target.format;
        if self.pipeline.as_ref().is_none_or(|(f, _)| *f != format) {
            self.groups.clear();
            let shader = ctx
                .device
                .create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some(LABEL),
                    source: wgpu::ShaderSource::Wgsl(crate::shader::builtin::SELECTION.into()),
                });
            self.pipeline = Some((
                format,
                RasterPipeline {
                    vertex: (&shader, "vs"),
                    buffers: &[Some(mesh_asset::Vertex::LAYOUT)],
                    depth: Some(wgpu::DepthStencilState {
                        format: DEPTH,
                        depth_write_enabled: Some(true),
                        depth_compare: Some(wgpu::CompareFunction::GreaterEqual),
                        stencil: Default::default(),
                        bias: Default::default(),
                    }),
                    ..RasterPipeline::fullscreen(LABEL, &shader, "fs", &[Some(format.into())])
                }
                .create(ctx.device),
            ));
        }
        let pipeline = &self.pipeline.as_ref().unwrap().1;
        let frame = ctx.frame.frame_index();
        self.groups.prune(frame);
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
                for range in mesh_asset::index_ranges(&self.meshes[i]) {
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
