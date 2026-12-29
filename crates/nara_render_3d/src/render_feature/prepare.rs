use nara_render_core::{
    RenderFramePacket,
    gpu::{GpuAllocationId, RenderPassContext, mesh_asset::MeshPool},
};

/// GPU services available before beginning the active raster pass.
pub struct RenderFeature3dPrepare<'a, 'frame> {
    pub(crate) context: &'a mut RenderPassContext<'frame>,
    pub(crate) scratch: Option<(&'a wgpu::TextureView, GpuAllocationId)>,
    pub(crate) scene_lighting_layout: Option<ColorResources<'a>>,
}

/// Only color hooks have scene lighting and mesh residency available.
#[derive(Clone, Copy)]
pub(crate) struct ColorResources<'a> {
    layout: Option<&'a wgpu::BindGroupLayout>,
    #[cfg(not(target_family = "wasm"))]
    pool: &'a MeshPool,
}

impl<'a, 'frame> RenderFeature3dPrepare<'a, 'frame> {
    pub(crate) fn color(
        context: &'a mut RenderPassContext<'frame>,
        scratch: Option<(&'a wgpu::TextureView, GpuAllocationId)>,
        layout: Option<&'a wgpu::BindGroupLayout>,
        _pool: &'a MeshPool,
    ) -> Self {
        Self {
            context,
            scratch,
            scene_lighting_layout: Some(ColorResources {
                layout,
                #[cfg(not(target_family = "wasm"))]
                pool: _pool,
            }),
        }
    }

    /// Borrows the pooled transient declared by this feature for its current color stage.
    /// The view handle identifies its physical allocation across submissions.
    pub fn scratch_texture(&self) -> Option<&'a wgpu::TextureView> {
        self.scratch.as_ref().map(|(view, _)| *view)
    }

    /// Expires when the graph pool retires the scratch allocation.
    pub fn scratch_residency(&self) -> Option<GpuAllocationId> {
        self.scratch.map(|(_, id)| id)
    }

    pub fn device(&self) -> &'frame wgpu::Device {
        self.context.device
    }

    /// Destination packet for the active feature hook.
    pub fn frame_packet(&self) -> &'frame RenderFramePacket {
        self.context.frame
    }

    /// Queue writes run before the entire submission. Use [`RenderPassContext::upload_buffer`] when
    /// different views in the same submission need different contents.
    pub fn queue(&self) -> &'frame wgpu::Queue {
        self.context.queue
    }

    /// Active command encoder for recording compute passes or GPU buffer/texture copies before the
    /// raster pass starts.
    pub fn encoder(&mut self) -> &mut wgpu::CommandEncoder {
        self.context.encoder
    }

    /// Begins a compute pass on the active frame encoder before the raster pass starts.
    pub fn begin_compute_pass<'pass>(
        &'pass mut self,
        descriptor: &wgpu::ComputePassDescriptor<'_>,
    ) -> wgpu::ComputePass<'pass> {
        self.context.encoder.begin_compute_pass(descriptor)
    }

    /// Records a named scope on the frame encoder. Enable scope profiling to sample it.
    pub fn record_scope<R>(
        &mut self,
        label: &'static str,
        record: impl FnOnce(&mut RenderFeature3dPrepare<'_, 'frame>) -> R,
    ) -> R {
        self.context.record_scope(label, |context| {
            record(&mut RenderFeature3dPrepare {
                context,
                scratch: self.scratch,
                scene_lighting_layout: self.scene_lighting_layout,
            })
        })
    }

    /// Returns the stock group 0 PBR layout matching the active view's scene lighting group.
    pub fn scene_lighting_layout(&self) -> Option<&wgpu::BindGroupLayout> {
        self.scene_lighting_layout
            .and_then(|resources| resources.layout)
    }

    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn rt_mesh_pool(&self) -> crate::gpu::rt_scene::RtMeshPoolHandle {
        crate::gpu::rt_scene::RtMeshPoolHandle::new(
            self.scene_lighting_layout.expect("color feature").pool,
        )
    }
}

impl<'frame> std::ops::Deref for RenderFeature3dPrepare<'_, 'frame> {
    type Target = RenderPassContext<'frame>;

    fn deref(&self) -> &Self::Target {
        self.context
    }
}

impl std::ops::DerefMut for RenderFeature3dPrepare<'_, '_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.context
    }
}
