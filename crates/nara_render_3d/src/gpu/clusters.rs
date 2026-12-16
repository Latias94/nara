use nara_render_core::gpu::WgpuRenderError;
pub(super) use nara_render_data::clusters::CELLS;
pub use nara_render_data::clusters::{ClusterGrid, ClusterSpan, ClusterView};

/// Adapts the CPU table limit to the renderer's binding capacity error.
#[derive(Default)]
pub struct ClusterLists(nara_render_data::clusters::ClusterLists);
impl ClusterLists {
    pub fn pack(
        &mut self,
        entries: impl Iterator<Item = (u32, ClusterSpan)>,
        limit: u64,
    ) -> Result<&[u32], WgpuRenderError> {
        self.0
            .pack(entries, limit)
            .map_err(|_| WgpuRenderError::Capacity("3D cluster lists"))
    }
    pub(super) fn pack_view(
        &mut self,
        lights: Option<impl Iterator<Item = (u32, ClusterSpan)>>,
        probes: Option<impl Iterator<Item = (u32, ClusterSpan)>>,
        limit: u64,
    ) -> Result<(&[u32], u32), WgpuRenderError> {
        self.0
            .pack_view(lights, probes, limit)
            .map_err(|_| WgpuRenderError::Capacity("3D cluster lists"))
    }
}
#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../tests/unit/gpu/clusters/tests/render.rs"]
mod render;

#[cfg(test)]
#[path = "../../tests/unit/gpu/clusters/adapter.rs"]
mod adapter;
