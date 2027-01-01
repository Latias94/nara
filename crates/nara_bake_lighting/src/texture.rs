use nara_asset::image::{
    AddressMode, FilterMode, ImageAsset, ImageColorSpace, ImageFormat, ImageMip, SamplerDescriptor,
    f16_to_f32,
};
use nara_core::{Color, Vec2, Vec3, Vec4};

pub(super) fn rgb(color: Color) -> Vec3 {
    Vec3::new(color.r, color.g, color.b)
}

pub(super) fn sample(image: &ImageAsset, uv: Vec2, sampler: SamplerDescriptor) -> Vec4 {
    let uv = uv.map(|v| if v.is_finite() { v } else { 0.0 });
    sample_mip(
        image.resident_base_mip(),
        image.format(),
        image.color_space(),
        uv,
        sampler,
    )
}

fn sample_mip(
    mip: ImageMip<'_>,
    format: ImageFormat,
    color_space: ImageColorSpace,
    uv: Vec2,
    sampler: SamplerDescriptor,
) -> Vec4 {
    let extent = mip.extent;
    let bytes = mip.bytes;
    let wrap = |value: f32, mode| match mode {
        AddressMode::ClampToEdge => value.clamp(0.0, 1.0),
        AddressMode::Repeat => value.rem_euclid(1.0),
        AddressMode::MirrorRepeat => 1.0 - (value.rem_euclid(2.0) - 1.0).abs(),
    };
    let x = wrap(uv.x, sampler.address_mode_u) * extent.width as f32;
    let y = wrap(uv.y, sampler.address_mode_v) * extent.height as f32;
    let address = |i: i32, size: u32, mode| {
        let size = size as i32;
        if mode == AddressMode::Repeat {
            i.rem_euclid(size) as usize
        } else {
            i.clamp(0, size - 1) as usize
        }
    };
    let is_hdr = format == ImageFormat::Rgba16Float;
    let texel = |x: i32, y: i32| {
        let x = address(x, extent.width, sampler.address_mode_u);
        let y = address(y, extent.height, sampler.address_mode_v);
        if is_hdr {
            let index = (y * extent.width as usize + x) * 8;
            let r = f16_to_f32(u16::from_le_bytes([bytes[index], bytes[index + 1]]));
            let g = f16_to_f32(u16::from_le_bytes([bytes[index + 2], bytes[index + 3]]));
            let b = f16_to_f32(u16::from_le_bytes([bytes[index + 4], bytes[index + 5]]));
            let a = f16_to_f32(u16::from_le_bytes([bytes[index + 6], bytes[index + 7]]));
            let alpha = if a.is_finite() {
                a.clamp(0.0, 1.0)
            } else {
                1.0
            };
            return super::light::finite_non_neg_clamped(Vec3::new(r, g, b)).extend(alpha);
        }
        let index = (y * extent.width as usize + x) * 4;
        if color_space == ImageColorSpace::Srgb {
            let color = Color::from_srgb_u8(
                bytes[index],
                bytes[index + 1],
                bytes[index + 2],
                bytes[index + 3],
            );
            rgb(color).extend(color.a)
        } else {
            Vec4::from_array(std::array::from_fn(|channel| {
                f32::from(bytes[index + channel]) / 255.0
            }))
        }
    };
    // Bake rays sample level zero. Filter in linear RGB and keep coverage in linear alpha.
    if sampler.mag_filter == FilterMode::Nearest {
        return texel(x.floor() as i32, y.floor() as i32);
    }
    let point = Vec2::new(x - 0.5, y - 0.5);
    let base = point.floor();
    let t = point - base;
    let (x, y) = (base.x as i32, base.y as i32);
    texel(x, y)
        .lerp(texel(x + 1, y), t.x)
        .lerp(texel(x, y + 1).lerp(texel(x + 1, y + 1), t.x), t.y)
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use nara_asset::image::{
        ImageContentHash, ImageExtent, ImageFlags, ImageMipLoadError, ImageMipProvider,
        StreamableImageDescriptor, f32_to_f16,
    };

    use super::*;

    #[test]
    fn invalid_hdr_lanes_are_repaired_before_interpolation() {
        let bytes = [f32::NAN, f32::INFINITY, -1., f32::NAN, 4., 2., 1., 2.]
            .into_iter()
            .flat_map(|v| f32_to_f16(v).to_le_bytes())
            .collect::<Vec<_>>();
        // ImageAsset::new validates HDR values. Exercise the sampler at its raw mip boundary.
        let mip = ImageMip {
            extent: ImageExtent::new(2, 1),
            bytes: &bytes,
        };
        let read = |u| {
            sample_mip(
                mip,
                ImageFormat::Rgba16Float,
                ImageColorSpace::Linear,
                Vec2::new(u, 0.5),
                SamplerDescriptor::LINEAR_CLAMP,
            )
        };
        assert_eq!(read(0.25), Vec4::W);
        assert_eq!(read(0.5), Vec4::new(2., 1., 0.5, 1.));
        assert_eq!(read(0.75), Vec4::new(4., 2., 1., 1.));
    }

    #[test]
    fn invalid_uv_axes_fall_back_to_zero_before_filtering() {
        let image = ImageAsset::new(
            ImageExtent::new(1, 2),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            vec![255, 0, 0, 255, 0, 255, 0, 255],
        )
        .unwrap();
        for bad in [f32::NAN, f32::NEG_INFINITY, f32::INFINITY] {
            for sampler in [
                SamplerDescriptor::LINEAR_CLAMP,
                SamplerDescriptor::NEAREST_CLAMP,
            ] {
                assert_eq!(
                    sample(&image, Vec2::new(bad, 1.), sampler),
                    Vec4::new(0., 1., 0., 1.)
                );
                assert_eq!(
                    sample(&image, Vec2::new(0., bad), sampler),
                    Vec4::new(1., 0., 0., 1.)
                );
            }
        }
    }

    struct CountingProvider(AtomicUsize);
    impl ImageMipProvider for CountingProvider {
        fn load_mip(&self, level: u32) -> Result<Vec<u8>, ImageMipLoadError> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Err(ImageMipLoadError::Io(std::io::Error::other(format!(
                "unexpected mip {level}"
            ))))
        }
    }

    #[test]
    fn sample_reads_resident_tail_on_streamable_ldr_and_hdr_images_without_oob() {
        let provider = Arc::new(CountingProvider(AtomicUsize::new(0)));

        // Streamable 256x256 RGBA8 with 64x64 tail: left red, right green.
        let ldr_extent = ImageExtent::new(256, 256);
        let ldr_mips = ldr_extent.mip_level_count();
        let mut ldr_tail = Vec::new();
        for level in 2..ldr_mips {
            let ext = ldr_extent.mip_extent(level).unwrap();
            for _y in 0..ext.height {
                for x in 0..ext.width {
                    if x < ext.width / 2 {
                        ldr_tail.extend_from_slice(&[255, 0, 0, 255]);
                    } else {
                        ldr_tail.extend_from_slice(&[0, 255, 0, 255]);
                    }
                }
            }
        }
        let ldr = ImageAsset::from_streamable(
            StreamableImageDescriptor::new(
                ldr_extent,
                ImageFormat::Rgba8,
                ImageColorSpace::Linear,
                ImageFlags::empty(),
                ldr_mips,
                2,
                ImageContentHash::for_streamable(
                    ldr_extent,
                    ImageFormat::Rgba8,
                    ImageColorSpace::Linear,
                    ImageFlags::empty(),
                    ldr_mips,
                    [19; 32],
                    b"bake-ldr",
                ),
                ldr_tail,
                Arc::clone(&provider) as Arc<dyn ImageMipProvider>,
            )
            .unwrap(),
        );
        let left = sample(&ldr, Vec2::new(0.25, 0.5), SamplerDescriptor::NEAREST_CLAMP);
        let right = sample(&ldr, Vec2::new(0.75, 0.5), SamplerDescriptor::NEAREST_CLAMP);
        assert!((left.x - 1.0).abs() < 1e-4 && left.y < 1e-4);
        assert!(right.x < 1e-4 && (right.y - 1.0).abs() < 1e-4);

        // Streamable 16x16 Rgba16Float with 4x4 tail: uniform HDR radiance [4.0, 2.0, 0.5, 1.0].
        let hdr_extent = ImageExtent::new(16, 16);
        let hdr_mips = hdr_extent.mip_level_count();
        let mut hdr_tail = Vec::new();
        for level in 2..hdr_mips {
            let ext = hdr_extent.mip_extent(level).unwrap();
            for _ in 0..ext.pixel_count() {
                for lane in [4.0_f32, 2.0, 0.5, 1.0] {
                    hdr_tail.extend_from_slice(&f32_to_f16(lane).to_le_bytes());
                }
            }
        }
        let hdr = ImageAsset::from_streamable(
            StreamableImageDescriptor::new(
                hdr_extent,
                ImageFormat::Rgba16Float,
                ImageColorSpace::Linear,
                ImageFlags::empty(),
                hdr_mips,
                2,
                ImageContentHash::for_streamable(
                    hdr_extent,
                    ImageFormat::Rgba16Float,
                    ImageColorSpace::Linear,
                    ImageFlags::empty(),
                    hdr_mips,
                    [23; 32],
                    b"bake-hdr",
                ),
                hdr_tail,
                Arc::clone(&provider) as Arc<dyn ImageMipProvider>,
            )
            .unwrap(),
        );
        let hdr_sample = sample(&hdr, Vec2::new(0.75, 0.75), SamplerDescriptor::LINEAR_CLAMP);
        assert!((hdr_sample.x - 4.0).abs() < 0.05);
        assert!((hdr_sample.y - 2.0).abs() < 0.05);
        assert!((hdr_sample.z - 0.5).abs() < 0.05);
        assert_eq!(provider.0.load(Ordering::Relaxed), 0);
    }
}
