use std::sync::Arc;

use nara_asset_core::{
    AssetSourcePath, HEIGHTFIELD_IMPORTER, NpakEntryKind, SuffixClassification,
    builtin_importer_primary_kind, classify_authoring_suffix, requires_cooked_importer,
};
use nara_asset_formats::heightfield::{Heightfield3dAsset, Heightfield3dLoader, HeightfieldError};
use nara_core::{Affine3A, Quat, Vec2, Vec3};

#[test]
fn heightfield_sources_use_the_builtin_importer() {
    let path = AssetSourcePath::new("terrain/Hill.HEIGHTFIELD.RON").unwrap();
    let SuffixClassification::Importer {
        suffix,
        importer,
        primary_kind,
    } = classify_authoring_suffix(&path).expect("heightfield source classification")
    else {
        panic!("expected a built-in importer");
    };
    assert_eq!(suffix, "heightfield.ron");
    assert_eq!(importer, "nara.heightfield");
    assert_eq!(primary_kind, Some(NpakEntryKind::Heightfield));
    assert_eq!(primary_kind.unwrap().to_wire(), 28);
    assert_eq!(Heightfield3dLoader::kind(), NpakEntryKind::Heightfield);
    assert_eq!(builtin_importer_primary_kind(HEIGHTFIELD_IMPORTER), None);
    assert!(requires_cooked_importer(&path));
}

#[test]
fn heightfield_codec_preserves_grid_order_scale_and_splats() {
    let field = Heightfield3dAsset::new(
        2,
        2,
        Vec2::new(4.0, 2.0),
        2.0,
        Arc::from([0.0, 2.0, 1.0, 9.0]),
    )
    .unwrap()
    .with_splat_weights([[255, 0, 0, 0]; 4])
    .unwrap();
    let bytes = field.encode_cooked().unwrap();
    assert_eq!(&bytes[..8], b"NTER\x01\x00\x01\x00");
    let decoded = Heightfield3dAsset::from_cooked(&bytes).unwrap();
    assert_eq!(decoded.encode_cooked().unwrap(), bytes);
    assert_eq!(decoded.height_range(), (0.0, 18.0));
    assert_eq!(
        decoded.vertices().collect::<Vec<_>>(),
        [
            Vec3::new(-2.0, 0.0, -1.0),
            Vec3::new(2.0, 4.0, -1.0),
            Vec3::new(-2.0, 2.0, 1.0),
            Vec3::new(2.0, 18.0, 1.0),
        ]
    );
    assert_eq!(decoded.sample_height(0.0, 0.0), Some(3.0));
    assert_eq!(decoded.sample_height(1.0, 0.5), Some(10.5));

    let mut unsupported = bytes.clone();
    unsupported[4] = 2;
    assert_eq!(
        Heightfield3dAsset::from_cooked(&unsupported).unwrap_err(),
        HeightfieldError::UnsupportedVersion(2)
    );
    assert!(Heightfield3dAsset::from_cooked(&bytes[..bytes.len() - 1]).is_err());
}

#[test]
fn world_sampling_uses_the_affine_and_its_inverse_transpose() {
    let field = Heightfield3dAsset::new(
        2,
        2,
        Vec2::new(4.0, 2.0),
        2.0,
        Arc::from([0.0, 2.0, 1.0, 9.0]),
    )
    .unwrap();
    let scale = Vec3::new(2.0, 3.0, 0.5);
    let rotation = Quat::from_rotation_z(0.4) * Quat::from_rotation_y(-0.3);
    let transform =
        Affine3A::from_scale_rotation_translation(scale, rotation, Vec3::new(15.0, 4.0, -2.0));
    let world = transform.transform_point3(Vec3::new(-1.0, 4.0, -0.5));
    let surface = field.sample_surface_world(transform, world).unwrap();
    assert!(surface.abs_diff_eq(transform.transform_point3(Vec3::new(-1.0, 1.5, -0.5)), 1e-5));
    assert_eq!(field.sample_height_world(transform, world), Some(surface.y));
    let expected_normal = (rotation * (Vec3::new(-1.0, 1.0, -1.0) / scale)).normalize();
    assert!(
        field
            .sample_normal_world(transform, world)
            .unwrap()
            .abs_diff_eq(expected_normal, 1e-6)
    );
    assert_eq!(
        field.sample_splat_world(transform, world),
        [1.0, 0.0, 0.0, 0.0]
    );
    assert_eq!(
        field.sample_height_world(Affine3A::from_scale(Vec3::new(1.0, 0.0, 1.0)), world),
        None
    );
}

#[cfg(feature = "authoring")]
mod source {
    use nara_asset_formats::heightfield::{
        HeightfieldSource, HeightfieldSourceData, HeightfieldSourceError,
    };

    const GRID: &str = r#"(version: 1, size: (4.0, 2.0), data: Grid(rows: 2, columns: 2, heights: [0.0, 1.0, 2.0, 3.0]))"#;
    const IMAGE: &str = r#"(version: 1, size: (4.0, 2.0), data: Image(path: "height.png", min_height: -1.0, max_height: 1.0))"#;

    #[test]
    fn source_defaults_scale_and_validates_a_versioned_schema() {
        let source = HeightfieldSource::from_ron(GRID).unwrap();
        assert_eq!(source.version, 1);
        assert_eq!(source.height_scale, 1.0);
        assert_eq!(source.size, [4.0, 2.0]);
        assert!(
            matches!(source.data, HeightfieldSourceData::Grid { rows: 2, columns: 2, ref heights } if heights == &[0.0, 1.0, 2.0, 3.0])
        );
        assert_eq!(
            HeightfieldSource::from_ron(&ron::to_string(&source).unwrap()).unwrap(),
            source
        );
        assert!(matches!(
            HeightfieldSource::from_ron(&GRID.replace("version: 1", "version: 2")),
            Err(HeightfieldSourceError::UnsupportedVersion(2))
        ));
        for invalid in [
            GRID.replace("version: 1, ", ""),
            GRID.replace("size:", "unknown: 1, size:"),
            GRID.replace("rows: 2", "rows: 2, unknown: 1"),
            GRID.replace("size: (4.0, 2.0)", "size: (0.0, 2.0)"),
            GRID.replace("size: (4.0, 2.0)", "size: (inf, 2.0)"),
            GRID.replace("data:", "height_scale: 0.0, data:"),
            GRID.replace("data:", "height_scale: NaN, data:"),
            GRID.replace("data:", "height_scale: 3.4e38, data:"),
            GRID.replace("rows: 2", "rows: 1"),
            GRID.replace("rows: 2", "rows: 1000000000"),
            GRID.replace("0.0, 1.0, 2.0, 3.0", "0.0, 1.0, 2.0"),
            GRID.replace("0.0, 1.0, 2.0, 3.0", "NaN, 1.0, 2.0, 3.0"),
            IMAGE.replace("max_height: 1.0", "max_height: -2.0"),
            IMAGE.replace("max_height: 1.0", "max_height: inf"),
            IMAGE.replace("min_height: -1.0", "min_height: NaN"),
            IMAGE.replace("height.png", "height.jpg"),
            IMAGE.replace("max_height: 1.0", "max_height: 1.0, unknown: 1"),
        ] {
            assert!(HeightfieldSource::from_ron(&invalid).is_err(), "{invalid}");
        }
    }

    #[cfg(feature = "heightfield-import")]
    mod cook {
        use std::io::Cursor;

        use ::image::{DynamicImage, GrayImage, ImageBuffer, ImageFormat, Luma, Rgba, RgbaImage};
        use nara_asset_core::ImportError;
        use nara_asset_formats::heightfield::Heightfield3dAsset;

        use super::*;

        fn png(image: DynamicImage) -> Vec<u8> {
            let mut bytes = Cursor::new(Vec::new());
            image.write_to(&mut bytes, ImageFormat::Png).unwrap();
            bytes.into_inner()
        }

        fn bake_image(bytes: Vec<u8>) -> Result<Heightfield3dAsset, ImportError> {
            HeightfieldSource::from_ron(IMAGE).unwrap().cook(|path| {
                assert_eq!(path, "height.png");
                Ok(bytes)
            })
        }

        #[test]
        fn inline_grid_cooks_without_a_heightmap_read() {
            let field = HeightfieldSource::from_ron(GRID)
                .unwrap()
                .cook(|_| unreachable!())
                .unwrap();
            assert_eq!(field.heights().as_ref(), &[0.0, 1.0, 2.0, 3.0]);
        }

        #[test]
        fn luma16_preserves_all_bits_and_rectangular_axis_order() {
            let image =
                ImageBuffer::<Luma<u16>, _>::from_raw(3, 2, vec![0, 1, 65535, 32768, 256, 257])
                    .unwrap();
            let field = HeightfieldSource::from_ron(&IMAGE.replace(
                "min_height: -1.0, max_height: 1.0",
                "min_height: 0.0, max_height: 65535.0",
            ))
            .unwrap()
            .cook(|_| Ok(png(DynamicImage::ImageLuma16(image))))
            .unwrap();
            assert_eq!((field.rows(), field.columns()), (2, 3));
            assert_eq!(
                field.heights().as_ref(),
                &[0.0, 1.0, 65535.0, 32768.0, 256.0, 257.0]
            );
            assert_eq!(field.sample_height(0.0, 1.0), Some(256.0));
            assert_eq!(field.sample_height(2.0, 1.0), Some(257.0));
        }

        #[test]
        fn eight_bit_grayscale_and_rgba_use_unmanaged_sample_values() {
            let gray = GrayImage::from_raw(2, 2, vec![0, 1, 128, 255]).unwrap();
            let rgba = RgbaImage::from_raw(
                2,
                2,
                vec![0, 255, 255, 255, 1, 0, 0, 0, 128, 1, 1, 255, 255, 0, 255, 0],
            )
            .unwrap();
            let gray = bake_image(png(DynamicImage::ImageLuma8(gray))).unwrap();
            let rgba = bake_image(png(DynamicImage::ImageRgba8(rgba))).unwrap();
            assert_eq!(gray.heights().as_ref(), rgba.heights().as_ref());
            let expected =
                [0, 1, 128, 255].map(|value| (2.0 * f64::from(value) / 255.0 - 1.0) as f32);
            assert_eq!(rgba.heights().as_ref(), &expected);
        }

        #[test]
        fn image_cook_rejects_malformed_oversize_or_unsupported_png() {
            for invalid in [
                b"not a png".to_vec(),
                vec![0; 16 * 1024 * 1024 + 1],
                png(DynamicImage::ImageLuma8(GrayImage::new(1, 4))),
                png(DynamicImage::ImageLuma8(GrayImage::new(16_385, 2))),
                png(DynamicImage::ImageLuma8(GrayImage::new(4097, 4097))),
                png(DynamicImage::ImageRgba16(ImageBuffer::from_pixel(
                    2,
                    2,
                    Rgba([0u16; 4]),
                ))),
            ] {
                assert!(bake_image(invalid).is_err());
            }
        }
    }
}
