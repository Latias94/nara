use std::fs;

use nara_app::App;

use crate::image::{ImageAsset, ImageColorSpace, ImagePlugin, encode_rgba8_png};
use crate::{AssetAppExt, AssetPlugin, AssetServer, Assets, RuntimeAssetSource, load_asset_sync};

#[test]
fn project_png_uses_the_sidecar_color_space() {
    const ID: &str = "0193a100-1111-7000-8000-000000000001";
    let project = tempfile::tempdir().unwrap();
    let assets = project.path().join("assets");
    fs::create_dir(&assets).unwrap();
    let pixels = [12, 78, 134, 255];
    let png = encode_rgba8_png(1, 1, &pixels).unwrap();
    fs::write(assets.join("pixel.png"), png).unwrap();
    fs::write(
        assets.join("pixel.png.meta"),
        format!(r#"(id: "{ID}", importer: "nara.image", settings: (srgb: false))"#),
    )
    .unwrap();

    let mut app = App::new();
    app.add_plugins((AssetPlugin, ImagePlugin)).unwrap();
    app.set_asset_source(RuntimeAssetSource::from_project_dir(project.path(), "assets").unwrap())
        .unwrap();
    let world = app.world_mut().unwrap();
    let path_handle = world
        .resource_mut::<AssetServer>()
        .load_path::<ImageAsset>("pixel.png")
        .unwrap();
    let handle = load_asset_sync::<ImageAsset>(world, ID.parse().unwrap()).unwrap();
    let image = world.resource::<Assets<ImageAsset>>().get(handle).unwrap();
    assert_eq!(handle, path_handle);
    assert_eq!(image.color_space(), ImageColorSpace::Linear);
    assert_eq!(image.pixels(), pixels);
}

#[cfg(feature = "image-import-raster")]
#[test]
fn project_jpeg_and_webp_load_in_source_mode() {
    const JPG_ID: &str = "0193a100-1111-7000-8000-000000000002";
    const WEBP_ID: &str = "0193a100-1111-7000-8000-000000000003";
    // Minimal 1x1 lossless WebP (VP8L) encoding RGBA [12, 78, 134, 255] via RIFF header,
    // plus minimal valid 1x1 baseline JPEG.
    let project = tempfile::tempdir().unwrap();
    let assets = project.path().join("assets");
    fs::create_dir(&assets).unwrap();

    // Write valid 1x1 JPEG (standard JFIF baseline 1x1 solid pixel).
    let jpeg: &[u8] = &[
        0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46, 0x49, 0x46, 0x00, 0x01, 0x01, 0x00, 0x00,
        0x01, 0x00, 0x01, 0x00, 0x00, 0xFF, 0xDB, 0x00, 0x43, 0x00, 0x01, 0x01, 0x01, 0x01, 0x01,
        0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
        0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
        0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
        0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0xFF,
        0xC0, 0x00, 0x0B, 0x08, 0x00, 0x01, 0x00, 0x01, 0x01, 0x01, 0x11, 0x00, 0xFF, 0xC4, 0x00,
        0x14, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0xFF, 0xC4, 0x00, 0x14, 0x10, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xFF, 0xDA, 0x00, 0x08,
        0x01, 0x01, 0x00, 0x00, 0x3F, 0x00, 0x7F, 0xFF, 0xD9,
    ];
    // Minimal 1x1 lossless WebP (VP8L).
    let webp: &[u8] = &[
        0x52, 0x49, 0x46, 0x46, 0x1A, 0x00, 0x00, 0x00, 0x57, 0x45, 0x42, 0x50, 0x56, 0x50, 0x38,
        0x4C, 0x0D, 0x00, 0x00, 0x00, 0x2F, 0x00, 0x00, 0x00, 0x10, 0x07, 0x10, 0x11, 0x11, 0x88,
        0x88, 0xFE, 0x07, 0x00,
    ];
    fs::write(assets.join("photo.jpg"), jpeg).unwrap();
    fs::write(
        assets.join("photo.jpg.meta"),
        format!(r#"(id: "{JPG_ID}", importer: "nara.image", settings: (srgb: true))"#),
    )
    .unwrap();
    fs::write(assets.join("sprite.webp"), webp).unwrap();
    fs::write(
        assets.join("sprite.webp.meta"),
        format!(r#"(id: "{WEBP_ID}", importer: "nara.image", settings: (srgb: false))"#),
    )
    .unwrap();

    let mut app = App::new();
    app.add_plugins((AssetPlugin, ImagePlugin)).unwrap();
    app.set_asset_source(RuntimeAssetSource::from_project_dir(project.path(), "assets").unwrap())
        .unwrap();
    let world = app.world_mut().unwrap();
    let jpg_handle = load_asset_sync::<ImageAsset>(world, JPG_ID.parse().unwrap()).unwrap();
    let jpg_img = world
        .resource::<Assets<ImageAsset>>()
        .get(jpg_handle)
        .unwrap();
    assert_eq!(jpg_img.color_space(), ImageColorSpace::Srgb);
    assert_eq!(jpg_img.extent().width, 1);
    assert_eq!(jpg_img.extent().height, 1);

    let webp_handle = load_asset_sync::<ImageAsset>(world, WEBP_ID.parse().unwrap()).unwrap();
    let webp_img = world
        .resource::<Assets<ImageAsset>>()
        .get(webp_handle)
        .unwrap();
    assert_eq!(webp_img.color_space(), ImageColorSpace::Linear);
    assert_eq!(webp_img.extent().width, 1);
    assert_eq!(webp_img.extent().height, 1);
}

#[cfg(feature = "cooked-portable")]
#[test]
fn cooked_rgba16f_nimg_loads_through_runtime_image_loader() {
    use crate::NpakEntryKind;
    use crate::cooked::{NpakCompression, NpakInput, encode_npak};
    use crate::image::{ImageExtent, ImageFormat, f16_to_f32, f32_to_f16};

    let id: nara_asset_core::AssetId = "0193a100-1111-7000-8000-000000000004".parse().unwrap();
    let mut pixels = Vec::with_capacity(2 * 8);
    for px in [[12.0_f32, 3.0, 0.25, 1.0], [0.2, 0.4, 0.8, 1.0]] {
        for lane in px {
            pixels.extend_from_slice(&f32_to_f16(lane).to_le_bytes());
        }
    }
    let hdr = ImageAsset::new(
        ImageExtent::new(2, 1),
        ImageFormat::Rgba16Float,
        ImageColorSpace::Linear,
        pixels,
    )
    .unwrap();
    let cooked = hdr.encode_cooked().unwrap();
    let npak = encode_npak(&[NpakInput::new(
        id,
        NpakEntryKind::Image,
        &cooked,
        NpakCompression::None,
    )])
    .unwrap();

    let mut app = App::new();
    app.add_plugins((AssetPlugin, ImagePlugin)).unwrap();
    app.set_asset_source(RuntimeAssetSource::from_npak_bytes(npak).unwrap())
        .unwrap();
    let world = app.world_mut().unwrap();
    let handle = load_asset_sync::<ImageAsset>(world, id).unwrap();
    let loaded = world.resource::<Assets<ImageAsset>>().get(handle).unwrap();
    assert_eq!(loaded.format(), ImageFormat::Rgba16Float);
    assert_eq!(loaded.color_space(), ImageColorSpace::Linear);
    assert_eq!(loaded, &hdr);
    let r = f16_to_f32(u16::from_le_bytes([loaded.pixels()[0], loaded.pixels()[1]]));
    assert!((r - 12.0).abs() < 1e-3);
}

#[cfg(feature = "hdr-import")]
#[test]
fn project_hdr_and_exr_load_in_source_mode() {
    use crate::image::{ImageFormat, encode_rgb32f_hdr, encode_rgba32f_exr, f16_to_f32};

    const HDR_ID: &str = "0193a100-1111-7000-8000-000000000005";
    const EXR_ID: &str = "0193a100-1111-7000-8000-000000000006";

    let project = tempfile::tempdir().unwrap();
    let assets = project.path().join("assets");
    fs::create_dir(&assets).unwrap();

    let hdr = encode_rgb32f_hdr(4, 2, &[[10.0, 4.0, 0.5]; 8]).unwrap();
    let exr = encode_rgba32f_exr(2, 2, &[[14.0, 2.5, 0.25, 0.75]; 4]).unwrap();

    fs::write(assets.join("sky.hdr"), &hdr).unwrap();
    fs::write(
        assets.join("sky.hdr.meta"),
        format!(
            r#"AssetMeta(id: "{HDR_ID}", importer: "nara.hdr-image", settings: (mipmaps: true, panorama: true))"#
        ),
    )
    .unwrap();
    fs::write(assets.join("studio.exr"), &exr).unwrap();
    fs::write(
        assets.join("studio.exr.meta"),
        format!(r#"AssetMeta(id: "{EXR_ID}", importer: "nara.hdr-image", settings: ())"#),
    )
    .unwrap();

    let mut app = App::new();
    app.add_plugins((AssetPlugin, ImagePlugin)).unwrap();
    app.set_asset_source(RuntimeAssetSource::from_project_dir(project.path(), "assets").unwrap())
        .unwrap();
    let world = app.world_mut().unwrap();

    let hdr_path_handle = world
        .resource_mut::<AssetServer>()
        .load_path::<ImageAsset>("sky.hdr")
        .unwrap();
    let hdr_handle = load_asset_sync::<ImageAsset>(world, HDR_ID.parse().unwrap()).unwrap();
    assert_eq!(hdr_handle, hdr_path_handle);
    let hdr_img = world
        .resource::<Assets<ImageAsset>>()
        .get(hdr_handle)
        .unwrap();
    assert_eq!(hdr_img.format(), ImageFormat::Rgba16Float);
    assert_eq!(hdr_img.color_space(), ImageColorSpace::Linear);
    assert_eq!(hdr_img.mip_level_count(), 3);
    let hdr_r = f16_to_f32(u16::from_le_bytes([
        hdr_img.pixels()[0],
        hdr_img.pixels()[1],
    ]));
    assert!((hdr_r - 10.0).abs() < 0.25, "hdr_r={hdr_r}");

    let exr_path_handle = world
        .resource_mut::<AssetServer>()
        .load_path::<ImageAsset>("studio.exr")
        .unwrap();
    let exr_handle = load_asset_sync::<ImageAsset>(world, EXR_ID.parse().unwrap()).unwrap();
    assert_eq!(exr_handle, exr_path_handle);
    let exr_img = world
        .resource::<Assets<ImageAsset>>()
        .get(exr_handle)
        .unwrap();
    assert_eq!(exr_img.format(), ImageFormat::Rgba16Float);
    assert_eq!(exr_img.color_space(), ImageColorSpace::Linear);
    assert_eq!(exr_img.mip_level_count(), 1);
    let exr_r = f16_to_f32(u16::from_le_bytes([
        exr_img.pixels()[0],
        exr_img.pixels()[1],
    ]));
    let exr_a = f16_to_f32(u16::from_le_bytes([
        exr_img.pixels()[6],
        exr_img.pixels()[7],
    ]));
    assert!((exr_r - 14.0).abs() < 0.05, "exr_r={exr_r}");
    assert!((exr_a - 0.75).abs() < 0.01, "exr_a={exr_a}");
}

#[cfg(feature = "cooked-portable")]
#[test]
fn tail_first_image_loader_performs_zero_whole_entry_reads_and_separates_identical_tails() {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    use crate::cooked::{NpakArchive, NpakCompression, NpakInput, encode_npak};
    use crate::image::{
        CookedImageLayout, ImageExtent, ImageFormat, NIMG_MAX_PREFIX_BYTES, NimgCompression,
        NimgEncodeOptions,
    };
    use crate::{
        AssetId, AssetLoadError, AssetProductRef, NpakEntryKind, RuntimeAssetBackend,
        RuntimeAssetMode, RuntimeAssetPayload,
    };

    struct CountingArchiveBackend {
        archive: Arc<NpakArchive>,
        whole_reads: Arc<AtomicUsize>,
        range_reads: Arc<Mutex<Vec<(AssetProductRef, u64, usize)>>>,
    }

    impl RuntimeAssetBackend for CountingArchiveBackend {
        fn mode(&self) -> RuntimeAssetMode {
            RuntimeAssetMode::Cooked
        }

        fn has_product_kind_index(&self) -> bool {
            true
        }

        fn kind(&self, id: AssetId) -> Result<Option<NpakEntryKind>, AssetLoadError> {
            self.product_kind(AssetProductRef::primary(id))
        }

        fn product_kind(
            &self,
            reference: AssetProductRef,
        ) -> Result<Option<NpakEntryKind>, AssetLoadError> {
            Ok(self.archive.entry_product(reference).map(|e| e.kind))
        }

        fn read_asset(
            &self,
            id: AssetId,
            expected: Option<NpakEntryKind>,
        ) -> Result<Vec<u8>, AssetLoadError> {
            self.read_product(AssetProductRef::primary(id), expected)
                .map(|p| p.bytes)
        }

        fn read_product(
            &self,
            reference: AssetProductRef,
            expected: Option<NpakEntryKind>,
        ) -> Result<RuntimeAssetPayload, AssetLoadError> {
            self.whole_reads.fetch_add(1, Ordering::AcqRel);
            let bytes = match expected {
                Some(kind) => self.archive.read_product_kind(reference, kind),
                None => self.archive.read_product(reference),
            }
            .map_err(|error| match error {
                crate::cooked::NpakError::NotFound(reference) => {
                    AssetLoadError::NotFound { reference }
                }
                error => error.into(),
            })?;
            Ok(RuntimeAssetPayload::new(bytes, RuntimeAssetMode::Cooked))
        }

        fn read_product_range(
            &self,
            product: AssetProductRef,
            offset: u64,
            len: usize,
        ) -> std::io::Result<Option<Vec<u8>>> {
            self.range_reads
                .lock()
                .unwrap()
                .push((product, offset, len));
            self.archive.read_product_range(product, offset, len)
        }

        fn open_product_slice(
            &self,
            product: AssetProductRef,
        ) -> std::io::Result<Option<Arc<dyn nara_core::ReopenableBytes>>> {
            self.archive.open_product_slice(product)
        }

        fn product_uncompressed_len(
            &self,
            product: AssetProductRef,
        ) -> std::io::Result<Option<u64>> {
            match self.archive.product_byte_len(product) {
                Some((len, NpakCompression::None)) => Ok(Some(len)),
                Some(_) => Ok(None),
                None => Err(std::io::ErrorKind::NotFound.into()),
            }
        }
    }

    let make_512 = |mip0_seed: u8| {
        let extent = ImageExtent::new(512, 512);
        let count = extent.mip_level_count();
        assert_eq!(count, 10);
        let mut pixels = Vec::new();
        for level in 0..count {
            let ext = extent.mip_extent(level).unwrap();
            let len = (ext.width * ext.height * 4) as usize;
            if level < 3 {
                pixels.extend(
                    (0..len).map(|i| mip0_seed.wrapping_add(((i / 128) as u8).wrapping_mul(3))),
                );
            } else {
                // Identical <= 64x64 tail across both textures!
                pixels.extend(std::iter::repeat_n(0x42u8.wrapping_add(level as u8), len));
            }
        }
        ImageAsset::with_mips(
            extent,
            ImageFormat::Rgba8,
            ImageColorSpace::Srgb,
            count,
            pixels,
        )
        .unwrap()
    };

    let tex_a = make_512(0x10);
    let tex_b = make_512(0xC0);
    let tex_small = ImageAsset::new(
        ImageExtent::new(32, 32),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        vec![0x77; 32 * 32 * 4],
    )
    .unwrap();

    let cooked_a = tex_a
        .encode_cooked_with(NimgEncodeOptions {
            compression: NimgCompression::Lz4,
            ..Default::default()
        })
        .unwrap();
    let cooked_b = tex_b
        .encode_cooked_with(NimgEncodeOptions {
            compression: NimgCompression::Lz4,
            ..Default::default()
        })
        .unwrap();
    let cooked_small = tex_small.encode_cooked().unwrap();
    let cooked_lz4_raw = tex_a
        .encode_cooked_with(NimgEncodeOptions {
            compression: NimgCompression::Raw,
            ..Default::default()
        })
        .unwrap();

    let id_a: AssetId = "0193a100-2222-7000-8000-000000000001".parse().unwrap();
    let id_b: AssetId = "0193a100-2222-7000-8000-000000000002".parse().unwrap();
    let id_lz4: AssetId = "0193a100-2222-7000-8000-000000000003".parse().unwrap();
    let id_small: AssetId = "0193a100-2222-7000-8000-000000000004".parse().unwrap();

    let npak = encode_npak(&[
        NpakInput::new(id_a, NpakEntryKind::Image, &cooked_a, NpakCompression::None),
        NpakInput::new(id_b, NpakEntryKind::Image, &cooked_b, NpakCompression::None),
        NpakInput::new(
            id_lz4,
            NpakEntryKind::Image,
            &cooked_lz4_raw,
            NpakCompression::Lz4,
        ),
        NpakInput::new(
            id_small,
            NpakEntryKind::Image,
            &cooked_small,
            NpakCompression::None,
        ),
    ])
    .unwrap();
    let archive = Arc::new(NpakArchive::from_bytes(npak).unwrap());
    let whole_reads = Arc::new(AtomicUsize::new(0));
    let range_reads = Arc::new(Mutex::new(Vec::new()));

    let mut app = App::new();
    app.add_plugins((AssetPlugin, ImagePlugin)).unwrap();
    app.set_asset_source(RuntimeAssetSource::new(CountingArchiveBackend {
        archive: Arc::clone(&archive),
        whole_reads: Arc::clone(&whole_reads),
        range_reads: Arc::clone(&range_reads),
    }))
    .unwrap();
    let world = app.world_mut().unwrap();

    let handle_a = load_asset_sync::<ImageAsset>(world, id_a).unwrap();
    let handle_b = load_asset_sync::<ImageAsset>(world, id_b).unwrap();

    // Proof 1: ZERO whole-entry reads occurred for either 512x512 multi-mip texture!
    assert_eq!(whole_reads.load(Ordering::Acquire), 0);

    let layout_a = CookedImageLayout::inspect_prefix(
        &cooked_a[..NIMG_MAX_PREFIX_BYTES.min(cooked_a.len())],
        cooked_a.len() as u64,
    )
    .unwrap();
    let mip0_range = layout_a.mip_file_range(0).unwrap();
    let tail_start = layout_a.mip_file_range(3).unwrap().start;
    let recorded_a: Vec<_> = range_reads
        .lock()
        .unwrap()
        .iter()
        .copied()
        .filter(|(r, _, _)| *r == AssetProductRef::primary(id_a))
        .collect();
    assert_eq!(recorded_a.len(), 2, "expected only prefix + tail reads");
    assert_eq!(recorded_a[0].1, 0);
    assert!(recorded_a[0].2 <= NIMG_MAX_PREFIX_BYTES);
    assert_eq!(recorded_a[1].1, tail_start);
    assert_eq!(
        recorded_a[1].1 + recorded_a[1].2 as u64,
        cooked_a.len() as u64
    );
    // First read is only the <= 280 B prefix; second read is strictly the tail (after mip 0..2).
    assert!(recorded_a[1].1 >= mip0_range.end);
    let total_initial_bytes: usize = recorded_a.iter().map(|&(_, _, len)| len).sum();
    assert!(
        total_initial_bytes < cooked_a.len(),
        "initial load should read strictly less than the full entry"
    );

    let loaded_a = world
        .resource::<Assets<ImageAsset>>()
        .get(handle_a)
        .unwrap()
        .clone();
    let loaded_b = world
        .resource::<Assets<ImageAsset>>()
        .get(handle_b)
        .unwrap()
        .clone();

    assert_eq!(loaded_a.extent(), ImageExtent::new(512, 512));
    assert!(loaded_a.is_streamable());
    assert_eq!(loaded_a.tail_base_mip(), 3);
    assert!(loaded_b.is_streamable());
    // Proof 2: identical 64x64 tails produce DIFFERENT content hashes!
    assert_eq!(loaded_a.pixels(), loaded_b.pixels());
    assert_ne!(loaded_a.content_hash(), loaded_b.content_hash());

    // Proof 3: decode_mip(0) fetches ONLY mip 0's exact range and matches from_cooked bit-for-bit!
    range_reads.lock().unwrap().clear();
    let decoded_mip0 = loaded_a.decode_mip(0).unwrap();
    assert_eq!(whole_reads.load(Ordering::Acquire), 0);
    let mip0_reads = range_reads.lock().unwrap().clone();
    assert_eq!(
        mip0_reads,
        vec![(
            AssetProductRef::primary(id_a),
            mip0_range.start,
            (mip0_range.end - mip0_range.start) as usize,
        )]
    );
    let reference_a = ImageAsset::from_cooked(&cooked_a).unwrap();
    assert_eq!(decoded_mip0, reference_a.decode_mip(0).unwrap());
    assert_eq!(loaded_a.materialize_full().unwrap(), reference_a);

    // Proof 4: outer-compressed entry cleanly falls back to whole-entry decode.
    let handle_lz4 = load_asset_sync::<ImageAsset>(world, id_lz4).unwrap();
    assert_eq!(whole_reads.load(Ordering::Acquire), 1);
    let loaded_lz4 = world
        .resource::<Assets<ImageAsset>>()
        .get(handle_lz4)
        .unwrap();
    assert!(!loaded_lz4.is_streamable());
    assert_eq!(loaded_lz4, &tex_a);

    // Proof 5: single-mip / small <= 64x64 texture stays non-streamable.
    let handle_small = load_asset_sync::<ImageAsset>(world, id_small).unwrap();
    let loaded_small = world
        .resource::<Assets<ImageAsset>>()
        .get(handle_small)
        .unwrap();
    assert!(!loaded_small.is_streamable());
    assert_eq!(loaded_small, &tex_small);
}

#[cfg(feature = "cooked-portable")]
#[test]
fn overlay_preserves_tombstones_compressed_priority_and_snapshot_isolation() {
    use crate::cooked::{
        NpakCompression, NpakInput, PatchMode, PatchPolicy, TombstoneSet, encode_npak,
    };
    use crate::image::{ImageExtent, ImageFormat, NimgCompression, NimgEncodeOptions};
    use crate::{
        AssetId, AssetLoadError, AssetProductRef, NpakEntryKind, OverlayAssetBackend,
        set_runtime_asset_source,
    };

    let make_256 = |fill: u8| {
        let extent = ImageExtent::new(256, 256);
        let count = extent.mip_level_count();
        let mut pixels = Vec::new();
        for level in 0..count {
            let ext = extent.mip_extent(level).unwrap();
            pixels.extend(std::iter::repeat_n(
                fill,
                (ext.width * ext.height * 4) as usize,
            ));
        }
        ImageAsset::with_mips(
            extent,
            ImageFormat::Rgba8,
            ImageColorSpace::Srgb,
            count,
            pixels,
        )
        .unwrap()
    };

    let id_live: AssetId = "0193a100-3333-7000-8000-000000000001".parse().unwrap();
    let id_deleted: AssetId = "0193a100-3333-7000-8000-000000000002".parse().unwrap();
    let tex_v1 = make_256(0x22);
    let tex_v2 = make_256(0x99);
    let cooked_v1 = tex_v1
        .encode_cooked_with(NimgEncodeOptions {
            compression: NimgCompression::Raw,
            ..Default::default()
        })
        .unwrap();
    let cooked_v2 = tex_v2
        .encode_cooked_with(NimgEncodeOptions {
            compression: NimgCompression::Raw,
            ..Default::default()
        })
        .unwrap();

    let base_npak = encode_npak(&[
        NpakInput::new(
            id_live,
            NpakEntryKind::Image,
            &cooked_v1,
            NpakCompression::None,
        ),
        NpakInput::new(
            id_deleted,
            NpakEntryKind::Image,
            &cooked_v1,
            NpakCompression::None,
        ),
    ])
    .unwrap();
    let patch_npak = encode_npak(&[NpakInput::new(
        id_live,
        NpakEntryKind::Image,
        &cooked_v2,
        NpakCompression::Lz4,
    )])
    .unwrap();

    let base_source = RuntimeAssetSource::from_npak_bytes(base_npak).unwrap();
    let patch_source = RuntimeAssetSource::from_npak_bytes(patch_npak).unwrap();

    // First load v1 streamably from base_source, then remount a v2 source and prove v1's
    // pinned ProductSnapshot NEVER mixes mip 0 from v2 into v1!
    let mut app = App::new();
    app.add_plugins((AssetPlugin, ImagePlugin)).unwrap();
    app.set_asset_source(base_source.clone()).unwrap();
    let world = app.world_mut().unwrap();
    let handle_v1 = load_asset_sync::<ImageAsset>(world, id_live).unwrap();
    let stream_v1 = world
        .resource::<Assets<ImageAsset>>()
        .get(handle_v1)
        .unwrap()
        .clone();
    assert!(stream_v1.is_streamable());

    let mut overlay = OverlayAssetBackend::new(base_source, [7u8; 32]);
    let mut tombstones = TombstoneSet::default();
    tombstones.insert(AssetProductRef::primary(id_deleted));
    overlay.mount_layer(
        patch_source,
        PatchPolicy {
            priority: 10,
            mode: PatchMode::Overlay,
        },
        tombstones,
    );
    let overlay_source = RuntimeAssetSource::new(overlay);

    // Tombstoned product must report NotFound on snapshot + load.
    assert!(matches!(
        overlay_source.resolve_product_snapshot(
            AssetProductRef::primary(id_deleted),
            Some(NpakEntryKind::Image)
        ),
        Err(AssetLoadError::NotFound { .. })
    ));
    // Higher-priority compressed patch must NOT fall through to base's uncompressed entry!
    assert!(
        overlay_source
            .resolve_product_snapshot(
                AssetProductRef::primary(id_live),
                Some(NpakEntryKind::Image)
            )
            .unwrap()
            .is_none()
    );

    set_runtime_asset_source(world, overlay_source).unwrap();
    // Pinned v1 snapshot still decodes v1 mip 0 (0x22), never v2 (0x99)!
    assert_eq!(stream_v1.decode_mip(0).unwrap()[0], 0x22);
    // Loading fresh from the overlay gets compressed patch v2 (0x99).
    let reloaded =
        crate::reload_asset_product_sync::<ImageAsset>(world, AssetProductRef::primary(id_live))
            .unwrap();
    let loaded_v2 = world
        .resource::<Assets<ImageAsset>>()
        .get(reloaded)
        .unwrap();
    assert_eq!(loaded_v2.pixels()[0], 0x99);
}
