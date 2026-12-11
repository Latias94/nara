use std::ops::Range;

use nara_render_core::gpu::{GpuMesh, RenderPassContext, WgpuRenderError};

use crate::{MaterialLayoutTier, MsaaSamples, material::MATERIAL_BIND_GROUP};

use super::{
    DeviceData, MeshPool, Scene, ViewRecord,
    batch::{DrawBatch, DrawLayer},
    custom_bindings::SceneColorViews,
    material::Alpha,
    mesh::{index_ranges, mesh_upload, pack_vertices, upload_wireframe_indices},
    mesh_pool::PooledMesh,
    pipeline::{MeshPipeline, PassPipeline},
    shadows,
};

impl DeviceData {
    pub(super) fn command(
        &mut self,
        context: &mut RenderPassContext<'_>,
        (scene, pool, frame, wireframe): (&Scene, Option<&MeshPool>, u64, bool),
        index: usize,
        pass: DrawPass,
        scene_color: SceneColorViews<'_>,
        indirect: bool,
    ) -> Result<DrawCommand, WgpuRenderError> {
        let draw = &scene.instances.draws[index];
        let material = scene.instances.materials.get(draw.material);
        let alpha = if matches!(pass, DrawPass::Shadow) {
            shadows::coverage_alpha(material.alpha, draw.route.stock_transmission)
        } else {
            material.alpha
        };
        let key = MeshPipeline {
            indirect,
            ..MeshPipeline::for_draw(draw, alpha)
        };
        let occluded = matches!(pass, DrawPass::Outline(_)) && scene.outline(index) == Some(true);
        let layer = DrawLayer::new(key.alpha, draw.route.scene_color, wireframe);
        let kind = PassPipeline::new(pass, key, occluded, layer);
        let (prepared, custom_group) =
            self.material_pipeline(context, kind, draw, material, scene_color, frame)?;
        let tier = prepared.tier;
        let textures = (pass.uses_surface(key.alpha) && !matches!(pass, DrawPass::Motion(_, true)))
            .then(|| {
                self.images.material(
                    context,
                    (tier, self.pipelines.material_layout(tier)),
                    &material.images,
                    frame,
                )
            })
            .transpose()?;
        let wireframe_edges = matches!(pass, DrawPass::Wireframe(..) | DrawPass::Motion(_, true))
            && key.topology == wgpu::PrimitiveTopology::TriangleList;
        let pooled = if wireframe_edges {
            None
        } else {
            pool.and_then(|pool| pool.resident(&draw.mesh))
        };
        let mesh = if let Some(mesh) = pooled {
            CommandMesh::Pooled(mesh)
        } else {
            let mut mesh = if let Some(mesh) = self.meshes.resident(&draw.mesh, frame) {
                mesh
            } else {
                pack_vertices(&draw.mesh.0, &mut self.vertex_scratch);
                let upload = mesh_upload(&draw.mesh.0, &self.vertex_scratch);
                self.meshes
                    .get_or_upload(context, draw.mesh.clone(), upload, frame)?
            };
            if wireframe_edges && mesh.wireframe_indices.is_none() {
                mesh.wireframe_indices = Some(self.meshes.wireframe_indices(
                    context,
                    &draw.mesh,
                    frame,
                    |context, mesh| upload_wireframe_indices(context, &draw.mesh.0, mesh),
                )?);
            }
            CommandMesh::Standalone(mesh)
        };
        Ok(DrawCommand {
            index,
            mesh,
            pipeline: prepared.pipeline,
            textures,
            custom_group,
            view_tier: tier,
            transmission: prepared.transmission,
            wireframe_edges,
        })
    }

    pub(super) fn prepare_commands(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        batches: &[DrawBatch],
        pass: DrawPass,
        scene_color: SceneColorViews<'_>,
        recovery: bool,
    ) -> Result<(), WgpuRenderError> {
        self.commands.clear();
        self.commands
            .try_reserve(batches.len())
            .map_err(|_| WgpuRenderError::Capacity("3D draw commands"))?;
        for batch in batches
            .iter()
            .filter(|batch| !recovery || batch.indirect.is_some())
        {
            let indirect = batch.indirect.is_some() && record.indirect.is_some();
            let command = self.command(
                context,
                record.mesh_draw_context(),
                batch.draw,
                pass,
                scene_color,
                indirect,
            )?;
            self.commands.push(command);
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(super) enum DrawPass {
    Scene(wgpu::TextureFormat, MsaaSamples),
    Probe,
    Wireframe(wgpu::TextureFormat, MsaaSamples),
    Depth(MsaaSamples, bool),
    Motion(MsaaSamples, bool),
    SurfaceReplay(MsaaSamples, super::reflectance::SurfaceReplay),
    Outline(MsaaSamples),
    Shadow,
}

impl DrawPass {
    fn uses_surface(self, alpha: Alpha) -> bool {
        match self {
            Self::Scene(..) | Self::Probe | Self::SurfaceReplay(..) => true,
            Self::Wireframe(..) => false,
            Self::Depth(..) | Self::Motion(..) | Self::Shadow => alpha == Alpha::Mask,
            Self::Outline(..) => alpha != Alpha::Opaque,
        }
    }
}

enum CommandMesh {
    Pooled(PooledMesh),
    Standalone(GpuMesh),
}

pub(super) struct DrawCommand {
    index: usize,
    mesh: CommandMesh,
    pipeline: wgpu::RenderPipeline,
    textures: Option<wgpu::BindGroup>,
    custom_group: Option<wgpu::BindGroup>,
    pub(super) view_tier: MaterialLayoutTier,
    pub(super) transmission: bool,
    wireframe_edges: bool,
}

impl DrawCommand {
    pub(super) fn draw(
        &self,
        pass: &mut wgpu::RenderPass<'_>,
        scene: &Scene,
        instances: Range<u32>,
    ) -> usize {
        self.bind_pipeline(pass);
        match &self.mesh {
            CommandMesh::Pooled(mesh) => mesh.bind(pass, false),
            CommandMesh::Standalone(mesh) => {
                let indices = if self.wireframe_edges {
                    &mesh.wireframe_indices
                } else {
                    &mesh.indices
                };
                let Some(indices) = indices.as_ref().filter(|indices| indices.count != 0) else {
                    return 0;
                };
                pass.set_vertex_buffer(0, mesh.vertex_buffer.slice(..));
                pass.set_index_buffer(indices.buffer.slice(..), indices.format);
                if self.wireframe_edges {
                    pass.draw_indexed(0..indices.count, 0, instances);
                    return 1;
                }
            }
        }
        let mut draws = 0;
        for range in index_ranges(&scene.instances.draws[self.index].mesh.0) {
            pass.draw_indexed(range, 0, instances.clone());
            draws += 1;
        }
        draws
    }

    pub(super) fn draw_batch(
        &self,
        pass: &mut wgpu::RenderPass<'_>,
        record: ViewRecord<'_>,
        batch: &DrawBatch,
        recovery: bool,
    ) -> usize {
        let Some((indirect, first)) = record.indirect.zip(batch.indirect) else {
            return self.draw(pass, record.scene, batch.instances.clone());
        };
        let CommandMesh::Pooled(mesh) = &self.mesh else {
            return 0;
        };
        self.bind_pipeline(pass);
        if indirect.clear_custom_group {
            pass.set_bind_group(MATERIAL_BIND_GROUP, None, &[]);
        }
        mesh.bind(pass, true);
        let submeshes =
            index_ranges(&record.scene.instances.draws[self.index].mesh.0).count() as u32;
        indirect.draw(
            pass,
            first,
            submeshes,
            batch.instances.len() as u32,
            recovery,
        )
    }

    fn bind_pipeline(&self, pass: &mut wgpu::RenderPass<'_>) {
        pass.set_pipeline(&self.pipeline);
        if let Some(textures) = &self.textures {
            pass.set_bind_group(2, textures, &[]);
        }
        if let Some(custom) = &self.custom_group {
            pass.set_bind_group(MATERIAL_BIND_GROUP, custom, &[]);
        }
    }
}
