use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use nara_asset::image::{
    ImageAsset, ImageColorSpace, ImageContentHash, ImageExtent, ImageFlags, ImageFormat,
    ImageMipLoadError, ImageMipProvider, StreamableImageDescriptor,
};
use nara_render_core::gpu::ColorGradingLut;

use super::*;

struct CountingProvider(AtomicUsize);

impl ImageMipProvider for CountingProvider {
    fn load_mip(&self, level: u32) -> Result<Vec<u8>, ImageMipLoadError> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Err(ImageMipLoadError::Io(std::io::Error::other(format!(
            "unexpected mip {level} read"
        ))))
    }
}

fn streamable_lut_image(
    side: u32,
    tail_base_mip: u32,
    provider: Arc<CountingProvider>,
) -> ImageAsset {
    let extent = ImageExtent::new(side, side * side);
    let mip_count = extent.mip_level_count();
    let mut tail_pixels = Vec::new();
    for level in tail_base_mip..mip_count {
        let ext = extent.mip_extent(level).unwrap();
        tail_pixels.resize(tail_pixels.len() + ext.pixel_count() as usize * 4, 255);
    }
    let descriptor = StreamableImageDescriptor::new(
        extent,
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        ImageFlags::empty(),
        mip_count,
        tail_base_mip,
        ImageContentHash::for_streamable(
            extent,
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            ImageFlags::empty(),
            mip_count,
            [7; 32],
            b"lut",
        ),
        tail_pixels,
        provider,
    )
    .unwrap();
    ImageAsset::from_streamable(descriptor)
}

#[test]
fn color_grading_lut_rejects_non_resident_streamable_images_cleanly() {
    let provider = Arc::new(CountingProvider(AtomicUsize::new(0)));
    let non_resident = streamable_lut_image(16, 2, Arc::clone(&provider));
    assert!(non_resident.try_resident_base_pixels().is_none());

    // Inline construction rejects non-resident streamable LUTs immediately.
    assert!(
        ColorGradingLut::try_from_image(16, nara_asset::AssetSlot::inline(non_resident.clone()),)
            .is_err()
    );

    // Handle-based LUTs also reject non-resident streamable images during resolution.
    let mut world = World::new();
    let mut server = nara_asset::AssetServer::new();
    let handle_non_resident = server.reserve_anonymous::<ImageAsset>().unwrap();
    let handle_resident = server.reserve_anonymous::<ImageAsset>().unwrap();
    let resident_tail0 = streamable_lut_image(16, 0, Arc::clone(&provider));
    assert!(resident_tail0.try_resident_base_pixels().is_some());
    let mut assets = nara_asset::Assets::<ImageAsset>::default();
    assets.insert(handle_non_resident, non_resident.clone());
    assets.insert(handle_resident, resident_tail0.clone());
    world.insert_resource(assets);

    let lut_non_resident = ColorGradingLut::try_from_image(16, handle_non_resident).unwrap();
    assert!(!lut_non_resident.accepts(&non_resident));
    assert!(ColorGrading::resolve_lut_image(&world, Some(&lut_non_resident)).is_none());
    assert_eq!(provider.0.load(Ordering::Relaxed), 0);

    let lut_resident = ColorGradingLut::try_from_image(16, handle_resident).unwrap();
    assert!(lut_resident.accepts(&resident_tail0));
    assert!(ColorGrading::resolve_lut_image(&world, Some(&lut_resident)).is_some());
    assert!(
        ColorGradingLut::try_from_image(16, nara_asset::AssetSlot::inline(resident_tail0),).is_ok()
    );
    assert_eq!(provider.0.load(Ordering::Relaxed), 0);
}
