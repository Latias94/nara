use super::*;

impl FramePlan {
    pub(in crate::gpu) fn persistent_bindings(
        &self,
        resources: &mut crate::gpu::GpuFrameResources,
        gpu: &GpuContext,
        work: &mut crate::gpu::WgpuNativeWorkStats,
    ) -> Result<Vec<(ResourceId, Arc<TextureLease>)>, WgpuRenderError> {
        let mut leases = Vec::new();
        for &(resource, key, desc, previous) in &self.declaration.extras.histories {
            if !previous {
                resources.prepare_history_group(gpu, work, &[(key, desc, false)])?;
                resources.mark_persistent_written(key);
            }
            if let Some(lease) = resources.history_lease(key, previous) {
                leases.push((resource, lease));
            }
        }
        Ok(leases)
    }
}
impl<'a> GraphBindings<'a> {
    pub fn new(
        histories: &'a [(ResourceId, Arc<TextureLease>)],
        plan: &'a FramePlan,
        slots: &'a [Arc<TextureLease>],
        output: RenderTargetView<'a>,
        submission: &'a SubmissionBindings,
    ) -> Self {
        Self {
            histories,
            plan,
            slots,
            output_root: plan.declaration.output,
            output,
            submission,
        }
    }

    pub fn composite_target(self) -> Result<RenderTargetView<'a>, WgpuRenderError> {
        Ok(self.bind(self.plan.declaration.composite_target)?.target)
    }

    pub fn scene_target(self) -> Result<RenderTargetView<'a>, WgpuRenderError> {
        Ok(self.bind(self.plan.declaration.scene)?.target)
    }

    pub(in crate::gpu) fn bind(self, id: ResourceId) -> Result<GraphTexture<'a>, WgpuRenderError> {
        if let Some(slot) = self.plan.graph.slot(id) {
            let lease = self.slots.get(slot).ok_or(WgpuRenderError::InvalidTarget(
                "render graph slot has no texture lease",
            ))?;
            Ok(GraphTexture {
                target: lease.target(),
                texture: lease.texture(),
                allocation_id: Some(lease.allocation_id()),
            })
        } else if let Some((_, lease)) = self.histories.iter().find(|(resource, _)| *resource == id)
        {
            Ok(GraphTexture {
                target: lease.target(),
                texture: lease.texture(),
                allocation_id: Some(lease.allocation_id()),
            })
        } else if self.plan.declaration.graph.same_root(id, self.output_root) {
            Ok(GraphTexture {
                target: self.output,
                texture: Some(self.output.view.texture()),
                allocation_id: None,
            })
        } else if let Some(field) = self.submission_field(id) {
            Ok(field.texture)
        } else {
            Err(WgpuRenderError::InvalidTarget(
                "render graph resource has no bound texture",
            ))
        }
    }

    fn submission_field(self, id: ResourceId) -> Option<SubmissionFieldTexture<'a>> {
        let (key, _) = self
            .plan
            .declaration
            .submission_textures
            .iter()
            .find(|entry| entry.1 == id)?;
        Some(self.submission.get(key)?.view())
    }

    pub fn pass(self, node: &'a CompiledPass<FrameNode>) -> GraphPass<'a> {
        GraphPass {
            bindings: self,
            reads: &node.reads,
            writes: &node.writes,
        }
    }

    pub fn view_pass(
        self,
        node: &'a CompiledPass<FrameNode>,
        keys_start: usize,
        pass_index: usize,
    ) -> ViewPassResources<'a> {
        let split = keys_start + node.reads.len();
        ViewPassResources {
            pass: self.pass(node),
            info: &self.plan.inspection.passes[pass_index],
            buffers: &[],
            reads: &self.plan.declaration.view_keys[keys_start..split],
            writes: &self.plan.declaration.view_keys[split..split + node.writes.len()],
        }
    }
}

/// The named reads and writes declared for a view step.
#[derive(Clone, Copy)]
pub struct ViewPassResources<'a> {
    pass: GraphPass<'a>,
    info: &'a RenderGraphPassInfo,
    pub(super) buffers: &'a [(GraphResourceKey, crate::gpu::ComputeBuffer)],
    reads: &'a [GraphResourceKey],
    writes: &'a [GraphResourceKey],
}

impl<'a> ViewPassResources<'a> {
    /// Liveness after this logical step. Intermediate physical passes may still need stores.
    pub fn write_is_discardable(self, key: GraphResourceKey) -> bool {
        self.info.write_is_discardable(key)
    }

    /// Reports explicit single-pass candidates without changing allocation or store operations.
    pub fn attachment_eligible_for_memoryless(self, key: GraphResourceKey) -> bool {
        self.info.attachment_eligible_for_memoryless(key)
    }

    pub fn read(self, key: GraphResourceKey) -> Result<GraphTexture<'a>, WgpuRenderError> {
        let index = self
            .reads
            .iter()
            .position(|&candidate| candidate == key)
            .ok_or_else(|| {
                WgpuRenderError::Validation(format!("view step did not declare read {key:?}"))
            })?;
        self.pass.read(index)
    }

    pub fn write(self, key: GraphResourceKey) -> Result<GraphTexture<'a>, WgpuRenderError> {
        let index = self
            .writes
            .iter()
            .position(|&candidate| candidate == key)
            .ok_or_else(|| {
                WgpuRenderError::Validation(format!("view step did not declare write {key:?}"))
            })?;
        self.pass.write(index)
    }

    /// Returns a storage buffer imported by the feature pipeline and declared by this step.
    pub fn storage(self, key: GraphResourceKey) -> Result<&'a wgpu::Buffer, WgpuRenderError> {
        self.buffers
            .iter()
            .find(|(k, _)| *k == key && (self.has_read(key) || self.has_write(key)))
            .map(|(_, buffer)| buffer.buffer())
            .ok_or_else(|| {
                WgpuRenderError::Validation(format!(
                    "view step did not declare storage buffer {key:?}"
                ))
            })
    }

    pub fn has_read(self, key: GraphResourceKey) -> bool {
        self.reads.contains(&key)
    }

    pub fn has_write(self, key: GraphResourceKey) -> bool {
        self.writes.contains(&key)
    }

    /// Returns the world field behind a declared read, including its published metadata.
    pub fn submission_field(self, key: GraphResourceKey) -> Option<SubmissionFieldTexture<'a>> {
        let index = self.reads.iter().position(|&candidate| candidate == key)?;
        self.pass.bindings.submission_field(self.pass.reads[index])
    }
}

/// The native texture and default attachment view bound to a pass's declared resource.
#[derive(Clone, Copy)]
pub struct GraphTexture<'a> {
    pub target: RenderTargetView<'a>,
    pub texture: Option<&'a wgpu::Texture>,
    pub allocation_id: Option<GpuAllocationId>,
}

/// Attachments in the same order as the pass declaration's read and write lists.
#[derive(Clone, Copy)]
pub struct GraphPass<'a> {
    bindings: GraphBindings<'a>,
    reads: &'a [ResourceId],
    writes: &'a [ResourceId],
}

impl<'a> GraphPass<'a> {
    /// Returns the frame view indices that wrote the shared transient bound at read slot `index`.
    pub fn read_view_indices(self, index: usize) -> &'a [usize] {
        self.reads
            .get(index)
            .and_then(|resource| {
                self.bindings
                    .plan
                    .declaration
                    .shared_transients
                    .iter()
                    .find(|entry| {
                        self.bindings
                            .plan
                            .declaration
                            .graph
                            .same_root(entry.resource, *resource)
                    })
            })
            .map_or(&[], |entry| entry.writers.as_slice())
    }

    /// Tracks the backing allocation of a pooled read across graph submissions.
    /// The token expires when the texture pool retires the allocation.
    pub fn read_residency(self, index: usize) -> Option<GpuAllocationId> {
        let id = *self.reads.get(index)?;
        self.bindings.bind(id).ok()?.allocation_id
    }

    /// Tracks the backing allocation of a pooled write across graph submissions.
    pub fn write_residency(self, index: usize) -> Option<GpuAllocationId> {
        let id = *self.writes.get(index)?;
        let slot = self.bindings.plan.graph.slot(id)?;
        Some(self.bindings.slots.get(slot)?.allocation_id())
    }

    pub fn has_read(self, index: usize) -> bool {
        index < self.reads.len()
    }

    pub fn read(self, index: usize) -> Result<GraphTexture<'a>, WgpuRenderError> {
        self.reads
            .get(index)
            .copied()
            .ok_or(WgpuRenderError::InvalidTarget(
                "render graph pass did not declare this read",
            ))
            .and_then(|id| self.bindings.bind(id))
    }

    pub fn write(self, index: usize) -> Result<GraphTexture<'a>, WgpuRenderError> {
        self.writes
            .get(index)
            .copied()
            .ok_or(WgpuRenderError::InvalidTarget(
                "render graph pass did not declare this write",
            ))
            .and_then(|id| self.bindings.bind(id))
    }
}
