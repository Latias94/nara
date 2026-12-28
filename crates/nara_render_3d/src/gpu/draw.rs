use nara_pbr_shader::PsoAlphaMode;
use nara_render_core::gpu::mesh_asset::{AuxVertex, PooledMesh, index_ranges};
use std::ops::Range;

use nara_render_core::gpu::{GpuMesh, RenderPassContext, WgpuRenderError};

use crate::{MsaaSamples, material::MATERIAL_BIND_GROUP};

use super::{
    DeviceData, MeshPool, Scene, ViewRecord,
    batch::{DrawBatch, DrawLayer},
    custom_bindings::SceneColorViews,
    gpu_driven::standalone_indirect,
    pipeline::{MeshPipeline, PassPipeline, PbrViewLayoutKey},
    shadows,
};

#[derive(Clone, Copy)]
pub(super) struct MeshDrawContext<'a> {
    pub(super) scene: &'a Scene<'a>,
    pub(super) pool: Option<&'a MeshPool>,
    pub(super) frame: u64,
    pub(super) wireframe: bool,
    pub(super) cloud: bool,
    pub(super) view_reflected: bool,
}

impl<'a> MeshDrawContext<'a> {
    pub(super) fn new(scene: &'a Scene<'a>, pool: Option<&'a MeshPool>, frame: u64) -> Self {
        Self {
            scene,
            pool,
            frame,
            wireframe: false,
            cloud: false,
            view_reflected: false,
        }
    }
}

pub(super) fn uses_indirect_lod_dither(
    scene: &Scene,
    draw: &super::instances::Draw,
    pass: DrawPass,
    indirect: bool,
) -> bool {
    indirect
        && draw.multi.is_some_and(|multi| multi.lod_count > 0)
        && !matches!(
            pass,
            DrawPass::Shadow
                | DrawPass::Probe
                | DrawPass::Wireframe(..)
                | DrawPass::Outline(..)
                | DrawPass::Oit
        )
        && scene.instances.multi_lod_params(draw.entity).1 > 0.0
}

impl DeviceData {
    pub(super) fn command(
        &mut self,
        context: &mut RenderPassContext<'_>,
        MeshDrawContext {
            scene,
            pool,
            frame,
            wireframe,
            cloud,
            view_reflected,
        }: MeshDrawContext<'_>,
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
        let mut key = MeshPipeline {
            indirect,
            ..MeshPipeline::for_draw(draw, alpha).for_view(view_reflected)
        };
        if uses_indirect_lod_dither(scene, draw, pass, indirect) {
            key.dithered = true;
        }
        let occluded = matches!(pass, DrawPass::Outline(_)) && scene.outline(index) == Some(true);
        let layer = DrawLayer::for_material(
            key.alpha,
            draw.route.scene_color,
            material.transparent_with_z_write(),
            wireframe,
        );
        let kind = PassPipeline::new(pass, key, occluded, layer).with_cloud(cloud);
        let (prepared, custom_group) =
            self.material_pipeline(context, kind, draw, material, scene_color, frame)?;
        let tier = prepared.tier;
        let textures = (pass.uses_surface(key.alpha) && !matches!(pass, DrawPass::Motion(_, true)))
            .then(|| {
                self.images.material(
                    context,
                    (tier, self.pipelines.material_layout(tier)),
                    draw.material,
                    &material.images,
                    material.mtoon.as_ref(),
                    frame,
                )
            })
            .transpose()?;
        let wireframe_edges = matches!(pass, DrawPass::Wireframe(..) | DrawPass::Motion(_, true))
            && key.topology == wgpu::PrimitiveTopology::TriangleList;
        let pooled =
            if wireframe_edges || key.has_aux || (indirect && standalone_indirect(scene, draw)) {
                None
            } else {
                pool.and_then(|pool| pool.resident(&draw.mesh))
            };
        let mesh = if let Some(mesh) = pooled {
            CommandMesh::Pooled(mesh)
        } else {
            let mut mesh = context.mesh_buffers(&draw.mesh.0)?;
            if wireframe_edges && mesh.wireframe_indices.is_none() {
                mesh.wireframe_indices = Some(context.mesh_wireframe_indices(&draw.mesh.0)?);
            }
            CommandMesh::Standalone(mesh)
        };
        let mut lods = [None, None, None];
        if draw.multi.is_some() && (indirect || matches!(pass, DrawPass::Shadow)) {
            for (slot, lod) in lods.iter_mut().zip(scene.instances.multi_lods(draw.entity)) {
                *slot = Some((context.mesh_buffers(&lod.mesh.0)?, lod.mesh.clone()));
            }
        }
        Ok(DrawCommand {
            index,
            batch: 0,
            mesh,
            pipeline: prepared.pipeline,
            textures,
            custom_group,
            view: prepared.view,
            wireframe_edges,
            lods,
        })
    }

    pub(super) fn prepare_commands<'a>(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        batches: impl IntoIterator<Item = &'a DrawBatch>,
        pass: DrawPass,
        scene_color: SceneColorViews<'_>,
    ) -> Result<(), WgpuRenderError> {
        let batches = batches.into_iter();
        self.commands.clear();
        self.commands
            .try_reserve(batches.size_hint().1.unwrap_or(0))
            .map_err(|_| WgpuRenderError::Capacity("3D draw commands"))?;
        for (batch_index, batch) in batches.enumerate() {
            let indirect = batch.indirect.is_some() && record.indirect.is_some();
            let mut command = self.command(
                context,
                record.mesh_draw_context(),
                batch.draw,
                pass,
                scene_color,
                indirect,
            )?;
            command.batch = batch_index;
            self.commands.push(command);
        }
        Ok(())
    }

    pub(super) fn prepare_color_commands(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        batches: &[DrawBatch],
        pass: DrawPass,
        scene_color: SceneColorViews<'_>,
        transparent_outlines: Option<DrawPass>,
    ) -> Result<(), WgpuRenderError> {
        let Some(outline_pass) = transparent_outlines else {
            return self.prepare_commands(context, record, batches, pass, scene_color);
        };
        let outline_first = matches!(
            outline_pass,
            DrawPass::MToonOutline(_, _, DrawLayer::Transparent)
        );
        self.commands.clear();
        self.commands
            .try_reserve(batches.len())
            .map_err(|_| WgpuRenderError::Capacity("3D draw commands"))?;
        let draw_ctx = record.mesh_draw_context();
        for (batch_index, batch) in batches.iter().enumerate() {
            let indirect = batch.indirect.is_some() && record.indirect.is_some();
            let has_outline = has_mtoon_outline_draw(record.scene, record.batches.shading, batch);
            if has_outline && outline_first {
                let mut outline = self.command(
                    context,
                    draw_ctx,
                    batch.draw,
                    outline_pass,
                    scene_color,
                    indirect,
                )?;
                outline.batch = batch_index;
                self.commands.push(outline);
            }
            let mut body =
                self.command(context, draw_ctx, batch.draw, pass, scene_color, indirect)?;
            body.batch = batch_index;
            self.commands.push(body);
            if has_outline && !outline_first {
                let mut outline = self.command(
                    context,
                    draw_ctx,
                    batch.draw,
                    outline_pass,
                    scene_color,
                    indirect,
                )?;
                outline.batch = batch_index;
                self.commands.push(outline);
            }
        }
        Ok(())
    }
}

pub(super) fn has_mtoon_outline_draw(
    scene: &Scene,
    shading: crate::CameraShading3d,
    batch: &DrawBatch,
) -> bool {
    if !super::batch::draws_mtoon_outlines(shading) {
        return false;
    }
    let draw = &scene.instances.draws[batch.draw];
    scene
        .instances
        .materials
        .get(draw.material)
        .has_mtoon_outline()
        && draw.mesh.0.topology() == nara_asset::model::MeshTopology::TriangleList
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum DrawPass {
    Scene(wgpu::TextureFormat, MsaaSamples, super::pipeline::OpaqueMrt),
    Oit,
    Probe,
    Wireframe(wgpu::TextureFormat, MsaaSamples),
    Depth(MsaaSamples, bool),
    Motion(MsaaSamples, bool),
    SurfaceReplay(MsaaSamples, super::reflectance::SurfaceReplay),
    Outline(MsaaSamples),
    MToonOutline(wgpu::TextureFormat, MsaaSamples, DrawLayer),
    Shadow,
}

impl DrawPass {
    fn uses_surface(self, alpha: PsoAlphaMode) -> bool {
        match self {
            Self::Scene(..)
            | Self::Oit
            | Self::Probe
            | Self::SurfaceReplay(..)
            | Self::MToonOutline(..) => true,
            Self::Wireframe(..) => false,
            Self::Depth(..) | Self::Motion(..) | Self::Shadow => alpha == PsoAlphaMode::Mask,
            Self::Outline(..) => alpha != PsoAlphaMode::Opaque,
        }
    }
}

enum CommandMesh {
    Pooled(PooledMesh),
    Standalone(GpuMesh),
}

pub(super) struct DrawCommand {
    index: usize,
    pub(super) batch: usize,
    mesh: CommandMesh,
    pipeline: wgpu::RenderPipeline,
    textures: Option<wgpu::BindGroup>,
    custom_group: Option<wgpu::BindGroup>,
    pub(super) view: PbrViewLayoutKey,
    wireframe_edges: bool,
    lods: [Option<(GpuMesh, nara_render_core::gpu::mesh_asset::MeshKey)>; 3],
}

/// Scope this state to one contiguous run of mesh commands in a render pass.
#[derive(Default)]
pub(super) struct DrawState<'a> {
    page: Option<&'a PooledMesh>,
    pipeline: Option<&'a wgpu::RenderPipeline>,
    textures: Option<&'a wgpu::BindGroup>,
    // A cleared slot is distinct from an unknown binding at pass entry.
    custom: Option<Option<&'a wgpu::BindGroup>>,
}

fn binding_changed<T: Copy + PartialEq>(bound: &mut Option<T>, next: T) -> bool {
    if *bound == Some(next) {
        return false;
    }
    *bound = Some(next);
    true
}

impl<'a> DrawState<'a> {
    fn bind_page(&mut self, pass: &mut wgpu::RenderPass<'_>, mesh: &'a PooledMesh) {
        if self.page.is_none_or(|bound| !bound.shares_page(mesh)) {
            mesh.bind(pass, true);
            self.page = Some(mesh);
        }
    }
}

impl DrawCommand {
    pub(super) fn draw<'a>(
        &'a self,
        state: &mut DrawState<'a>,
        pass: &mut wgpu::RenderPass<'_>,
        scene: &Scene,
        instances: Range<u32>,
    ) -> usize {
        // Direct draws bind allocation slices and use mesh-local vertex indices.
        state.page = None;
        self.bind_pipeline(state, pass, false);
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
                if let Some(aux) = &mesh.aux_buffer {
                    pass.set_vertex_buffer(AuxVertex::BUFFER_SLOT, aux.slice(..));
                }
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

    // The third extra mesh is reserved for C2 and never participates in distance LOD.
    pub(super) fn prepare_proxy(
        &mut self,
        context: &mut RenderPassContext<'_>,
        scene: &Scene,
    ) -> Result<f32, WgpuRenderError> {
        let draw = &scene.instances.draws[self.index];
        if draw.multi.is_some()
            && let Some(proxy) = scene.instances.shadow_proxy(draw.entity)
        {
            self.lods[2] = Some((context.mesh_buffers(&proxy.mesh.0)?, proxy.mesh.clone()));
            return Ok(proxy.padding);
        }
        Ok(0.0)
    }
    pub(super) fn has_proxy(&self) -> bool {
        self.lods[2].is_some()
    }
    pub(super) fn effective_lod(&self, level: usize, layer: usize) -> usize {
        if layer == 2 && self.has_proxy() {
            return 3;
        }
        level.min(self.lods[..2].iter().flatten().count())
    }

    pub(super) fn lod_count(&self) -> usize {
        1 + self.lods[..2].iter().flatten().count()
    }

    pub(super) fn lod_mesh_offsets<'a>(
        &'a self,
        scene: &'a Scene<'a>,
        level: usize,
    ) -> (&'a std::sync::Arc<nara_asset::model::MeshAsset>, u32, i32) {
        if level == 0 {
            let offsets = match &self.mesh {
                CommandMesh::Pooled(mesh) => (mesh.first_index(), mesh.base_vertex()),
                CommandMesh::Standalone(_) => (0, 0),
            };
            (
                &scene.instances.draws[self.index].mesh.0,
                offsets.0,
                offsets.1,
            )
        } else {
            (&self.lods[level - 1].as_ref().unwrap().1.0, 0, 0)
        }
    }

    pub(super) fn bind_shadow_mesh<'a>(
        &'a self,
        state: &mut DrawState<'a>,
        pass: &mut wgpu::RenderPass<'_>,
        level: usize,
        indirect: Option<bool>,
    ) -> bool {
        self.bind_pipeline(state, pass, indirect.unwrap_or(false));
        if level != 0 {
            state.page = None;
            bind_indirect_mesh(pass, &self.lods[level - 1].as_ref().unwrap().0);
        } else {
            match &self.mesh {
                CommandMesh::Pooled(mesh) if indirect.is_some() => state.bind_page(pass, mesh),
                CommandMesh::Pooled(mesh) => {
                    state.page = None;
                    mesh.bind(pass, false);
                }
                CommandMesh::Standalone(mesh) => {
                    state.page = None;
                    if mesh
                        .indices
                        .as_ref()
                        .is_none_or(|indices| indices.count == 0)
                    {
                        return false;
                    }
                    bind_indirect_mesh(pass, mesh);
                }
            }
        }
        true
    }

    pub(super) fn unbind_aux(&self, pass: &mut wgpu::RenderPass<'_>) {
        if matches!(&self.mesh, CommandMesh::Standalone(mesh) if mesh.aux_buffer.is_some()) {
            pass.set_vertex_buffer(AuxVertex::BUFFER_SLOT, None);
        }
    }

    pub(super) fn draw_bound_lod(
        &self,
        pass: &mut wgpu::RenderPass<'_>,
        scene: &Scene,
        instances: Range<u32>,
        level: usize,
    ) -> usize {
        let key = if level == 0 {
            &scene.instances.draws[self.index].mesh
        } else {
            &self.lods[level - 1].as_ref().unwrap().1
        };
        let mut draws = 0;
        for range in index_ranges(&key.0) {
            pass.draw_indexed(range, 0, instances.clone());
            draws += 1;
        }
        draws
    }

    pub(super) fn draw_batch<'a>(
        &'a self,
        state: &mut DrawState<'a>,
        pass: &mut wgpu::RenderPass<'_>,
        record: ViewRecord<'_>,
        batch: &DrawBatch,
        recovery: bool,
    ) -> usize {
        let Some((indirect, first)) = record.indirect.zip(batch.indirect) else {
            return self.draw(state, pass, record.scene, batch.instances.clone());
        };
        self.bind_pipeline(state, pass, indirect.clear_custom_group);
        let instances = batch.instances.len() as u32;
        match &self.mesh {
            CommandMesh::Pooled(mesh) => state.bind_page(pass, mesh),
            CommandMesh::Standalone(mesh) => {
                state.page = None;
                bind_indirect_mesh(pass, mesh);
            }
        }
        let submeshes =
            index_ranges(&record.scene.instances.draws[self.index].mesh.0).count() as u32;
        let mut draws = indirect.draw(pass, first, submeshes, instances, recovery);
        if let Some(commands) = indirect.lod_commands.get(&batch.draw) {
            for (&command, (mesh, key)) in commands.iter().flatten().zip(self.lods.iter().flatten())
            {
                state.page = None;
                bind_indirect_mesh(pass, mesh);
                draws += indirect.draw(
                    pass,
                    command,
                    index_ranges(&key.0).count() as u32,
                    instances,
                    recovery,
                );
            }
        }
        if matches!(&self.mesh, CommandMesh::Standalone(mesh) if mesh.aux_buffer.is_some()) {
            pass.set_vertex_buffer(AuxVertex::BUFFER_SLOT, None);
        }
        draws
    }

    fn bind_pipeline<'a>(
        &'a self,
        state: &mut DrawState<'a>,
        pass: &mut wgpu::RenderPass<'_>,
        clear: bool,
    ) {
        if binding_changed(&mut state.pipeline, &self.pipeline) {
            pass.set_pipeline(&self.pipeline);
        }
        if let Some(textures) = &self.textures
            && binding_changed(&mut state.textures, textures)
        {
            pass.set_bind_group(2, textures, &[]);
        }
        let custom = self.custom_group.as_ref();
        if (custom.is_some() || clear) && binding_changed(&mut state.custom, custom) {
            pass.set_bind_group(MATERIAL_BIND_GROUP, custom, &[]);
        }
    }
}

fn bind_indirect_mesh(pass: &mut wgpu::RenderPass<'_>, mesh: &GpuMesh) {
    let index = mesh.indices.as_ref().expect("indirect mesh has index data");
    pass.set_index_buffer(index.buffer.slice(..), index.format);
    pass.set_vertex_buffer(0, mesh.vertex_buffer.slice(..));
    if let Some(aux) = &mesh.aux_buffer {
        pass.set_vertex_buffer(AuxVertex::BUFFER_SLOT, aux.slice(..));
    }
}

#[cfg(test)]
#[path = "../../tests/unit/gpu/draw_tests.rs"]
mod tests;
