use super::{
    ComputeBindGroup, ComputeBinding, ComputeBuffer, ComputePassSpec, ComputeShader,
    GpuComputeGraph, GpuContext, WgpuRenderError,
};

/// A single dispatch. Recording transfers resource handles to the graph.
#[must_use]
pub struct ComputeJob<'a> {
    shader: &'a ComputeShader,
    label: &'a str,
    groups: Vec<ComputeBindGroup<'a>>,
    workgroups: [u32; 3],
    indirect: Option<(&'a ComputeBuffer, u64)>,
}

impl<'a> ComputeJob<'a> {
    pub fn new(shader: &'a ComputeShader, label: &'a str) -> Self {
        Self {
            shader,
            label,
            groups: Vec::new(),
            workgroups: [1; 3],
            indirect: None,
        }
    }
    pub fn bind_group(mut self, group: u32, bindings: &'a [ComputeBinding<'a>]) -> Self {
        self.groups.push(ComputeBindGroup { group, bindings });
        self
    }
    /// Zero extents produce an invalid dispatch, rejected when added to a graph.
    pub fn workgroups_for_extent(extent: [u32; 3], size: [u32; 3]) -> [u32; 3] {
        std::array::from_fn(|i| {
            if size[i] == 0 {
                0
            } else {
                extent[i].div_ceil(size[i])
            }
        })
    }
    pub fn dispatch_for_count_1d(self, count: u32) -> Self {
        self.dispatch_for_extent_3d(count, 1, 1)
    }
    pub fn dispatch_for_extent_2d(self, w: u32, h: u32) -> Self {
        self.dispatch_for_extent_3d(w, h, 1)
    }
    pub fn dispatch_for_extent_3d(self, x: u32, y: u32, z: u32) -> Self {
        let groups = Self::workgroups_for_extent([x, y, z], self.shader.workgroup_size());
        self.dispatch_workgroups(groups)
    }
    pub fn dispatch_workgroups(mut self, groups: [u32; 3]) -> Self {
        self.workgroups = groups;
        self.indirect = None;
        self
    }
    pub fn dispatch_indirect(mut self, buffer: &'a ComputeBuffer, offset: u64) -> Self {
        self.indirect = Some((buffer, offset));
        self.workgroups = [1; 3];
        self
    }
    #[cfg(not(target_family = "wasm"))]
    pub fn record(
        self,
        gpu: &GpuContext,
        graph: &mut GpuComputeGraph,
    ) -> Result<(), WgpuRenderError> {
        pollster::block_on(self.record_async(gpu, graph))
    }
    pub async fn record_async(
        self,
        gpu: &GpuContext,
        graph: &mut GpuComputeGraph,
    ) -> Result<(), WgpuRenderError> {
        graph
            .add_dispatch(
                gpu,
                ComputePassSpec {
                    label: self.label,
                    pipeline: self.shader,
                    bind_groups: &self.groups,
                    workgroups: self.workgroups,
                },
                self.indirect,
            )
            .await
    }
    #[cfg(not(target_family = "wasm"))]
    pub fn record_into(
        self,
        gpu: &GpuContext,
        encoder: &mut (impl crate::gpu::PassEncoder + ?Sized),
    ) -> Result<(), WgpuRenderError> {
        pollster::block_on(self.record_into_async(gpu, encoder))
    }
    pub async fn record_into_async(
        self,
        gpu: &GpuContext,
        encoder: &mut (impl crate::gpu::PassEncoder + ?Sized),
    ) -> Result<(), WgpuRenderError> {
        let mut graph = GpuComputeGraph::new();
        self.record_async(gpu, &mut graph).await?;
        graph.record_into(gpu, encoder)
    }
}
