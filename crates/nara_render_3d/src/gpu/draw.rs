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
    pipeline::{MeshPsoDemand, PbrViewLayoutKey},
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
        let motion = matches!(pass, DrawPass::Motion(..))
            || matches!(pass, DrawPass::Scene(_, _, mrt) if mrt.velocity);
        let streams = if pass == DrawPass::Probe && self.instances.probe_uses_rest(index) {
            None
        } else {
            self.pre_skin.streams(index, motion)
        };
        debug_assert!(!indirect || streams.is_none());
        let variants = MeshPsoDemand::for_draw(
            scene,
            index,
            pass,
            (wireframe, cloud, view_reflected),
            indirect,
        )
        .with_stream(streams.as_ref().map(|s| s.layout()).unwrap_or_default())
        .resolve(draw.route.scene_color);
        let key = variants.key;
        let kind = variants.primary;
        let bindless = scene.bindless.contains(draw.material);
        let (prepared, custom_group) = self.material_pipeline(
            context,
            kind,
            draw,
            (material, bindless),
            scene_color,
            frame,
        )?;
        let tier = prepared.tier;
        let textures = (pass.uses_surface(key.alpha) && !matches!(pass, DrawPass::Motion(_, true)))
            .then(|| {
                if bindless {
                    return self.images.bindless_group();
                }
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
            run: 0,
            mesh,
            streams,
            split: None,
            pipeline: prepared.pipeline,
            textures,
            custom_group,
            view: prepared.view,
            wireframe_edges,
            lods,
        })
    }

    fn batch_command(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        batch: &DrawBatch,
        pass: DrawPass,
        scene_color: SceneColorViews<'_>,
    ) -> Result<DrawCommand, WgpuRenderError> {
        let indirect = batch.indirect.is_some() && record.indirect.is_some();
        let draw = record.mesh_draw_context();
        let mut command = self.command(context, draw, batch.draw, pass, scene_color, indirect)?;
        // Direct morph-only batches can group independent hosts with different
        // weights, history availability, or even arena admission. Preserve the
        // original instance indices for the camera and motion indirection tables.
        if !indirect
            && batch.instances.len() > 1
            && !record.scene.instances.draws[batch.draw]
                .mesh
                .0
                .morph_targets()
                .is_empty()
        {
            let start = batch.instances.start;
            let slots = &record.draw_indices[start as usize..batch.instances.end as usize];
            if self.pre_skin.has_streams(slots) {
                debug_assert_eq!(batch.draw, slots[0] as usize);
                let tail = slots[1..]
                    .iter()
                    .map(|&slot| {
                        self.command(context, draw, slot as usize, pass, scene_color, false)
                    })
                    .collect::<Result<_, _>>()?;
                command.split = Some(Box::new((start, tail)));
            }
        }
        Ok(command)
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
        let mut batches = batches.enumerate();
        let mut cursor = 0;
        while let Some((batch_index, batch)) = batches.next() {
            let mut command = self.batch_command(context, record, batch, pass, scene_color)?;
            command.batch = batch_index;
            if let Some((view, first)) = record.indirect.zip(batch.indirect) {
                // A filtered replay (MToon outlines) may omit whole runs.
                while view
                    .runs
                    .get(cursor)
                    .is_some_and(|run| run.command_range.start != first.argument)
                {
                    cursor += 1;
                }
                let run = view
                    .runs
                    .get(cursor)
                    .ok_or_else(super::gpu_driven::missing_cull_data)?;
                command.run = cursor;
                cursor += command.lod_count();
                let tail = run.batch_range.len() - 1;
                if cfg!(debug_assertions) {
                    for _ in 0..tail {
                        let (_, next) = batches
                            .next()
                            .ok_or_else(super::gpu_driven::missing_cull_data)?;
                        let other = self.command(
                            context,
                            record.mesh_draw_context(),
                            next.draw,
                            pass,
                            scene_color,
                            true,
                        )?;
                        debug_assert!(next.indirect.is_some() && command.shares_state(&other));
                    }
                } else if tail > 0 && batches.nth(tail - 1).is_none() {
                    return Err(super::gpu_driven::missing_cull_data());
                }
            }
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
        for (batch_index, batch) in batches.iter().enumerate() {
            let has_outline = has_mtoon_outline_draw(record.scene, record.batches.shading, batch);
            if has_outline && outline_first {
                let mut outline =
                    self.batch_command(context, record, batch, outline_pass, scene_color)?;
                outline.batch = batch_index;
                self.commands.push(outline);
            }
            let mut body = self.batch_command(context, record, batch, pass, scene_color)?;
            body.batch = batch_index;
            self.commands.push(body);
            if has_outline && !outline_first {
                let mut outline =
                    self.batch_command(context, record, batch, outline_pass, scene_color)?;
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
    run: usize,
    mesh: CommandMesh,
    streams: Option<super::skinning::Streams>,
    split: Option<Box<(u32, Vec<DrawCommand>)>>,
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
    pub(super) stats: super::MaterialSubmissionStats,
    page: Option<&'a PooledMesh>,
    indirect_slots: Option<&'a wgpu::Buffer>,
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
    pub(super) fn resume(record: ViewRecord<'_>) -> Self {
        Self {
            stats: record.recording.submission.get(),
            ..Self::default()
        }
    }

    pub(super) fn bind_indirect_slots(
        &mut self,
        pass: &mut wgpu::RenderPass<'_>,
        slots: &'a wgpu::Buffer,
    ) {
        if binding_changed(&mut self.indirect_slots, slots) {
            pass.set_vertex_buffer(1, slots.slice(..));
            self.stats.indirect_slot_binds += 1;
        }
    }

    pub(super) fn clear_indirect_slots(&mut self, pass: &mut wgpu::RenderPass<'_>) {
        if self.indirect_slots.take().is_some() {
            pass.set_vertex_buffer(1, None);
        }
    }

    pub(super) fn reset_bindings(&mut self, pass: &mut wgpu::RenderPass<'_>) {
        self.clear_indirect_slots(pass);
        *self = Self {
            stats: self.stats,
            ..Self::default()
        };
    }

    pub(super) fn finish(mut self, pass: &mut wgpu::RenderPass<'_>, record: ViewRecord<'_>) {
        self.clear_indirect_slots(pass);
        record.recording.submission.set(self.stats);
    }

    fn bind_page(&mut self, pass: &mut wgpu::RenderPass<'_>, mesh: &'a PooledMesh) {
        if self.page.is_none_or(|bound| !bound.shares_page(mesh)) {
            self.stats.mesh_page_binds += 1;
            mesh.bind(pass, true);
            self.page = Some(mesh);
        }
    }
}

impl DrawCommand {
    pub(super) fn shares_state(&self, other: &Self) -> bool {
        self.view == other.view
            && self.pipeline == other.pipeline
            && self.textures == other.textures
            && self.custom_group == other.custom_group
            && self.lods.iter().chain(&other.lods).all(Option::is_none)
            && matches!((&self.mesh,&other.mesh), (CommandMesh::Pooled(a),CommandMesh::Pooled(b)) if a.shares_page(b))
    }

    pub(super) fn direct_commands(
        &self,
        instances: Range<u32>,
    ) -> impl Iterator<Item = (&Self, Range<u32>)> {
        let count = if self.split.is_some() {
            instances.len()
        } else {
            1
        };
        (0..count).map(move |offset| {
            let Some((start, tail)) = self.split.as_deref() else {
                return (self, instances.clone());
            };
            let instance = instances.start + offset as u32;
            let command = if instance == *start {
                self
            } else {
                &tail[(instance - start - 1) as usize]
            };
            (command, instance..instance + 1)
        })
    }

    pub(super) fn draw<'a>(
        &'a self,
        state: &mut DrawState<'a>,
        pass: &mut wgpu::RenderPass<'_>,
        scene: &Scene,
        instances: Range<u32>,
    ) -> usize {
        if self.split.is_some() {
            return self
                .direct_commands(instances)
                .map(|(cmd, range)| cmd.draw_direct(state, pass, scene, range))
                .sum();
        }
        self.draw_direct(state, pass, scene, instances)
    }

    fn draw_direct<'a>(
        &'a self,
        state: &mut DrawState<'a>,
        pass: &mut wgpu::RenderPass<'_>,
        scene: &Scene,
        instances: Range<u32>,
    ) -> usize {
        state.clear_indirect_slots(pass);
        // Direct draws bind allocation slices and use mesh-local vertex indices.
        state.page = None;
        self.bind_pipeline(state, pass, false);
        if let Some(streams) = &self.streams {
            streams.bind(pass);
        }
        match &self.mesh {
            CommandMesh::Pooled(mesh) => {
                state.stats.mesh_page_binds += 1;
                mesh.bind(pass, false);
            }
            CommandMesh::Standalone(mesh) => {
                let indices = if self.wireframe_edges {
                    &mesh.wireframe_indices
                } else {
                    &mesh.indices
                };
                let Some(indices) = indices.as_ref().filter(|indices| indices.count != 0) else {
                    return 0;
                };
                state.stats.mesh_page_binds += 1;
                pass.set_vertex_buffer(0, mesh.vertex_buffer.slice(..));
                if let Some(aux) = &mesh.aux_buffer {
                    pass.set_vertex_buffer(AuxVertex::BUFFER_SLOT, aux.slice(..));
                }
                pass.set_index_buffer(indices.buffer.slice(..), indices.format);
                if self.wireframe_edges {
                    state.stats.direct_draw_calls += 1;
                    pass.draw_indexed(0..indices.count, 0, instances);
                    return 1;
                }
            }
        }
        let mut draws = 0;
        for range in index_ranges(&scene.instances.draws[self.index].mesh.0) {
            state.stats.direct_draw_calls += 1;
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

    pub(super) fn bind_mesh_level<'a>(
        &'a self,
        state: &mut DrawState<'a>,
        pass: &mut wgpu::RenderPass<'_>,
        level: usize,
        indirect: Option<bool>,
    ) -> bool {
        self.bind_pipeline(state, pass, indirect.unwrap_or(false));
        if let Some(streams) = &self.streams {
            state.clear_indirect_slots(pass);
            streams.bind(pass);
        }
        if level != 0 {
            state.page = None;
            bind_indirect_mesh(state, pass, &self.lods[level - 1].as_ref().unwrap().0);
        } else {
            match &self.mesh {
                CommandMesh::Pooled(mesh) if indirect.is_some() => state.bind_page(pass, mesh),
                CommandMesh::Pooled(mesh) => {
                    state.page = None;
                    state.stats.mesh_page_binds += 1;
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
                    bind_indirect_mesh(state, pass, mesh);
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
        state: &mut DrawState<'_>,
        pass: &mut wgpu::RenderPass<'_>,
        scene: &Scene,
        instances: Range<u32>,
        level: usize,
    ) -> usize {
        state.clear_indirect_slots(pass);
        let key = if level == 0 {
            &scene.instances.draws[self.index].mesh
        } else {
            &self.lods[level - 1].as_ref().unwrap().1
        };
        let mut draws = 0;
        for range in index_ranges(&key.0) {
            state.stats.direct_draw_calls += 1;
            pass.draw_indexed(range, 0, instances.clone());
            draws += 1;
        }
        draws
    }

    pub(super) fn draw_batch<'a>(
        &'a self,
        state: &mut DrawState<'a>,
        pass: &mut wgpu::RenderPass<'_>,
        record: ViewRecord<'a>,
        batch: &DrawBatch,
        recovery: bool,
    ) -> usize {
        let Some((indirect, _)) = record.indirect.zip(batch.indirect) else {
            return self.draw(state, pass, record.scene, batch.instances.clone());
        };
        let mut draws = 0;
        for level in 0..self.lod_count() {
            if self.bind_mesh_level(state, pass, level, Some(indirect.clear_custom_group)) {
                draws += indirect.draw_run(
                    state,
                    pass,
                    self.run + level,
                    batch.instances.len() as u32,
                    recovery,
                );
            }
        }
        self.unbind_aux(pass);
        draws
    }

    fn bind_pipeline<'a>(
        &'a self,
        state: &mut DrawState<'a>,
        pass: &mut wgpu::RenderPass<'_>,
        clear: bool,
    ) {
        if binding_changed(&mut state.pipeline, &self.pipeline) {
            state.stats.pipeline_binds += 1;
            pass.set_pipeline(&self.pipeline);
        }
        if let Some(textures) = &self.textures
            && binding_changed(&mut state.textures, textures)
        {
            state.stats.material_group_binds += 1;
            pass.set_bind_group(2, textures, &[]);
        }
        let custom = self.custom_group.as_ref();
        if (custom.is_some() || clear) && binding_changed(&mut state.custom, custom) {
            state.stats.custom_group_binds += 1;
            pass.set_bind_group(MATERIAL_BIND_GROUP, custom, &[]);
        }
    }
}

fn bind_indirect_mesh(state: &mut DrawState<'_>, pass: &mut wgpu::RenderPass<'_>, mesh: &GpuMesh) {
    state.stats.mesh_page_binds += 1;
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
