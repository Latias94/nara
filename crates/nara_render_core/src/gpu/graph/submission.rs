use std::collections::HashMap;

use crate::{
    ViewPipelineId,
    graph::{CompiledPass, CompiledRenderGraph, PassId, RenderGraph, ResourceId},
};

use super::{
    GpuContext, GpuFrameResources, GraphResourceKey, GraphTexture, PooledTextureDescriptor,
    SubmissionFieldTexture, WgpuNativeWorkStats, WgpuRenderError, pass::FieldTextureBinding,
};

/// Declares passes that record once before the submission's destination graphs.
pub struct SubmissionGraph<'a> {
    pub(super) declaration: &'a mut SubmissionDeclaration,
    pub(super) pipeline: ViewPipelineId,
}

impl SubmissionGraph<'_> {
    /// Keep a retained target's resident field through pruning without declaring a pass,
    /// publishing a binding or requiring that the field has already been initialized.
    pub fn retain_field(&mut self, key: GraphResourceKey) {
        self.declaration.retained.insert(key);
    }

    /// `step` identifies the pass to this pipeline's `RenderViewPass::record_submission`.
    pub fn add_pass(
        &mut self,
        id: PassId,
        step: usize,
        declare: impl FnOnce(&mut SubmissionPassPlan<'_>) -> Result<(), WgpuRenderError>,
    ) -> Result<(), WgpuRenderError> {
        let mut plan = SubmissionPassPlan {
            declaration: self.declaration,
            reads: Vec::new(),
            writes: Vec::new(),
        };
        declare(&mut plan)?;
        let SubmissionPassPlan { reads, writes, .. } = plan;
        self.declaration.graph.add_pass(
            id,
            SubmissionStep {
                pipeline: self.pipeline,
                step,
            },
            &reads,
            &writes,
            &[],
        );
        Ok(())
    }
}

/// Declares the named texture dependencies of a submission pass.
pub struct SubmissionPassPlan<'a> {
    declaration: &'a mut SubmissionDeclaration,
    reads: Vec<ResourceId>,
    writes: Vec<ResourceId>,
}

impl SubmissionPassPlan<'_> {
    /// Reads the version published by another pass in this submission.
    pub fn read(&mut self, key: GraphResourceKey) {
        self.reads.push(self.declaration.resource(key).published);
    }

    /// Reads the previous committed version, when initialized, and publishes a staging write.
    /// Pipelined submissions advance the active ping-pong slot on queue submission (ordered by
    /// the GPU queue) and invalidate the field if an in-flight submission later fails.
    pub fn write_texture(
        &mut self,
        key: GraphResourceKey,
        descriptor: PooledTextureDescriptor,
    ) -> Result<(), WgpuRenderError> {
        self.publish(key, Publication::Update(descriptor))
    }

    /// Publishes an existing verified version for a submission that skips this field's update.
    pub fn publish_committed(&mut self, key: GraphResourceKey) -> Result<(), WgpuRenderError> {
        self.publish(key, Publication::Committed)
    }

    fn publish(&mut self, key: GraphResourceKey, mode: Publication) -> Result<(), WgpuRenderError> {
        let field = self.declaration.resource(key);
        if self.writes.contains(&field.published) {
            return Err(WgpuRenderError::Validation(format!(
                "pass declares world field {key:?} twice"
            )));
        }
        // Distinct passes declaring the same output are rejected by the graph compiler.
        field.mode.get_or_insert(mode);
        self.reads.push(field.previous);
        self.writes.push(field.published);
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum Publication {
    Committed,
    Update(PooledTextureDescriptor),
}

struct FieldResource {
    previous: ResourceId,
    published: ResourceId,
    mode: Option<Publication>,
}

impl FieldResource {
    fn updated(&self) -> bool {
        matches!(self.mode, Some(Publication::Update(_)))
    }
}

#[derive(Clone, Copy)]
pub(super) struct SubmissionStep {
    pub pipeline: ViewPipelineId,
    pub step: usize,
}

#[derive(Default)]
pub(super) struct SubmissionDeclaration {
    retained: std::collections::HashSet<GraphResourceKey>,
    graph: RenderGraph<(), SubmissionStep>,
    fields: HashMap<GraphResourceKey, FieldResource>,
}

impl SubmissionDeclaration {
    fn resource(&mut self, key: GraphResourceKey) -> &mut FieldResource {
        self.fields.entry(key).or_insert_with(|| {
            let previous = self.graph.import_read_only(key.name);
            let staging = self.graph.import(key.name);
            FieldResource {
                previous,
                published: self.graph.next_version(staging),
                mode: None,
            }
        })
    }

    pub fn compile(self) -> Result<SubmissionPlan, WgpuRenderError> {
        Ok(SubmissionPlan {
            retained: self.retained,
            graph: self.graph.compile()?,
            fields: self.fields,
        })
    }
}

pub(super) type SubmissionBindings = HashMap<GraphResourceKey, FieldTextureBinding>;

pub(super) struct SubmissionPlan {
    retained: std::collections::HashSet<GraphResourceKey>,
    pub graph: CompiledRenderGraph<(), SubmissionStep>,
    fields: HashMap<GraphResourceKey, FieldResource>,
}

impl SubmissionPlan {
    pub fn has_texture(&self, key: GraphResourceKey) -> bool {
        self.fields.contains_key(&key)
    }

    pub fn is_empty(&self) -> bool {
        self.fields.is_empty()
    }

    pub fn check_updates(
        &self,
        resources: &mut GpuFrameResources,
        world: nara_ecs::bevy_ecs::world::WorldId,
        epoch: super::GpuEpoch,
    ) -> Result<u64, WgpuRenderError> {
        resources.submission_fields.check_updates(
            world,
            epoch,
            |key| self.fields.contains_key(&key) || self.retained.contains(&key),
            self.fields
                .iter()
                .filter_map(|(&key, field)| match field.mode {
                    Some(Publication::Update(descriptor)) => Some((key, descriptor)),
                    _ => None,
                }),
            self.fields
                .iter()
                .filter_map(|(&key, field)| match field.mode {
                    Some(Publication::Committed) => Some(key),
                    _ => None,
                }),
        )
    }

    pub fn prepare(
        &self,
        resources: &mut GpuFrameResources,
        gpu: &GpuContext,
        work: &mut WgpuNativeWorkStats,
    ) -> Result<(), WgpuRenderError> {
        resources
            .submission_fields
            .prune_scopes(|key| self.fields.contains_key(&key) || self.retained.contains(&key));
        resources
            .submission_fields
            .reserve_updates(
                self.fields
                    .iter()
                    .filter_map(|(&key, field)| match field.mode {
                        Some(Publication::Update(descriptor)) => Some((key, descriptor)),
                        _ => None,
                    }),
            )?;
        for (&key, field) in &self.fields {
            if let Some(Publication::Update(descriptor)) = field.mode {
                resources
                    .submission_fields
                    .prepare(gpu, work, key, descriptor)?;
            } else {
                resources.submission_fields.output(key, false)?;
            }
        }
        Ok(())
    }

    pub fn bindings(
        &self,
        resources: &GpuFrameResources,
    ) -> Result<SubmissionBindings, WgpuRenderError> {
        self.fields
            .iter()
            .map(|(&key, field)| {
                let binding = resources.submission_fields.output(key, field.updated())?;
                Ok((key, binding.clone()))
            })
            .collect()
    }

    pub fn retain(&self, resources: &GpuFrameResources, retained: &mut Vec<Box<dyn Send + Sync>>) {
        for (&key, field) in &self.fields {
            resources
                .submission_fields
                .retain(key, field.updated(), retained);
        }
    }
}

/// GPU recording and declared world-field bindings for one submission pass.
pub struct SubmissionPassContext<'a> {
    pub encoder: &'a mut wgpu::CommandEncoder,
    #[cfg(feature = "timestamp-support")]
    pub(super) timing: Option<&'a mut crate::gpu::timing::TimestampRecording>,
    pub(super) gpu: &'a GpuContext,
    pub(super) resources: &'a mut GpuFrameResources,
    pub(super) work: &'a mut WgpuNativeWorkStats,
    pub(super) plan: &'a SubmissionPlan,
    pub(super) pass: &'a CompiledPass<SubmissionStep>,
}

crate::gpu::descriptor::impl_pass_encoder!(SubmissionPassContext<'_>);

impl<'a> SubmissionPassContext<'a> {
    pub fn uploads(&mut self) -> crate::gpu::PassUploads<'_> {
        crate::gpu::PassUploads {
            gpu: self.gpu,
            resources: self.resources,
            work: self.work,
        }
    }

    pub fn gpu_context(&self) -> &'a GpuContext {
        self.gpu
    }

    /// Returns the active driver pipeline cache handle for descriptors created on this device.
    #[must_use]
    pub fn pipeline_cache(&self) -> Option<&'a wgpu::PipelineCache> {
        self.gpu.pipeline_cache()
    }

    pub fn device(&self) -> &'a wgpu::Device {
        self.gpu.device()
    }

    /// Borrows a version published by an upstream submission pass.
    pub fn read(
        &self,
        key: GraphResourceKey,
    ) -> Result<SubmissionFieldTexture<'_>, WgpuRenderError> {
        let field = self
            .plan
            .fields
            .get(&key)
            .filter(|field| self.pass.reads.contains(&field.published))
            .ok_or_else(|| self.undeclared(key))?;
        Ok(self
            .resources
            .submission_fields
            .output(key, field.updated())?
            .view())
    }

    /// Borrows the confirmed version of a field this pass updates, including its dirty tiles.
    pub fn previous(
        &self,
        key: GraphResourceKey,
    ) -> Result<Option<SubmissionFieldTexture<'_>>, WgpuRenderError> {
        self.check_write(key)?;
        Ok(self
            .resources
            .submission_fields
            .committed(key)
            .map(FieldTextureBinding::view))
    }

    /// Borrows the destination for this pass's encoded GPU update.
    pub fn write(&self, key: GraphResourceKey) -> Result<GraphTexture<'_>, WgpuRenderError> {
        self.check_write(key)?;
        self.resources
            .submission_fields
            .staging(key)
            .ok_or_else(|| self.undeclared(key))
    }

    /// Publishes an encoded write to this submission's consumers. Swaps the persistent version
    /// and its dirty tiles at verified queue completion. The producer initializes the staging
    /// contents, including any unchanged tiles that must be carried over from `previous`.
    pub fn publish_write(
        &mut self,
        key: GraphResourceKey,
        dirty_tiles: &[u32],
    ) -> Result<(), WgpuRenderError> {
        self.check_write(key)?;
        self.resources
            .submission_fields
            .publish_write(key, dirty_tiles)
    }

    /// Uploads data with an encoder-ordered copy through the frame's reusable upload ring.
    pub fn upload_buffer(
        &mut self,
        label: &'static str,
        usage: wgpu::BufferUsages,
        bytes: &[u8],
    ) -> Result<wgpu::Buffer, WgpuRenderError> {
        self.resources
            .uploads
            .upload(self.gpu, self.encoder, self.work, label, usage, bytes)
    }

    pub fn residency_bind_groups(&mut self) -> &mut super::ResidencyBindGroupCache {
        &mut self.resources.residency_bind_groups
    }

    fn check_write(&self, key: GraphResourceKey) -> Result<(), WgpuRenderError> {
        self.plan
            .fields
            .get(&key)
            .filter(|field| field.updated() && self.pass.writes.contains(&field.published))
            .map(|_| ())
            .ok_or_else(|| self.undeclared(key))
    }

    fn undeclared(&self, key: GraphResourceKey) -> WgpuRenderError {
        WgpuRenderError::Validation(format!(
            "{:?} lacks declared access to world field {key:?}",
            self.pass.id
        ))
    }
}
