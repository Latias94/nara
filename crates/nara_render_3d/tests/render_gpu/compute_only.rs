use nara_ecs::World;
use nara_render_core::{Extent2d, RenderImage2d, ViewportRect};

use nara_render_3d::RenderFeature3dStage;
use nara_render_3d::{FeatureFlags, Gpu3dPass, RenderFeature3d};
use nara_render_core::{ExtractedView, gpu::WgpuRenderError};

#[cfg(not(target_family = "wasm"))]
#[test]
#[ignore = "requires a native WGPU adapter"]
fn compute_only_feature_never_prepares_draws_or_allocates_raster_scratch() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use nara_core::{Color, Mat4};
    use nara_render_core::{
        ExtractedViews, RenderFrameSourceGeneration, RenderImagePacket, RenderTarget, RenderViewId,
        build_image_render_frame_packet,
        gpu::{PooledTextureDescriptor, RenderInput, Renderer},
    };

    struct Count {
        flags: FeatureFlags,
        calls: Arc<[AtomicUsize; 4]>,
    }

    impl RenderFeature3d for Count {
        fn descriptor(&self) -> nara_render_3d::FeatureDescriptor {
            nara_render_3d::FeatureDescriptor {
                flags: self.flags,
                ..nara_render_3d::FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
            }
        }

        fn scratch_texture(&self, view: &ExtractedView) -> Option<PooledTextureDescriptor> {
            self.calls[0].fetch_add(1, Ordering::Relaxed);
            Some(PooledTextureDescriptor::target(
                view.viewport.extent(),
                wgpu::TextureFormat::Rgba8Unorm,
            ))
        }

        fn compute(
            &mut self,
            _: &mut nara_render_3d::RenderFeature3dPrepare<'_, '_>,
            _: &mut nara_render_3d::ViewBlackboard<'_, '_>,
        ) -> Result<(), WgpuRenderError> {
            self.calls[1].fetch_add(1, Ordering::Relaxed);
            Ok(())
        }

        fn prepare(
            &mut self,
            gpu: &mut nara_render_3d::RenderFeature3dPrepare<'_, '_>,
            _: &mut nara_render_3d::ViewBlackboard<'_, '_>,
        ) -> Result<(), WgpuRenderError> {
            self.calls[2].fetch_add(1, Ordering::Relaxed);
            assert!(gpu.scratch_texture().is_some());
            Ok(())
        }

        fn draw(
            &mut self,
            _: &mut wgpu::RenderPass<'_>,
            _: &mut nara_render_3d::ViewBlackboard<'_, '_>,
        ) -> Result<(), WgpuRenderError> {
            self.calls[3].fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }

    let gpu = crate::request_gpu();
    let mut pass = Gpu3dPass::default();
    let [compute, raster] =
        std::array::from_fn::<_, 2, _>(|_| Arc::new(std::array::from_fn(|_| AtomicUsize::new(0))));
    pass.register_feature(Count {
        flags: FeatureFlags::COMPUTE_ONLY | FeatureFlags::EARLY_COMPUTE,
        calls: compute.clone(),
    });
    pass.register_feature(Count {
        flags: FeatureFlags::empty(),
        calls: raster.clone(),
    });
    let mut renderer = Renderer::new(gpu);
    pass.register(renderer.passes_mut()).unwrap();
    let mut world = World::new();
    let camera = world.spawn(nara_render_3d::Camera::pbr_3d()).id();
    let extent = Extent2d::new(16, 16).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        camera,
        nara_render_core::RenderLayerMask::DEFAULT,
        RenderTarget::Image(image.image()),
        viewport,
        nara_render_3d::CameraProjection::default()
            .view_mapping(Mat4::IDENTITY, viewport)
            .unwrap(),
        0,
        Some(Color::BLACK),
    ));
    let frame = build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        0,
        &views,
        image,
    )
    .unwrap()
    .unwrap();
    let input = RenderInput::capture(&world, frame);
    let _output = renderer.render_to_image(&world, &input).unwrap();
    renderer.poll_gpu().unwrap();
    renderer.check_errors().unwrap();
    let counts = |calls: &[AtomicUsize; 4]| {
        std::array::from_fn::<_, 4, _>(|i| calls[i].load(Ordering::Relaxed))
    };
    assert_eq!(counts(&compute), [0, 1, 0, 0]);
    let [scratch, compute, prepare, draw] = counts(&raster);
    assert!(scratch > 0);
    assert_eq!([compute, prepare, draw], [0, 1, 1]);
}
