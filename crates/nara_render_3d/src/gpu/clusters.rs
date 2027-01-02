pub use super::skinning;
use crate::gpu::GpuResult;
mod gpu;
use nara_core::{Vec3, ViewMapping3d, ViewportRect};
use nara_render_data_3d::view_geometry::{CameraGeometry3d, ViewJitter3d};

/// Construct the grid in the same basis as the compute planes. This also keeps
/// the logarithmic scale independent of the absolute far-plane translation.
pub(super) struct RelativeGrid {
    pub(super) grid: ClusterGrid,
    origin: Vec3,
}

impl RelativeGrid {
    pub(super) fn new(
        camera: CameraGeometry3d,
        origin: Vec3,
        viewport: ViewportRect,
        jitter: ViewJitter3d,
    ) -> Self {
        let mapping = ViewMapping3d::new(camera.relative_clip(origin));
        let relative = mapping.and_then(CameraGeometry3d::new);
        let (camera, origin) = relative.map_or((camera, Vec3::ZERO), |local| (local, origin));
        Self {
            grid: ClusterGrid::new(camera, viewport, jitter),
            origin,
        }
    }

    pub(super) fn near_center(&self, raster_origin: Vec3) -> Vec3 {
        let rows: [[f32; 4]; 3] = bytemuck::cast(self.grid.view);
        (Vec3::from_slice(&rows[1]).as_dvec3()
            + (self.origin.as_dvec3() - raster_origin.as_dvec3()))
        .as_vec3()
    }

    /// Match the raster basis even when the culling grid uses a different origin.
    pub(super) fn relative_view(&self, raster_origin: Vec3) -> ClusterView {
        let mut rows: [[f32; 4]; 3] = bytemuck::cast(self.grid.view);
        rows[1][..3].copy_from_slice(&self.near_center(raster_origin).to_array());
        bytemuck::cast(rows)
    }

    pub(super) fn sphere(&self, center: Vec3, radius: f32) -> Option<ClusterSpan> {
        self.grid.sphere(
            (center.as_dvec3() - self.origin.as_dvec3()).as_vec3(),
            radius,
        )
    }

    pub(super) fn assign(
        &self,
        offset: usize,
        spheres: impl Iterator<Item = (Vec3, f32)>,
    ) -> impl Iterator<Item = (u32, ClusterSpan)> {
        self.grid.assign(
            offset,
            spheres.map(|(p, r)| ((p.as_dvec3() - self.origin.as_dvec3()).as_vec3(), r)),
        )
    }
}

pub(super) use gpu::ClusterInput;
pub use gpu::{GpuClusterBackendStatus, GpuClusterConfig, GpuClusterCuller, GpuClusterLists};
use nara_render_core::gpu::WgpuRenderError;
pub use nara_render_data_3d::clusters::{ClusterGrid, ClusterSpan, ClusterView};
use nara_render_data_3d::clusters::{
    ClusterPackPlan, PreparedClusterSlice, SLICES, pack_slices_sequential,
};

#[cfg(not(target_arch = "wasm32"))]
const CLUSTER_PAR_SPAN_THRESHOLD: usize = 32;
#[cfg(not(target_arch = "wasm32"))]
const CLUSTER_SLICE_CHUNK: usize = 3;

fn pack_slices(plan: &ClusterPackPlan<'_>, slices: [PreparedClusterSlice<'_>; SLICES]) {
    #[cfg(not(target_arch = "wasm32"))]
    if plan.span_count() >= CLUSTER_PAR_SPAN_THRESHOLD {
        pack_slices_parallel(plan, slices);
        return;
    }
    pack_slices_sequential(plan, slices);
}

#[cfg(not(target_arch = "wasm32"))]
fn pack_slices_parallel(plan: &ClusterPackPlan<'_>, slices: [PreparedClusterSlice<'_>; SLICES]) {
    let mut slots = slices.map(Some);
    nara_app::tasks::compute_pool().scope(|scope| {
        for chunk in slots.chunks_mut(CLUSTER_SLICE_CHUNK) {
            scope.spawn(async move {
                for slot in chunk {
                    if let Some(slice) = slot.take() {
                        plan.pack_slice(slice);
                    }
                }
            });
        }
    });
}

/// Adapts the CPU table limit to the renderer's binding capacity error and runs Pass 2
/// Z-slice writes in parallel on native targets.
#[derive(Default)]
pub struct ClusterLists {
    cpu: nara_render_data_3d::clusters::ClusterLists,
    config: GpuClusterConfig,
    status: GpuClusterBackendStatus,
    culler: Option<Box<GpuClusterCuller>>,
}
impl ClusterLists {
    pub(super) fn clear_gpu(&mut self) {
        self.culler = None;
        self.status = GpuClusterBackendStatus::default();
    }

    pub fn pack(
        &mut self,
        entries: impl Iterator<Item = (u32, ClusterSpan)>,
        limit: u64,
    ) -> GpuResult<&[u32]> {
        self.cpu
            .pack_with(entries, limit, pack_slices)
            .map_err(|_| WgpuRenderError::Capacity("3D cluster lists"))
    }
    pub(super) fn pack_decals(
        &mut self,
        entries: impl Iterator<Item = (u32, ClusterSpan)>,
        records: &[u32],
        limit: u64,
    ) -> GpuResult<&[u32]> {
        self.cpu
            .pack_view_full_with(
                None::<std::iter::Empty<_>>,
                None::<std::iter::Empty<_>>,
                Some(entries),
                records,
                limit,
                pack_slices,
            )
            .map(|(words, _)| words)
            .map_err(|_| WgpuRenderError::Capacity("3D decal clusters"))
    }
    pub fn pack_view(
        &mut self,
        lights: Option<impl Iterator<Item = (u32, ClusterSpan)>>,
        probes: Option<impl Iterator<Item = (u32, ClusterSpan)>>,
        limit: u64,
    ) -> GpuResult<(&[u32], u32)> {
        self.cpu
            .pack_view_with(lights, probes, limit, pack_slices)
            .map_err(|_| WgpuRenderError::Capacity("3D cluster lists"))
    }
}
#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../tests/unit/gpu/clusters/tests/render.rs"]
mod gpu_native;

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../tests/unit/gpu/clusters/lifecycle.rs"]
mod lifecycle;

#[cfg(test)]
#[path = "../../tests/unit/gpu/clusters/adapter.rs"]
mod adapter;

#[cfg(test)]
mod parity_tests {
    use super::*;
    use nara_core::{Mat4, Vec3};
    use nara_render_core::ViewportRect;
    use nara_render_data::CameraProjection;
    use nara_render_data_3d::view_geometry::{CameraGeometry3d as Camera, ViewJitter3d};

    fn test_grid() -> ClusterGrid {
        let viewport = ViewportRect::new(0, 0, 1280, 720).unwrap();
        let mapping = CameraProjection::default()
            .view_mapping(Mat4::IDENTITY, viewport)
            .unwrap();
        ClusterGrid::new(
            Camera::new(mapping).unwrap(),
            viewport,
            ViewJitter3d::default(),
        )
    }

    #[test]
    fn relative_plane_retains_sub_pixel_depth_at_100_km() {
        let origin = Vec3::splat(100_000.0);
        let mut grid = test_grid();
        let mut rows: [[f32; 4]; 3] = bytemuck::cast(grid.view);
        let near = Vec3::new(0.0, 0.0, -0.001);
        rows[1][..3].copy_from_slice(&near.to_array());
        grid.view = bytemuck::cast(rows);
        let relative = RelativeGrid { grid, origin };
        let uploaded: [[f32; 4]; 3] = bytemuck::cast(relative.relative_view(origin));
        assert_eq!(
            uploaded.map(|r| r.map(f32::to_bits)),
            rows.map(|r| r.map(f32::to_bits))
        );
        assert_eq!(relative.near_center(origin), near);
    }

    #[test]
    fn clusters_parallel_z_slice_pack_and_pack_view_are_bit_identical_to_sequential() {
        let grid = test_grid();
        let mut parallel = ClusterLists::default();
        let mut sequential = nara_render_data_3d::clusters::ClusterLists::default();

        for (light_count, probe_count, dense) in [
            (0usize, 0usize, false),
            (16, 4, false),
            (32, 8, false),
            (64, 16, true),
            (128, 32, false),
            (256, 48, true),
            (512, 64, false),
        ] {
            let lights = || {
                (0..light_count).filter_map(|i| {
                    let x = ((i % 19) as f32 - 9.0) * 1.4;
                    let y = (((i / 19) % 11) as f32 - 5.0) * 1.1;
                    let z = -1.5 - (i as f32) * 0.25;
                    let radius = if dense || i % 7 == 0 { 24.0 } else { 1.75 };
                    Some(((i * 37) as u32, grid.sphere(Vec3::new(x, y, z), radius)?))
                })
            };
            let probes = || {
                (0..probe_count).filter_map(|i| {
                    let x = ((i % 9) as f32 - 4.0) * 2.5;
                    let z = -2.0 - (i as f32) * 1.5;
                    let radius = if dense { 18.0 } else { 3.5 };
                    Some((i as u32, grid.sphere(Vec3::new(x, 0.5, z), radius)?))
                })
            };

            let seq_words = sequential.pack(lights(), 128 << 20).unwrap();
            let par_words = parallel.pack(lights(), 128 << 20).unwrap();
            assert_eq!(
                par_words, seq_words,
                "pack mismatch for {light_count} lights"
            );

            let (seq_view, seq_offset) = sequential
                .pack_view(Some(lights()), Some(probes()), 128 << 20)
                .unwrap();
            let (par_view, par_offset) = parallel
                .pack_view(Some(lights()), Some(probes()), 128 << 20)
                .unwrap();
            assert_eq!(par_offset, seq_offset, "probe_offset mismatch");
            assert_eq!(par_view, seq_view, "pack_view mismatch");

            let exact_bytes = std::mem::size_of_val(seq_view) as u64;
            assert!(matches!(
                parallel.pack_view(Some(lights()), Some(probes()), exact_bytes - 1),
                Err(WgpuRenderError::Capacity("3D cluster lists"))
            ));
            assert!(
                parallel
                    .pack_view(Some(lights()), Some(probes()), exact_bytes)
                    .is_ok()
            );
        }
    }
}
