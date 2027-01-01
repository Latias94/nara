use nara_asset::{
    RuntimeAssetSource,
    cooked::NpakArchive,
    image::{ImageAssetLoader, ImageColorSpace, ImageExtent, ImageFormat, encode_rgba8_png},
    prepare_asset,
};
use nara_cook::{delivery::cook_project, process::ProjectTrust};
use nara_core::AssetId;
use std::fs;

#[test]
fn png_sidecars_cook_mobile_mips_and_load_from_npak() {
    use ImageFormat::*;
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let assets = root.join("assets");
    fs::create_dir(&assets).unwrap();
    let extent = ImageExtent {
        width: 7,
        height: 5,
    };
    let pixels: Vec<_> = (0..35)
        .flat_map(|i| {
            if i % 7 < 4 {
                [220, 20, 10, 64]
            } else {
                [10, 30, 210, 192]
            }
        })
        .collect();
    let png = encode_rgba8_png(extent.width, extent.height, &pixels).unwrap();
    let mut manifest =
        String::from("[project]\nname='Mobile'\nversion='0.1.0'\n[delivery]\nassets=[\n");
    let mut cases = Vec::new();
    for (codec, linear, gamma) in [
        ("Etc2Rgb8", Etc2Rgb8Unorm, Etc2Rgb8UnormSrgb),
        ("Etc2Rgba8", Etc2Rgba8Unorm, Etc2Rgba8UnormSrgb),
        ("Astc4x4", Astc4x4Unorm, Astc4x4UnormSrgb),
    ] {
        for (srgb, format, color) in [
            (false, linear, ImageColorSpace::Linear),
            (true, gamma, ImageColorSpace::Srgb),
        ] {
            for mipmaps in [false, true] {
                let id = format!("0193a100-1111-7000-8000-{:012x}", cases.len());
                manifest.push_str(&format!("'{id}',\n"));
                fs::write(assets.join(format!("{id}.png")), &png).unwrap();
                fs::write(assets.join(format!("{id}.png.meta")), format!(
                    r#"AssetMeta(id: "{id}", importer: "nara.image", settings: (compression: {codec}, srgb: {srgb}, mipmaps: {mipmaps}))"#
                )).unwrap();
                cases.push((id.parse::<AssetId>().unwrap(), format, color, mipmaps));
            }
        }
    }
    manifest.push_str("]\n");
    fs::write(root.join("nara.toml"), manifest).unwrap();
    let cooked = cook_project(root, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
    assert_eq!(cooked.assets, cases.len());
    assert!(cooked.required_textures.astc && cooked.required_textures.etc2);
    assert!(!cooked.required_textures.bc);
    let source =
        RuntimeAssetSource::from_npak_archive(NpakArchive::open(&cooked.archive).unwrap().into());
    for (id, format, color, mipmaps) in cases {
        let loaded = prepare_asset(&source, id, &ImageAssetLoader).unwrap();
        let image = loaded.value();
        assert_eq!(
            (image.extent(), image.format(), image.color_space()),
            (extent, format, color)
        );
        assert_eq!(
            image.mip_level_count(),
            if mipmaps { extent.mip_level_count() } else { 1 }
        );
        let decoded = image.clone().decode_base_rgba8().unwrap();
        assert_eq!(decoded.extent(), extent);
        assert_eq!(decoded.pixels().len(), pixels.len());
        let rgba = decoded.pixels();
        assert!(rgba[0] > 180 && rgba[6 * 4 + 2] > 180);
        if matches!(format, Etc2Rgb8Unorm | Etc2Rgb8UnormSrgb) {
            assert_eq!(rgba[3], 255);
        } else {
            assert!(rgba[3] < 100 && rgba[6 * 4 + 3] > 150);
        }
    }
}

const SOURCE: &str = "0193a100-1111-7000-8000-000000000026";
fn project_with_asset(
    file: &str,
    importer: &str,
    settings: &str,
    bytes: &[u8],
) -> tempfile::TempDir {
    let project = tempfile::tempdir().unwrap();
    let assets = project.path().join("assets");
    fs::create_dir(&assets).unwrap();
    fs::write(assets.join(file), bytes).unwrap();
    fs::write(
        assets.join(format!("{file}.meta")),
        format!(r#"AssetMeta(id:"{SOURCE}",importer:"{importer}",settings:{settings})"#),
    )
    .unwrap();
    let mut manifest = format!(
        "[project]\nname='Targets'\nversion='0.1.0'\n[delivery]\nassets=['{SOURCE}']\ndefault_preset='desktop'\n"
    );
    for (name, profile) in [
        ("desktop", "bc"),
        ("mobile_astc", "astc"),
        ("mobile_etc2", "etc2"),
        ("plain", "rgba8"),
    ] {
        manifest.push_str(&format!(
            "[delivery.presets.{name}]\ntarget='host'\ntexture_profile='{profile}'\n"
        ));
    }
    fs::write(project.path().join("nara.toml"), manifest).unwrap();
    project
}

fn targeted(project: &std::path::Path, preset: &str) -> nara_cook::delivery::DeliveryReport {
    use nara_cook::delivery::{CookOptions, cook_project_with_options, default_importers};
    cook_project_with_options(
        project,
        ProjectTrust::Untrusted,
        CookOptions {
            preset: Some(preset.into()),
            ..Default::default()
        },
        default_importers().unwrap(),
        || false,
        |_| {},
    )
    .unwrap()
}

#[test]
fn cook_targets_isolate_cache_and_validate_receipt_and_actual_device_requirements() {
    use nara_asset::image::{ImageAsset, NimgPayloadCodec, TextureCapabilities};
    use nara_cook::delivery::{DeliveryError, verify_bake_archive};
    let png = encode_rgba8_png(8, 8, &[80, 120, 60, 255].repeat(64)).unwrap();
    let project = project_with_asset(
        "sample.png",
        "nara.image",
        "(compression:Auto,mipmaps:true,container_compression:Zstd)",
        &png,
    );
    let root = project.path();
    let verify = || verify_bake_archive(root, &root.join("assets"));
    let none = TextureCapabilities::default();
    let mut first = None;
    for (preset, format, required, hits) in [
        (
            "desktop",
            ImageFormat::Bc7,
            TextureCapabilities { bc: true, ..none },
            0,
        ),
        (
            "mobile_astc",
            ImageFormat::Astc4x4UnormSrgb,
            TextureCapabilities { astc: true, ..none },
            0,
        ),
        (
            "mobile_etc2",
            ImageFormat::Etc2Rgba8UnormSrgb,
            TextureCapabilities { etc2: true, ..none },
            0,
        ),
        (
            "desktop",
            ImageFormat::Bc7,
            TextureCapabilities { bc: true, ..none },
            1,
        ),
    ] {
        let report = targeted(root, preset);
        assert_eq!(report.texture_package().required, required);
        verify_segments(&report);
        assert_eq!((report.cache_hits, report.cache_misses), (hits, 1 - hits));
        let bytes = verify()
            .unwrap()
            .read_kind(SOURCE.parse().unwrap(), nara_asset::NpakEntryKind::Image)
            .unwrap();
        assert_eq!(ImageAsset::from_cooked(&bytes).unwrap().format(), format);
        assert_eq!(
            ImageAsset::inspect_cooked(&bytes).unwrap().payload_codec(),
            NimgPayloadCodec::Zstd
        );
        if hits == 1 {
            assert_eq!(first.as_ref(), Some(&bytes));
        }
        first.get_or_insert(bytes);
    }
    let receipt = nara_scene::cooked::boot::project_cooked_archive(root)
        .with_file_name("game.npak.receipt.json");
    let original = fs::read(&receipt).unwrap();
    let mut json: serde_json::Value = serde_json::from_slice(&original).unwrap();
    assert_eq!(json["cook"]["texture_profile"], "bc");
    json["cook"]["inputs"]["imports"][SOURCE]["target"] = serde_json::json!("wrong");
    fs::write(&receipt, json.to_string()).unwrap();
    assert!(
        matches!(verify(),Err(DeliveryError::RecookRequired(e)) if e.to_string().contains("import target changed"))
    );
    fs::write(&receipt, original).unwrap();
    let manifest = root.join("nara.toml");
    fs::write(
        &manifest,
        fs::read_to_string(&manifest)
            .unwrap()
            .replace("default_preset='desktop'", "default_preset='mobile_astc'"),
    )
    .unwrap();
    assert!(
        matches!(verify(),Err(DeliveryError::RecookRequired(e)) if e.to_string().contains("preset"))
    );
    fs::write(
        root.join("assets/sample.png"),
        encode_rgba8_png(7, 9, &[100; 7 * 9 * 4]).unwrap(),
    )
    .unwrap();
    let report = cook_project(root, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
    assert_eq!(
        report.export_profile.as_ref().unwrap().preset.as_deref(),
        Some("mobile_astc")
    );
    assert_eq!(report.texture_package().required, none);
    let bytes = verify()
        .unwrap()
        .read_kind(SOURCE.parse().unwrap(), nara_asset::NpakEntryKind::Image)
        .unwrap();
    assert_eq!(
        ImageAsset::from_cooked(&bytes).unwrap().format(),
        ImageFormat::Rgba8
    );
}

#[test]
fn external_rgba_reencoding_keeps_nimg_storage_policy_and_flags() {
    use nara_asset::{
        ImportedBundle, NpakEntryKind,
        image::{ImageAsset, ImageFlags, NimgCompression, NimgEncodeOptions, NimgPayloadCodec},
    };
    use nara_cook::delivery::{cook_project_with_importers, default_importers};
    for (compression, codec) in [
        (NimgCompression::Raw, NimgPayloadCodec::Raw),
        (NimgCompression::Lz4, NimgPayloadCodec::Lz4),
        (NimgCompression::Zstd, NimgPayloadCodec::Zstd),
    ] {
        let image = ImageAsset::new(
            ImageExtent::new(4, 4),
            ImageFormat::Rgba8,
            ImageColorSpace::Srgb,
            vec![77; 64],
        )
        .unwrap();
        let bytes = image
            .encode_cooked_with(NimgEncodeOptions {
                compression,
                flags: ImageFlags::PREMULTIPLIED_ALPHA,
            })
            .unwrap();
        let project = project_with_asset("sample.vendor", "vendor.image", "()", &bytes);
        let mut registry = default_importers().unwrap();
        registry
            .register_limited_adapter("vendor.image", "1", 4096, |bytes, ctx| {
                Ok(ImportedBundle::primary_only(
                    ctx.source_id(),
                    NpakEntryKind::Image,
                    bytes.to_vec(),
                    vec![],
                ))
            })
            .unwrap();
        let report = cook_project_with_importers(
            project.path(),
            ProjectTrust::Untrusted,
            registry,
            || false,
            |_| {},
        )
        .unwrap();
        let bytes = NpakArchive::open(report.archive)
            .unwrap()
            .read_kind(SOURCE.parse().unwrap(), NpakEntryKind::Image)
            .unwrap();
        assert_eq!(
            ImageAsset::inspect_cooked(&bytes).unwrap().payload_codec(),
            codec
        );
        let cooked = ImageAsset::from_cooked(&bytes).unwrap();
        assert_eq!(cooked.flags(), ImageFlags::PREMULTIPLIED_ALPHA);
        assert_eq!(cooked.format(), ImageFormat::Bc7);
    }
}

#[cfg(feature = "baozi-importer")]
#[test]
fn embedded_glb_images_keep_identity_and_exact_coverage_in_the_final_archive() {
    use nara_asset::{
        AlphaMode, NpakEntryKind,
        image::ImageAsset,
        model::{
            GlbExportMaterial, GlbExportTexture, Indices, MeshAsset, MeshAttributes, MeshTopology,
            SubMeshRange, export_mesh_to_glb,
        },
    };
    use nara_core::{Vec2, Vec3};
    let mesh = MeshAsset::from_streams(
        vec![Vec3::ZERO, Vec3::X, Vec3::Y],
        Indices::U16(vec![0, 1, 2]),
        MeshAttributes {
            normals: Some(vec![Vec3::Z; 3]),
            tex_coords_0: Some(vec![Vec2::ZERO, Vec2::X, Vec2::Y]),
            ..Default::default()
        },
        MeshTopology::TriangleList,
        vec![SubMeshRange {
            first_index: 0,
            index_count: 3,
        }],
    )
    .unwrap();
    let pixels = [20, 64, 127, 127, 20, 64, 127, 128].repeat(8);
    for mask in [true, false] {
        let glb = export_mesh_to_glb(
            &mesh,
            &GlbExportMaterial {
                name: "Leaves",
                alpha_mode: if mask {
                    AlphaMode::Mask { cutoff: 0.5 }
                } else {
                    AlphaMode::Opaque
                },
                base_color_texture: Some(GlbExportTexture::Rgba8 {
                    width: 4,
                    height: 4,
                    pixels: &pixels,
                }),
                ..Default::default()
            },
        )
        .unwrap();
        let project = project_with_asset("model.glb", "nara.baozi", "()", &glb);
        if mask {
            verify_mask_override(&glb);
        }
        let mut identity = None;
        let mut coverage = None;
        for (preset, expected) in [
            ("desktop", ImageFormat::Bc7),
            ("mobile_astc", ImageFormat::Astc4x4UnormSrgb),
            ("mobile_etc2", ImageFormat::Etc2Rgba8UnormSrgb),
            ("plain", ImageFormat::Rgba8),
        ] {
            let report = targeted(project.path(), preset);
            verify_segments(&report);
            let archive = NpakArchive::open(&report.archive).unwrap();
            let entry = archive
                .entries()
                .iter()
                .find(|e| e.kind == NpakEntryKind::Image)
                .unwrap()
                .reference();
            assert_eq!(*identity.get_or_insert(entry), entry);
            let bytes = archive.read_product(entry).unwrap();
            let image = ImageAsset::from_cooked(&bytes).unwrap();
            if mask {
                assert_eq!(image.format(), ImageFormat::Rgba8);
                assert_eq!(image.mips().next().unwrap().bytes, pixels);
                assert_eq!(report.required_textures, Default::default());
                assert_eq!(coverage.get_or_insert(bytes.clone()), &bytes);
            } else {
                assert_eq!(image.format(), expected);
            }
        }
    }
}

#[test]
fn overwritten_archive_cannot_mount_under_a_saved_bc_descriptor() {
    use nara_scene::cooked::boot::{PackageOpenError, open_compatible_scene_archive};
    let project = project_with_asset(
        "sample.png",
        "nara.image",
        "()",
        &encode_rgba8_png(4, 4, &[70; 64]).unwrap(),
    );
    let old = targeted(project.path(), "desktop");
    let saved = old.texture_package();
    let new = targeted(project.path(), "mobile_astc");
    assert_eq!(saved.source, new.archive);
    assert_ne!(saved.archive_digest, new.archive_digest);
    assert!(matches!(
        open_compatible_scene_archive(std::slice::from_ref(&saved), saved.required),
        Err(PackageOpenError::Archive { index: 0, .. })
    ));
    assert_eq!(
        open_compatible_scene_archive(&[new.texture_package()], new.required_textures)
            .unwrap()
            .0,
        0
    );
}

#[cfg(feature = "schema-3d")]
#[test]
fn document_consumers_override_cached_lossy_profiles_before_encoding() {
    use nara_asset::{AssetProductRef, NpakEntryKind, image::ImageAsset};
    use nara_render_data::{ColorGradingLut, ColorGradingSettings};
    use nara_render_data_3d::{CloudWeatherMap3d, LightCookie3d, Terrain3dSource};
    use nara_scene::authoring::{SceneDocument, SceneEntity};
    let png = encode_rgba8_png(16, 4, &[128, 128, 255, 127].repeat(64)).unwrap();
    let project = project_with_asset(
        "sample.png",
        "nara.image",
        "(compression:Bc7,srgb:false)",
        &png,
    );
    let root = project.path();
    let assets = root.join("assets");
    let manifest = root.join("nara.toml");
    let base = fs::read_to_string(&manifest).unwrap();
    let presets = ["desktop", "mobile_astc", "mobile_etc2"];
    for preset in presets {
        assert_ne!(targeted(root, preset).required_textures, Default::default());
    }
    let image = AssetProductRef::primary(SOURCE.parse().unwrap());
    let id = "0193a100-1111-7000-8000-000000000099";
    fs::write(
        &manifest,
        base.replace("[delivery]", &format!("[delivery]\nscenes=['{id}']")),
    )
    .unwrap();
    fs::write(
        assets.join("entry.scene.ron.meta"),
        format!(r#"AssetMeta(id:"{id}",importer:"nara.scene",settings:())"#),
    )
    .unwrap();
    let schemas = nara_cook::schema::scene_schemas(&Default::default()).unwrap();
    for role in ["grading", "cookie", "terrain", "weather"] {
        let mut scene = SceneDocument::new(id.parse().unwrap());
        let mut row = SceneEntity::new(id.parse().unwrap(), role);
        match role {
            "grading" => row
                .set(&ColorGradingSettings {
                    secondary_lut: Some(ColorGradingLut::try_from_image(4, image).unwrap()),
                    ..Default::default()
                })
                .unwrap(),
            "cookie" => row
                .set(&LightCookie3d {
                    texture: Some(image.into()),
                    ..Default::default()
                })
                .unwrap(),
            "weather" => row
                .set(&CloudWeatherMap3d {
                    image: Some(image.into()),
                    ..Default::default()
                })
                .unwrap(),
            _ => {
                let mut terrain = Terrain3dSource::default();
                terrain.settings.layers[0].albedo_texture = Some(image.into());
                row.set(&terrain).unwrap()
            }
        }
        scene.entities.push(row);
        scene
            .write_with(assets.join("entry.scene.ron"), &schemas)
            .unwrap();
        for preset in presets {
            let report = targeted(root, preset);
            let bytes = NpakArchive::open(report.archive)
                .unwrap()
                .read_product_kind(image, NpakEntryKind::Image)
                .unwrap();
            let result = ImageAsset::from_cooked(&bytes).unwrap();
            assert_eq!(result.format(), ImageFormat::Rgba8, "{role} {preset}");
            assert_eq!(result.pixels(), [128, 128, 255, 127].repeat(64));
            assert_eq!(report.required_textures, Default::default());
        }
    }
}

fn verify_segments(report: &nara_cook::delivery::DeliveryReport) {
    use nara_asset::{
        NpakEntryKind,
        cooked::AssetBuildManifest,
        image::{ImageAsset, TextureCapabilities, TexturePackageKind},
    };
    let package = report.texture_package();
    assert_eq!(package.source, report.archive);
    assert_eq!(package.kind, TexturePackageKind::NpakArchive);
    assert_eq!(
        package.archive_digest,
        blake3::hash(&fs::read(package.source).unwrap())
            .to_hex()
            .as_str()
    );
    let archive = NpakArchive::open(package.source).unwrap();
    let segmented = report.segmented.as_ref().unwrap();
    let root = segmented.manifest.parent().unwrap();
    let manifest = AssetBuildManifest::decode(&fs::read(&segmented.manifest).unwrap()).unwrap();
    let mut required = TextureCapabilities::default();
    let mut images = std::collections::BTreeSet::new();
    for (i, segment) in std::iter::once(manifest.boot())
        .chain(manifest.segments())
        .enumerate()
    {
        let path = root.join(segment.relative_url());
        let bytes = fs::read(&path).unwrap();
        assert_eq!(blake3::hash(&bytes), segment.digest);
        assert_eq!(bytes.len() as u64, segment.byte_len);
        let pack = NpakArchive::open(path).unwrap();
        for entry in pack
            .entries()
            .iter()
            .filter(|e| e.kind == NpakEntryKind::Image)
        {
            let id = entry.reference();
            assert!(images.insert(id));
            assert_eq!(manifest.index()[&id].segment.0 as usize, i);
            let bytes = pack.read_product(id).unwrap();
            assert_eq!(bytes, archive.read_product(id).unwrap());
            if let Some(family) = ImageAsset::from_cooked(&bytes)
                .unwrap()
                .format()
                .texture_family()
            {
                assert_ne!(i, 0);
                required.insert(family);
            }
        }
    }
    assert!(!images.is_empty());
    assert_eq!(
        images.len(),
        archive
            .entries()
            .iter()
            .filter(|e| e.kind == NpakEntryKind::Image)
            .count()
    );
    assert_eq!(required, package.required);
}

#[cfg(feature = "baozi-importer")]
fn verify_mask_override(glb: &[u8]) {
    use nara_asset::{NpakEntryKind, image::ImageAsset};
    let external = "0193a100-1111-7000-8000-000000000001";
    let settings = format!(
        r#"(texture_overrides:{{"image:srgb-mask-128:gltf:0":(source:"{external}",product:(kind:"primary"))}})"#
    );
    let remapped = project_with_asset("model.glb", "nara.baozi", &settings, glb);
    let root = remapped.path();
    let manifest = root.join("nara.toml");
    fs::write(
        &manifest,
        fs::read_to_string(&manifest)
            .unwrap()
            .replace("assets=[", &format!("assets=['{external}',")),
    )
    .unwrap();
    let sidecar = root.join("assets/mask.png.meta");
    fs::write(
        &sidecar,
        format!(r#"AssetMeta(id:"{external}",importer:"nara.image",settings:(compression:Bc7,mipmaps:true))"#),
    ).unwrap();
    let pixels = (0..16)
        .flat_map(|i| {
            if i % 4 < 2 {
                [20, 64, 127, 127]
            } else {
                [240, 22, 15, 128]
            }
        })
        .collect::<Vec<_>>();
    fs::write(
        root.join("assets/mask.png"),
        encode_rgba8_png(4, 4, &pixels).unwrap(),
    )
    .unwrap();
    for preset in ["desktop", "mobile_astc", "mobile_etc2"] {
        let report = targeted(root, preset);
        let archive = nara_cook::delivery::verify_bake_archive(root, &root.join("assets")).unwrap();
        let bytes = archive
            .read_kind(external.parse().unwrap(), NpakEntryKind::Image)
            .unwrap();
        let image = ImageAsset::from_cooked(&bytes).unwrap();
        assert_eq!(image.format(), ImageFormat::Rgba8);
        assert_eq!(image.pixels(), pixels);
        let expected = ImageAsset::new(
            ImageExtent::new(4, 4),
            ImageFormat::Rgba8,
            ImageColorSpace::Srgb,
            pixels.clone(),
        )
        .unwrap()
        .generate_alpha_coverage_mips(128. / 255.)
        .unwrap();
        assert_eq!(image.mip_level_count(), 3);
        for (level, source) in image.mips().zip(expected.mips()) {
            assert_eq!(level.bytes, source.bytes);
        }
        assert_eq!(report.required_textures, Default::default());
    }
    use nara_cook::delivery::{cook_project_with_importers, default_importers};
    let mut registry = default_importers().unwrap();
    registry
        .register_path_independent_adapter("vendor.lossy", "1", |bytes, ctx| {
            Ok(nara_asset::ImportedBundle::primary_only(
                ctx.source_id(),
                NpakEntryKind::Image,
                bytes.to_vec(),
                vec![],
            ))
        })
        .unwrap();
    fs::write(
        &sidecar,
        format!(r#"AssetMeta(id:"{external}",importer:"vendor.lossy",settings:())"#),
    )
    .unwrap();
    let lossy = ImageAsset::new(
        ImageExtent::new(4, 4),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        pixels.clone(),
    )
    .unwrap()
    .compress(ImageFormat::Bc7)
    .unwrap()
    .encode_cooked()
    .unwrap();
    fs::write(root.join("assets/mask.png"), lossy).unwrap();
    let error =
        cook_project_with_importers(root, ProjectTrust::Untrusted, registry, || false, |_| {})
            .unwrap_err();
    assert!(
        matches!(
            error,
            nara_cook::delivery::DeliveryError::RequiresRgba8 { .. }
        ),
        "{error}"
    );
}

#[test]
fn decoded_cutout_tail_failure_pins_lossless_storage_across_export_and_cache_hits() {
    use nara_asset::{
        NpakEntryKind,
        image::{ImageAsset, decode_block_compressed_to_rgba8},
    };
    // The base survives ASTC. Mip 1 has two RGB values and uniform alpha 100,
    // which the 48-level endpoint quantizer rounds below the inclusive cutoff.
    let pixels: Vec<_> = (0..16)
        .flat_map(|i| {
            let rgb = if i % 4 < 2 { 90 } else { 150 };
            [rgb, rgb, rgb, if i / 4 % 2 == 0 { 0 } else { 200 }]
        })
        .collect();
    let expected = ImageAsset::new(
        ImageExtent::new(4, 4),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        pixels.clone(),
    )
    .unwrap()
    .generate_alpha_coverage_mips(100.0 / 255.0)
    .unwrap();
    let candidate = expected
        .clone()
        .compress(ImageFormat::Astc4x4UnormSrgb)
        .unwrap();
    let count = |bytes: &[u8]| {
        bytes
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[3] >= 100)
            .count()
    };
    let counts: Vec<_> = candidate
        .mips()
        .map(|m| count(&decode_block_compressed_to_rgba8(candidate.format(), m).unwrap()))
        .collect();
    assert_eq!(counts[0], count(&pixels));
    assert_ne!(counts[1], count(expected.mips().nth(1).unwrap().bytes));
    let project = project_with_asset(
        "leaf.png",
        "nara.image",
        "(compression:Astc4x4,mipmaps:true,alpha_cutoff:Some(100))",
        &encode_rgba8_png(4, 4, &pixels).unwrap(),
    );
    for hits in [0, 1] {
        let report = targeted(project.path(), "mobile_astc");
        assert_eq!(report.cache_hits, hits);
        assert_eq!(report.required_textures, Default::default());
        let bytes = NpakArchive::open(report.archive)
            .unwrap()
            .read_kind(SOURCE.parse().unwrap(), NpakEntryKind::Image)
            .unwrap();
        assert_eq!(ImageAsset::from_cooked(&bytes).unwrap(), expected);
    }
}

#[cfg(feature = "schema-3d")]
#[test]
fn shared_mask_and_lut_override_explicit_cutout_and_keep_exact_rgb() {
    use nara_asset::{AssetProductRef, NpakEntryKind, image::ImageAsset};
    use nara_render_data::{ColorGradingLut, ColorGradingSettings};
    use nara_scene::authoring::{SceneDocument, SceneEntity};
    let mut pixels = [80, 140, 220, 255].repeat(64);
    pixels[..4].copy_from_slice(&[20, 30, 40, 0]);
    let project = project_with_asset(
        "leaf.png",
        "nara.image",
        "(compression:Bc7,mipmaps:true,srgb:false,alpha_cutoff:Some(128),alpha_edge_dilation:Some(2))",
        &encode_rgba8_png(16, 4, &pixels).unwrap(),
    );
    let root = project.path();
    let assets = root.join("assets");
    let manifest = root.join("nara.toml");
    let material = "0193a100-1111-7000-8000-000000000044";
    let scene = "0193a100-1111-7000-8000-000000000045";
    let second = "0193a100-1111-7000-8000-000000000046";
    let base = fs::read_to_string(&manifest)
        .unwrap()
        .replace("assets=[", &format!("assets=['{material}','{second}',"));
    fs::write(
        assets.join("second.mat3d.ron.meta"),
        format!(r#"AssetMeta(id:"{second}",importer:"nara.material-3d",settings:())"#),
    )
    .unwrap();
    fs::write(assets.join("second.mat3d.ron"),format!(r#"(alpha_mode:Mask(cutoff:0.4),base_color:(r:1.0,g:1.0,b:1.0,a:0.5),base_color_texture:Some((texture:(source:"{SOURCE}",product:(kind:"primary")))))"#)).unwrap();
    fs::write(
        assets.join("leaf.mat3d.ron.meta"),
        format!(r#"AssetMeta(id:"{material}",importer:"nara.material-3d",settings:())"#),
    )
    .unwrap();
    fs::write(assets.join("leaf.mat3d.ron"),format!(r#"(alpha_mode:Mask(cutoff:0.5),base_color_texture:Some((texture:(source:"{SOURCE}",product:(kind:"primary")))))"#)).unwrap();
    fs::write(&manifest, &base).unwrap();
    let image = AssetProductRef::primary(SOURCE.parse().unwrap());
    let read = |preset, conflict| {
        let report = targeted(root, preset);
        assert_eq!(
            report
                .diagnostics
                .iter()
                .any(|d| d.code == "nara.image.alpha_cutoff_conflict"
                    && d.message.contains("{128, 204}")),
            conflict,
            "{:?}",
            report.diagnostics
        );
        let bytes = NpakArchive::open(report.archive)
            .unwrap()
            .read_product_kind(image, NpakEntryKind::Image)
            .unwrap();
        ImageAsset::from_cooked(&bytes).unwrap()
    };
    assert_eq!(read("desktop", true).format(), ImageFormat::Bc7);
    assert_eq!(
        read("mobile_astc", true).format(),
        ImageFormat::Astc4x4Unorm
    );
    fs::write(
        &manifest,
        base.replace("[delivery]", &format!("[delivery]\nscenes=['{scene}']")),
    )
    .unwrap();
    fs::write(
        assets.join("entry.scene.ron.meta"),
        format!(r#"AssetMeta(id:"{scene}",importer:"nara.scene",settings:())"#),
    )
    .unwrap();
    let mut doc = SceneDocument::new(scene.parse().unwrap());
    let mut row = SceneEntity::new(scene.parse().unwrap(), "grading");
    row.set(&ColorGradingSettings {
        secondary_lut: Some(ColorGradingLut::try_from_image(4, image).unwrap()),
        ..Default::default()
    })
    .unwrap();
    doc.entities.push(row);
    doc.write_with(
        assets.join("entry.scene.ron"),
        &nara_cook::schema::scene_schemas(&Default::default()).unwrap(),
    )
    .unwrap();
    for preset in ["desktop", "mobile_astc"] {
        let exact = read(preset, false);
        assert_eq!(exact.format(), ImageFormat::Rgba8);
        assert_eq!(exact.pixels(), pixels);
    }
}
