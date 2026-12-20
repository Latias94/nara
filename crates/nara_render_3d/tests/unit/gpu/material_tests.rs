use super::*;
#[path = "detail_showcase.rs"]
mod detail_showcase;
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
    let (size, cost) = scalar_allocation(&layout, &wgpu::Limits::default()).unwrap();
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
    use nara_render_core::{Extent2d, RenderPlugin, gpu::RenderPass, graph::PassId};
    use nara_render_host::{OffscreenRunner, OffscreenRunnerConfig};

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

#[test]
fn stock_material_controls_only_use_reserved_lanes_and_flags() {
    use crate::{StandardMaterial3d, material::surface::pack_surface};
    let stock = MaterialImages::default().surface_data(&crate::Material3dDescriptor::default());
    let defaults = StandardMaterial3d::default();
    let unchanged = pack_surface(stock, defaults.key());
    assert_eq!(bytemuck::bytes_of(&stock), bytemuck::bytes_of(&unchanged));
    assert_eq!(
        StandardMaterial3d {
            detail_uv_scale: 8.0,
            triplanar_sharpness: 4.0,
            ..defaults
        }
        .key(),
        defaults.key()
    );
    let controls = StandardMaterial3d {
        detail_uv_scale: 8.0,
        detail_albedo_strength: 0.25,
        detail_roughness_strength: 0.5,
        detail_normal_strength: 0.75,
        triplanar_scale: 2.0,
        triplanar_sharpness: 6.0,
    };
    let packed = pack_surface(stock, controls.key());
    let before: &[[u32; 4]] = bytemuck::cast_slice(std::slice::from_ref(&stock));
    let after: &[[u32; 4]] = bytemuck::cast_slice(std::slice::from_ref(&packed));
    assert_eq!(after[5][3], before[5][3] | 48);
    for (index, row) in after.iter().enumerate() {
        assert_eq!(&row[..3], &before[index][..3]);
        if !(10..16).contains(&index) && index != 5 {
            assert_eq!(row, &before[index]);
        }
    }
    assert_eq!(
        after[10..16]
            .iter()
            .map(|r| f32::from_bits(r[3]))
            .collect::<Vec<_>>(),
        [8.0, 0.25, 0.5, 0.75, 2.0, 6.0]
    );
    let invalid = StandardMaterial3d {
        detail_uv_scale: f32::NAN,
        triplanar_scale: -1.0,
        ..controls
    };
    assert_eq!(invalid.key(), defaults.key());
    for (detail_uv_scale, triplanar_scale, flags) in [(0.0, 1.0, 32), (1.0, 0.0, 16)] {
        let key = StandardMaterial3d {
            detail_uv_scale,
            triplanar_scale,
            ..controls
        }
        .key();
        let data = pack_surface(stock, key);
        let words: &[u32] = bytemuck::cast_slice(std::slice::from_ref(&data));
        assert_eq!(words[23] & 48, flags);
    }
}
