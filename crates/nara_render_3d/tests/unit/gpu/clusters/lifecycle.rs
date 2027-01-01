use crate::{CameraProjection, Gpu3dPass};
use nara_core::{Color, Vec3};
use nara_ecs::World;
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
    RenderImagePacket, RenderTarget, RenderViewId, ViewLoadOp, ViewportRect,
    build_image_render_frame_packet,
};

#[test]
fn small_light_planes_and_positions_are_translation_invariant() {
    use super::ClusterInput;
    use nara_core::Mat4;
    use nara_render_data_3d::view_geometry::CameraGeometry3d;
    let packed = |origin, near| {
        let viewport = ViewportRect::new(0, 0, 1280, 720).unwrap();
        let projection = CameraProjection::Perspective {
            fov_y: 1.1,
            near,
            far: Some(64.),
        };
        let camera = CameraGeometry3d::new(
            projection
                .view_mapping(Mat4::from_translation(origin), viewport)
                .unwrap(),
        )
        .unwrap();
        let jitter = Default::default();
        let grid = super::RelativeGrid::new(camera, origin, viewport, jitter);
        let lights = [(origin + Vec3::new(2., 1., -5.), 0.5)];
        ClusterInput::new(camera, jitter, &grid, 0, lights.into_iter())
            .unwrap()
            .data
    };
    for (near, offset) in [(0.25, 1_000_000.), (0.1, 1_000_000.), (0.05, 2_097_152.)] {
        assert_eq!(
            packed(Vec3::ZERO, near),
            packed(Vec3::splat(offset), near),
            "near={near} offset={offset}"
        );
    }
}

#[test]
fn cluster_culler_retires_with_pass_resources() {
    use super::{GpuClusterConfig, GpuClusterCuller};
    use nara_render_core::gpu::RenderViewPass;
    let gpu = crate::gpu::gpu_driven::noop_gpu(None);
    let mut pass = Gpu3dPass::default();
    pass.set_gpu_cluster_config(GpuClusterConfig::ForceGpu);
    for reset in 0..4 {
        pass.light_clusters.culler = Some(Box::new(GpuClusterCuller::new(&gpu)));
        match reset {
            0 => pass.reset_device_state(),
            1 => pass.clear_caches(),
            2 => pass.on_removed(),
            _ => pass.begin_frame_extraction(&World::new(), &[], true),
        }
        assert!(pass.light_clusters.culler.is_none(), "reset {reset}");
        assert_eq!(pass.light_clusters.config, GpuClusterConfig::ForceGpu);
    }
}

#[test]
fn live_views_keep_cluster_resources_only_in_the_same_world() {
    use super::GpuClusterCuller;
    use nara_render_core::gpu::RenderViewPass;
    let gpu = crate::gpu::gpu_driven::noop_gpu(None);
    let mut pass = Gpu3dPass::default();
    let mut world = World::new();
    let extent = Extent2d::new(64, 64).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        view_layers: nara_render_core::RenderLayerMask::DEFAULT,
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: world.spawn(crate::Camera::pbr_3d()).id(),
        target: RenderTarget::Image(image.image()),
        order: 0,
        viewport,
        mapping: CameraProjection::default()
            .view_mapping(nara_core::Mat4::IDENTITY, viewport)
            .unwrap()
            .into(),
        load: ViewLoadOp::Clear(Color::BLACK),
    });
    let packet = build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
        image,
    )
    .unwrap()
    .unwrap();
    pass.scene.instances.sync(&world, &pass.lod_views);
    pass.light_clusters.culler = Some(Box::new(GpuClusterCuller::new(&gpu)));
    pass.begin_frame_extraction(&world, &[&packet], true);
    assert!(pass.light_clusters.culler.is_some());
    pass.begin_frame_extraction(&World::new(), &[&packet], true);
    assert!(pass.light_clusters.culler.is_none());
}
