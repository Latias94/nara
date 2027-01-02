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
    let (size, cost) =
        scalar_allocation(&layout, &wgpu::Limits::default(), wgpu::Backend::Vulkan).unwrap();
    assert_eq!(
        cost,
        u64::from(size.width * size.height * size.depth_or_array_layers) * 4
    );
    assert_eq!(cost, 96);
    let mut bindings = ImageBindings::new();
    bindings.set_scalar_budget_bytes(2 * cost);
    let old = bindings.reserve_scalar_bytes(cost, 1).unwrap();
    let in_flight = old.clone();
    let replacement = bindings.reserve_scalar_bytes(cost, 2).unwrap();
    drop(old);
    assert_eq!(bindings.scalar_stats().reserved_bytes, 2 * cost);
    assert!(
        matches!(bindings.reserve_scalar_bytes(4, 2), Err(WgpuRenderError::ByteBudget { used, .. }) if used == 2 * cost)
    );
    // Dynamic shrink must preserve active reservation balance (never reset used to 0!).
    bindings.set_scalar_budget_bytes(cost);
    assert_eq!(bindings.scalar_stats().limit_bytes, cost);
    assert_eq!(bindings.scalar_stats().reserved_bytes, 2 * cost);
    assert!(matches!(
        bindings.reserve_scalar_bytes(4, 2),
        Err(WgpuRenderError::ByteBudget { used, limit, .. }) if used == 2 * cost && limit == cost
    ));
    drop(in_flight);
    assert_eq!(bindings.scalar_stats().reserved_bytes, cost);
    drop(replacement);
    assert_eq!(bindings.scalar_stats().reserved_bytes, 0);
}

mod gpu_native {
    use super::*;

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn scalar_atlas_budget_counts_unique_pending_gpu_products() {
        use nara_app::App;
        use nara_render_core::{Extent2d, RenderPlugin, gpu::RenderPass, graph::PassId};
        use nara_render_host::{OffscreenRunner, OffscreenRunnerConfig};

        struct Pack {
            images: ImageBindings,
            layout: wgpu::BindGroupLayout,
        }
        impl RenderPass for Pack {
            fn execute(
                &mut self,
                context: &mut RenderPassContext<'_>,
            ) -> Result<(), WgpuRenderError> {
                let tier = MaterialLayoutTier::FullPbr;
                let binding = (tier, &self.layout);
                let images = scalar_images(4, 37, 1);
                let first = self
                    .images
                    .material(context, binding, 0, &images, None, 1)?;
                assert_eq!(
                    self.images
                        .material(context, binding, 0, &images, None, 1)?,
                    first
                );
                assert_eq!(self.images.scalar_stats().reserved_bytes, 64);
                assert_eq!(self.images.scalar_stats().pending_atlases, 1);
                assert!(matches!(
                    self.images
                        .material(context, binding, 1, &scalar_images(4, 51, 1), None, 1),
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
        let gpu = OffscreenRunner::request_gpu(
            Some(if cfg!(target_os = "macos") {
                wgpu::Backends::METAL
            } else {
                wgpu::Backends::VULKAN
            }),
            None,
        )
        .unwrap();
        assert_eq!(
            gpu.adapter().get_info().backend,
            if cfg!(target_os = "macos") {
                wgpu::Backend::Metal
            } else {
                wgpu::Backend::Vulkan
            }
        );
        let layout = gpu
            .device()
            .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("nara_3d_material_full"),
                entries: &stock_material_entries(MaterialLayoutTier::FullPbr),
            });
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
        images.set_scalar_budget_bytes(64);
        runner
            .renderer_mut()
            .passes_mut()
            .register_overlay(PassId("test.scalar_atlas_budget"), Pack { images, layout })
            .unwrap();
        let output = runner.step(nara_app::FixedTime::DEFAULT_TIMESTEP).unwrap();
        runner.readback_primary(&output).unwrap();
        runner.renderer_mut().check_errors().unwrap();
    }
}

#[test]
fn gl_scalar_padding_is_charged_and_respects_array_limits() {
    let images = scalar_images(4, 37, 1);
    let mut layout = ScalarLayout::new(&images.slots);
    layout.words = 6 * 4 * 4;
    let mut limits = wgpu::Limits {
        max_texture_dimension_2d: 4,
        ..Default::default()
    };
    let (size, bytes) = scalar_allocation(&layout, &limits, wgpu::Backend::Gl).unwrap();
    assert_eq!(size.depth_or_array_layers, 7);
    assert_eq!(bytes, 7 * 4 * 4 * 4);
    limits.max_texture_array_layers = 6;
    assert!(scalar_allocation(&layout, &limits, wgpu::Backend::Gl).is_err());
    assert!(scalar_allocation(&layout, &limits, wgpu::Backend::Vulkan).is_ok());
}
