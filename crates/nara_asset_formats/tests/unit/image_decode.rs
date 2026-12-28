use ::image::{ExtendedColorType, ImageEncoder, codecs::png::PngEncoder};

use super::*;

#[cfg(feature = "image-import")]
#[test]
fn png_budget_is_checked_before_reading_compressed_pixels() {
    let size = 256 * 256 * 4;
    let png = encode_rgba8_png(256, 256, &vec![0; size]).unwrap();
    assert!(png.len() < size / 4);
    // Truncating at the IDAT header makes any attempt to decode pixels fail.
    let idat = png.windows(4).position(|tag| tag == b"IDAT").unwrap();
    let header = &png[..idat + 4];
    for bytes in [png.as_slice(), header] {
        assert_eq!(
            inspect_png_dimensions(bytes).unwrap(),
            ImageExtent::new(256, 256)
        );
        assert!(matches!(
            decode_png_rgba_within_budget(bytes, ImageColorSpace::Srgb, size - 1),
            Err(ImageDecodeError::DecodedTooLarge { required, limit })
                if required == size && limit == size - 1
        ));
    }
    assert!(matches!(
        decode_png_rgba_within_budget(header, ImageColorSpace::Srgb, size),
        Err(ImageDecodeError::Decode(_))
    ));
    let image = decode_png_rgba_within_budget(&png, ImageColorSpace::Srgb, size).unwrap();
    assert_eq!(image.pixels().len(), size);
}

#[test]
fn png_at_the_pixel_limit_converts_16_bit_channels_to_rgba8() {
    let width = 4096;
    let height = (MAX_IMPORT_PIXELS / u64::from(width)) as u32;
    let extent = ImageExtent::new(width, height);
    assert_eq!(extent.pixel_count(), MAX_IMPORT_PIXELS);
    let mut encoded = Vec::new();
    {
        let pixel = [0x1111_u16, 0x4444, 0xaaaa, 0xffff].map(u16::to_ne_bytes);
        let pixels = pixel.as_flattened().repeat(MAX_IMPORT_PIXELS as usize);
        PngEncoder::new(&mut encoded)
            .write_image(&pixels, width, height, ExtendedColorType::Rgba16)
            .unwrap();
    }
    assert!(encoded.len() < MAX_PNG_BYTES);

    let decoded = ImageAsset::from_png(&encoded, ImageColorSpace::Srgb).unwrap();
    assert_eq!(decoded.extent(), extent);
    assert_eq!(decoded.pixels().len(), MAX_IMPORT_PIXELS as usize * 4);
    assert!(
        decoded
            .pixels()
            .as_chunks::<4>()
            .0
            .iter()
            .all(|pixel| *pixel == [0x11, 0x44, 0xaa, 0xff])
    );
}

#[test]
fn png_decoder_limits_wire_size_and_dimensions() {
    assert!(matches!(
        ImageAsset::from_png(&vec![0; 16 * 1024 * 1024 + 1], ImageColorSpace::Srgb),
        Err(ImageDecodeError::EncodedTooLarge { .. })
    ));
    use ::image::{ExtendedColorType, ImageEncoder, codecs::png::PngEncoder};

    let mut too_wide = Vec::new();
    PngEncoder::new(&mut too_wide)
        .write_image(&vec![0; 16_385 * 4], 16_385, 1, ExtendedColorType::Rgba8)
        .unwrap();
    assert!(matches!(
        ImageAsset::from_png(&too_wide, ImageColorSpace::Srgb),
        Err(ImageDecodeError::Decode(image::ImageError::Limits(_)))
    ));
}
