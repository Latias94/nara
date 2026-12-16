use super::*;
use nara_asset::image::{ImageColorSpace, ImageFormat};

fn scalar_images(extent: u32, value: u8, mips: u32) -> MaterialImages {
    let pixels = (0..mips)
        .map(|level| (extent >> level).max(1).pow(2))
        .sum::<u32>();
    let mut images = MaterialImages::default();
    images.slots[13].image = Some(
        ImageAsset::with_mips(
            nara_asset::image::ImageExtent::new(extent, extent),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            mips,
            vec![value; pixels as usize * 4],
        )
        .unwrap(),
    );
    images
}

#[test]
fn scalar_atlas_accounts_for_packed_mips_padding_and_live_replacements() {
    let images = scalar_images(4, 37, 3);
    let layout = ScalarLayout::new(&images.slots);
    assert_eq!(layout.pages.len(), 1);
    assert_eq!(layout.pages[0].channels, 0b0111);
    assert_eq!(layout.words, 16 + 4 + 1);
    let (size, cost) = layout.allocation(&wgpu::Limits::default()).unwrap();
    assert_eq!(
        cost,
        u64::from(size.width * size.height * size.depth_or_array_layers) * 4
    );
    assert_eq!(cost, 96);
    let mut bindings = ImageBindings::new();
    bindings.scalar_budget = GpuByteBudget::new(2 * cost);
    let old = bindings.reserve_scalar_bytes(cost, 1).unwrap();
    let in_flight = old.clone();
    let replacement = bindings.reserve_scalar_bytes(cost, 2).unwrap();
    drop(old);
    assert_eq!(bindings.scalar_stats().reserved_bytes, 2 * cost);
    assert!(
        matches!(bindings.reserve_scalar_bytes(4, 2), Err(WgpuRenderError::ByteBudget { used, .. }) if used == 2 * cost)
    );
    drop(in_flight);
    assert_eq!(bindings.scalar_stats().reserved_bytes, cost);
    drop(replacement);
    assert_eq!(bindings.scalar_stats().reserved_bytes, 0);
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn scalar_atlas_budget_counts_unique_pending_gpu_products() {
    use nara_app::App;
    use nara_render_core::{
        Extent2d, RenderPlugin,
        gpu::{OffscreenRunner, OffscreenRunnerConfig, RenderPass},
        graph::PassId,
    };

    struct Pack {
        images: ImageBindings,
        pipelines: super::super::pipeline::Pipelines,
    }
    impl RenderPass for Pack {
        fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
            let tier = MaterialLayoutTier::FullPbr;
            let binding = (tier, self.pipelines.material_layout(tier));
            let images = scalar_images(4, 37, 1);
            let first = self.images.material(context, binding, &images, 1)?;
            assert_eq!(self.images.material(context, binding, &images, 1)?, first);
            assert_eq!(self.images.scalar_stats().reserved_bytes, 64);
            assert_eq!(self.images.scalar_stats().pending_atlases, 1);
            assert!(matches!(
                self.images
                    .material(context, binding, &scalar_images(4, 51, 1), 1),
                Err(WgpuRenderError::ByteBudget {
                    requested: 64,
                    used: 64,
                    limit: 64,
                    ..
                })
            ));
            Ok(())
        }
    }
    let gpu = OffscreenRunner::request_gpu(Some(wgpu::Backends::VULKAN), None).unwrap();
    assert_eq!(gpu.adapter().get_info().backend, wgpu::Backend::Vulkan);
    let pipelines = super::super::pipeline::Pipelines::new(gpu.device(), None);
    let mut app = App::new();
    app.add_plugins(RenderPlugin::default()).unwrap();
    let mut runner = OffscreenRunner::builder(
        gpu,
        app,
        Extent2d::new(4, 4).unwrap(),
        OffscreenRunnerConfig::default(),
    )
    .unwrap()
    .start()
    .unwrap();
    let mut images = ImageBindings::new();
    images.scalar_budget = GpuByteBudget::new(64);
    runner
        .renderer_mut()
        .passes_mut()
        .register_overlay(
            PassId("test.scalar_atlas_budget"),
            Pack { images, pipelines },
        )
        .unwrap();
    let output = runner.step(nara_app::FixedTime::DEFAULT_TIMESTEP).unwrap();
    runner.readback_primary(&output).unwrap();
    runner.renderer_mut().check_errors().unwrap();
}

impl ImageBindings {
    pub(in crate::gpu) fn frame_image_group(
        &self,
        view: &wgpu::TextureView,
    ) -> Option<&wgpu::BindGroup> {
        self.materials.iter().find_map(|(key, binding)| {
            key.frame_views
                .iter()
                .flatten()
                .any(|target| target == view)
                .then_some(&binding.group)
        })
    }
}
