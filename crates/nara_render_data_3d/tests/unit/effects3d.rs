use super::*;
use nara_asset::image::{
    ImageContentHash, ImageExtent, ImageFlags, ImageMipProvider, StreamableImageDescriptor,
};

#[test]
fn decal_channels_preserve_coverage_and_decode_by_role() {
    let image = ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        vec![128, 128, 0, 63],
    )
    .unwrap();
    let read = |role| DecalPixels::new(&image, role).unwrap().pixels[0];
    let color = read(DecalTextureRole3d::Albedo);
    let orm = read(DecalTextureRole3d::Orm);
    assert!(color[0] < orm[0]);
    assert_eq!(color[3], positive_half(63. / 255.));
    assert_eq!(color[3], orm[3]);
    assert_eq!(read(DecalTextureRole3d::NormalRg)[2], positive_half(1.));
    let mut block = vec![0; 16];
    block[0] = 128;
    block[8] = 128;
    let bc5 = ImageAsset::new(
        ImageExtent::new(4, 4),
        ImageFormat::Bc5,
        ImageColorSpace::Linear,
        block,
    )
    .unwrap();
    let pixels = DecalPixels::new(&bc5, DecalTextureRole3d::Normal).unwrap();
    assert_eq!(pixels.rows(0..4).count(), 16);
    assert_eq!(
        pixels.pixels[0],
        [
            positive_half(128. / 255.),
            positive_half(128. / 255.),
            positive_half(1.),
            positive_half(1.)
        ]
    );
}
#[test]
fn streamable_decal_fetches_logical_mip_zero() {
    struct Source;
    impl ImageMipProvider for Source {
        fn load_mip(&self, level: u32) -> Result<Vec<u8>, ImageMipLoadError> {
            assert_eq!(level, 0);
            Ok(vec![255; 16])
        }
    }
    let extent = ImageExtent::new(2, 2);
    let format = ImageFormat::Rgba8;
    let space = ImageColorSpace::Linear;
    let flags = ImageFlags::empty();
    let id = ImageContentHash::for_streamable(extent, format, space, flags, 2, [0; 32], b"decal");
    let image = ImageAsset::from_streamable(
        StreamableImageDescriptor::new(
            extent,
            format,
            space,
            flags,
            2,
            1,
            id,
            vec![0; 4],
            std::sync::Arc::new(Source),
        )
        .unwrap(),
    );
    assert_eq!(
        DecalPixels::new(&image, DecalTextureRole3d::Orm)
            .unwrap()
            .pixels,
        vec![[positive_half(1.); 4]; 4]
    );
}

#[test]
fn only_albedo_unpremultiplies_in_linear_space_with_black_at_zero_alpha() {
    for space in [ImageColorSpace::Linear, ImageColorSpace::Srgb] {
        let image = ImageAsset::new(
            ImageExtent::new(2, 1),
            ImageFormat::Rgba8,
            space,
            vec![64, 32, 0, 128, 16, 32, 64, 0],
        )
        .unwrap()
        .try_with_flags(ImageFlags::PREMULTIPLIED_ALPHA)
        .unwrap();
        let color = DecalPixels::new(&image, DecalTextureRole3d::Albedo).unwrap();
        let r = if space == ImageColorSpace::Srgb {
            Color::from_srgb_u8(64, 32, 0, 128).r
        } else {
            64. / 255.
        };
        assert_eq!(color.pixels[0][0], positive_half(r / (128. / 255.)));
        assert_eq!(color.pixels[0][3], positive_half(128. / 255.));
        assert_eq!(color.pixels[1], [0; 4]);
        for role in [
            DecalTextureRole3d::Orm,
            DecalTextureRole3d::Normal,
            DecalTextureRole3d::NormalRg,
        ] {
            let data = DecalPixels::new(&image, role).unwrap();
            assert_eq!(data.pixels[0][0], positive_half(64. / 255.));
            assert_eq!(data.pixels[1][0], positive_half(16. / 255.));
        }
    }
}
