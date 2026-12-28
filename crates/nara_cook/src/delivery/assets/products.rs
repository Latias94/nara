use crate::delivery::product_validation::Decoded;
use nara_asset::{
    AssetProductRef, ImportedProduct, ProductCompression,
    cooked::{MAX_NPAK_LZ4_BYTES, NpakCompression, NpakEntryKind},
    image::{ImageAsset, ImageColorSpace, ImageFlags, ImageFormat},
    model::Material3dAsset,
};
use nara_audio::{AudioCodec, cooked_audio_fits_static_limit};
#[cfg(feature = "3d")]
use nara_pbr_shader::Shader3dAsset;
#[cfg(feature = "2d")]
use nara_render_2d::material::{Material2dAsset, Shader2dAsset};
#[cfg(feature = "2d")]
use nara_render_data::Material2dData;
use nara_scene::cooked::UnknownComponentPolicy;

use super::{
    Cooker, DeliveryError,
    links::{ProductLinks, TileSurfaceMapCheck, TileSurfaceMapRole},
    pack::Payload,
    scene::{link_registry, record_component_links},
    source::Source,
};

#[cfg(feature = "3d")]
pub(crate) fn prove_material_3d(
    material: &Material3dAsset,
    shader_bytes: &[u8],
) -> Result<bool, String> {
    use nara_asset::model::{CustomShaderParamValue3d as Value, ShadingModel3d};
    use nara_pbr_shader::{MaterialLayoutTier as Tier, resolve_custom_material_textures};
    use nara_render_frame::material::MaterialParameterKind as Kind;
    let m = material.descriptor();
    let Some(custom) = &m.custom_shader else {
        return Ok(false);
    };
    let asset = Shader3dAsset::from_cooked(shader_bytes).map_err(|e| e.to_string())?;
    let shader = asset.compiled();
    let options = shader.options();
    if custom
        .interface_digest
        .is_some_and(|expected| expected != crate::graphs::shader_interface(shader_bytes))
    {
        return Err("custom shader interface digest mismatch".into());
    }
    let allowed = match (m.shading_model, options.tier) {
        (ShadingModel3d::Pbr, Tier::FullPbr) => 15,
        (ShadingModel3d::Pbr, Tier::LeanPbr) => 5,
        (ShadingModel3d::Unlit, Tier::UnlitCustom) => 1,
        _ => return Err("incompatible custom shader tier and shading model".into()),
    };
    if m.texture_slots()[allowed..]
        .iter()
        .any(|(_, t)| t.is_some())
        || (m.transmission_factor > 0.0 && !options.supports_transmission())
        || (options.tier == Tier::LeanPbr
            && (m.clearcoat_factor > 0.
                || m.anisotropy_strength != 0.
                || m.subsurface_factor > 0.
                || m.sheen_color != Default::default()))
    {
        return Err("material maps or factors exceed custom shader tier".into());
    }
    let fields = shader.parameter_layout().map_or(&[][..], |p| p.fields());
    if fields.len() != custom.parameters.len()
        || (fields.is_empty() && shader.resource_layout().uniform_size().is_some())
    {
        return Err("custom shader parameter layout mismatch".into());
    }
    for field in fields {
        let name = if shader.generated_parameters() {
            field.id()
        } else {
            field.name()
        };
        let value = custom
            .parameters
            .get(name)
            .ok_or_else(|| format!("missing custom shader parameter {name}"))?;
        let kind = match value {
            Value::F32(_) => Kind::F32,
            Value::U32(_) => Kind::U32,
            Value::I32(_) => Kind::I32,
            Value::Vec2(_) => Kind::Vec2,
            Value::Vec3(_) => Kind::Vec3,
            Value::Vec4(_) => Kind::Vec4,
        };
        if field.kind() != kind {
            return Err(format!("invalid custom shader parameter type for {name}"));
        }
    }
    let slots = custom.textures.iter().map(|t| t.slot).collect::<Vec<_>>();
    let bindings = resolve_custom_material_textures(shader.resource_layout(), &slots)?;
    if bindings.is_empty()
        && shader
            .resource_layout()
            .bindings()
            .iter()
            .any(|b| b.kind == nara_pbr_shader::Material3dBindingKind::Sampler)
    {
        return Err("custom shader sampler has no texture source".into());
    }
    if let Some(first) = bindings.first()
        && first.sampler_binding.is_some()
        && bindings
            .iter()
            .all(|b| b.sampler_binding == first.sampler_binding)
        && custom
            .textures
            .windows(2)
            .any(|pair| pair[0].sampler != pair[1].sampler)
    {
        return Err("incompatible custom shader shared sampler".into());
    }
    Ok(shader.reads_mesh_uv0())
}

impl Cooker {
    #[cfg(feature = "3d")]
    pub(super) fn prove_material_3d(
        &self,
        reference: AssetProductRef,
        products: &std::collections::BTreeMap<AssetProductRef, Payload>,
        links: &mut ProductLinks,
    ) -> Result<(), DeliveryError> {
        let source = self.asset(reference.source_id())?;
        let material = Material3dAsset::from_cooked(&products[&reference].bytes)
            .map_err(|e| source.error(e))?;
        let Some(target) = material.custom_shader() else {
            return Ok(());
        };
        // Missing or wrong-kind products are diagnosed by ProductLinks, including in inspection.
        if let Some(shader) = products
            .get(&target)
            .filter(|p| p.kind == NpakEntryKind::Shader3d)
        {
            let uv0 = prove_material_3d(&material, &shader.bytes)
                .map_err(|e| source.error(format!("shader {target}: {e}")))?;
            links.material_uv_sets.entry(reference).or_default()[0] |= uv0;
        }
        Ok(())
    }
    /// Complete the proof against the exact lowered product selected by this dependency walk.
    /// Missing and wrong-kind links retain the normal typed link diagnostics.
    #[cfg(feature = "2d")]
    pub(super) fn prove_material(
        &self,
        reference: AssetProductRef,
        products: &mut std::collections::BTreeMap<AssetProductRef, Payload>,
    ) -> Result<(), DeliveryError> {
        let source = self.asset(reference.source_id())?;
        let material = Material2dAsset::from(
            Material2dData::decode_descriptor(&products[&reference].bytes)
                .map_err(|e| source.error(e))?,
        );
        let shader_ref = AssetProductRef::primary(material.shader());
        let Some(shader) = products
            .get(&shader_ref)
            .filter(|p| p.kind == NpakEntryKind::Shader2d)
        else {
            return Ok(());
        };
        let shader_source = self.asset(material.shader())?;
        let hook = Shader2dAsset::from_cooked(&shader.bytes).map_err(|e| shader_source.error(e))?;
        let bytes = material.cook(hook).map_err(|error| match error {
            nara_render_2d::material::Material2dAssetError::Shader(_) => {
                shader_source.error(format!("material {reference}: {error}"))
            }
            _ => source.error(error),
        })?;
        if let Some(product) = products.get_mut(&reference) {
            product.bytes = bytes;
        }
        Ok(())
    }

    pub(super) fn pack_product(
        &self,
        asset: Source<'_>,
        product: ImportedProduct,
        links: &mut ProductLinks,
        stop: &mut dyn FnMut() -> bool,
    ) -> Result<Payload, DeliveryError> {
        let ImportedProduct {
            reference,
            kind,
            mut bytes,
            mut dependencies,
            compression,
        } = product;
        let (decoded, refs) =
            crate::delivery::product_validation::decode(reference, kind, &bytes, &dependencies)
                .map_err(|error| asset.error(error))?;
        let mut deferred_dependencies = refs.deferred;
        dependencies.extend(refs.required);
        match decoded {
            Decoded::Complete => {}
            Decoded::Scene(scene) => {
                let prepared = scene
                    .prepare_with_policy(link_registry(asset)?, UnknownComponentPolicy::Skip)
                    .map_err(|error| asset.error(error))?;
                record_component_links(asset, reference, &prepared, links, stop)?;
            }
            Decoded::Prefab(prefab) => {
                let prepared = prefab
                    .prepare_template(link_registry(asset)?, UnknownComponentPolicy::Skip)
                    .map_err(|error| asset.error(error))?;
                record_component_links(asset, reference, &prepared, links, stop)?;
            }
            Decoded::Image(image) => {
                let extent = image.extent();
                let mut final_format = image.format();
                let color_space = image.color_space();
                if let Some(profile) = self
                    .export_profile
                    .as_ref()
                    .and_then(|p| p.texture_profile.as_deref())
                {
                    let format =
                        texture_format(profile, &image).map_err(|message| asset.error(message))?;
                    if image.format() != format {
                        if image.format() != ImageFormat::Rgba8 {
                            return Err(asset.error(format!(
                                "texture profile {profile} cannot re-encode {:?} without losing data. Supply RGBA8 or a matching texture",
                                image.format()
                            )));
                        }
                        let encoded = image.compress(format).map_err(|error| asset.error(error))?;
                        final_format = encoded.format();
                        bytes = encoded
                            .encode_cooked()
                            .map_err(|error| asset.error(error))?;
                    }
                }
                links.image_extents.insert(reference, extent);
                links
                    .image_meta
                    .insert(reference, (final_format, color_space));
            }
            Decoded::FretAtlas(atlas) => {
                links.fret_atlas_pages.extend(
                    atlas
                        .pages()
                        .iter()
                        .copied()
                        .enumerate()
                        .map(|(index, page)| (reference, index, page)),
                );
            }
            Decoded::Audio(codec) => {
                // NAUD preserves the source codec. Reject incompatible products before
                // publication, including cached and external importer products.
                if let Some(profile) = self
                    .export_profile
                    .as_ref()
                    .and_then(|p| p.audio_profile.as_deref())
                    && !matches!(
                        (profile, codec),
                        ("default", _)
                            | ("pcm", AudioCodec::PcmWav)
                            | ("opus", AudioCodec::Opus)
                            | ("vorbis", AudioCodec::OggVorbis)
                    )
                {
                    return Err(asset.error(format!(
                        "audio profile {profile} requires a matching clip, found {codec:?}"
                    )));
                }
                let static_eligible =
                    cooked_audio_fits_static_limit(&bytes).map_err(|error| asset.error(error))?;
                links
                    .audio_products
                    .insert(reference, (codec, static_eligible));
            }
            Decoded::TileSet(tileset) => {
                let image = AssetProductRef::primary(tileset.image);
                for (map_id, role) in [
                    (tileset.maps.normal_map, TileSurfaceMapRole::Normal),
                    (
                        tileset.maps.specular_roughness_map,
                        TileSurfaceMapRole::SpecularRoughness,
                    ),
                    (tileset.maps.mask_map, TileSurfaceMapRole::Mask),
                ] {
                    if let Some(map_id) = map_id {
                        links.tile_surface_maps.push(TileSurfaceMapCheck {
                            owner: reference,
                            albedo: image,
                            map: AssetProductRef::primary(map_id),
                            role,
                        });
                    }
                }
                #[cfg(feature = "2d")]
                if matches!(
                    asset.meta.importer(),
                    nara_asset::TILED_IMPORTER | nara_asset::LDTK_IMPORTER
                ) {
                    let size = tileset.layout.atlas_size();
                    links.tile_atlases.push((
                        reference,
                        image,
                        nara_asset::image::ImageExtent {
                            width: size.x as u32,
                            height: size.y as u32,
                        },
                    ));
                }
                links.tilesets.insert(reference, tileset);
            }
            Decoded::Mesh(mesh) => {
                links.meshes.insert(reference, mesh.topology());
                let attributes = mesh.attributes();
                links.mesh_uv_sets.insert(
                    reference,
                    [
                        attributes.tex_coords_0.is_some(),
                        attributes.tex_coords_1.is_some(),
                    ],
                );
                if !mesh.morph_targets().is_empty() {
                    links
                        .mesh_morph_counts
                        .insert(reference, mesh.morph_targets().len());
                }
            }
            Decoded::Model(model) => {
                for node in model.nodes() {
                    crate::delivery::check_stop(stop)?;
                    for primitive in &node.primitives {
                        crate::delivery::check_stop(stop)?;
                        links
                            .models
                            .entry(reference)
                            .or_default()
                            .insert((primitive.mesh, primitive.material));
                        if let Some(material) = primitive.material {
                            links
                                .mesh_materials
                                .entry((primitive.mesh, material))
                                .or_insert(reference);
                        }
                        if let Some(skin) = &node.skin {
                            links
                                .skins
                                .entry((primitive.mesh, skin.skeleton, skin.joints.len()))
                                .or_insert(reference);
                        }
                        if let Some(weights) = &node.morph_weights {
                            links
                                .morphs
                                .entry((primitive.mesh, weights.len()))
                                .or_insert((reference, node.id));
                        }
                    }
                }
                links.optional_model_lods.extend(
                    refs.optional_lods
                        .into_iter()
                        .map(|(mesh, material)| (reference, mesh, material)),
                );
                if let Some(rig_ref) = model.character_rig() {
                    links.character_rigs.push((reference, rig_ref));
                }
            }
            Decoded::Material3d(material) => {
                #[cfg(feature = "3d")]
                links
                    .pso
                    .materials
                    .insert(reference, material.descriptor().into());
                links
                    .material_uv_sets
                    .insert(reference, material_uv_sets(&material));
            }
            #[cfg(feature = "3d")]
            Decoded::Shader3d(shader) => {
                links
                    .pso
                    .shaders
                    .insert(reference, shader.compiled().into());
            }
            Decoded::PostProcessShader(cooked) => bytes = cooked,
            Decoded::AudioMix(mix, resident) => {
                dependencies = resident.into_iter().collect();
                for (target, mode) in mix.audio_references() {
                    links.mix_audio.insert((reference, target, mode));
                }
            }
            #[cfg(feature = "3d")]
            Decoded::PoseDatabase(cooked_db) => {
                bytes = cooked_db
                    .encode_cooked()
                    .map_err(|error| asset.error(error))?;
                dependencies.clear();
                links.pose_databases.push((reference, cooked_db));
            }
        }
        for (target, expected) in refs.deferred_typed {
            links
                .product_kinds
                .push((reference, target, expected, false));
            if kind == NpakEntryKind::Video {
                links.video_audio.push((reference, target));
            }
            deferred_dependencies.push(target);
        }
        if matches!(kind, NpakEntryKind::Video | NpakEntryKind::DataTable) {
            let weak: std::collections::BTreeSet<_> =
                deferred_dependencies.iter().copied().collect();
            for target in &weak {
                crate::delivery::check_stop(stop)?;
                if *target == reference {
                    return Err(asset.error(format!("product {reference} links to itself")));
                }
            }
            dependencies.retain(|id| !weak.contains(id));
        }
        for (target, expected) in refs.required_typed {
            crate::delivery::check_stop(stop)?;
            if target == reference {
                return Err(asset.error(format!("product {reference} links to itself")));
            }
            if kind != NpakEntryKind::AudioMix {
                dependencies.push(target);
            }
            links
                .product_kinds
                .push((reference, target, expected, true));
        }
        let compression = resolve_delivery_compression(kind, &bytes, compression);
        Ok(Payload {
            kind,
            bytes,
            compression,
            dependencies,
            deferred_dependencies,
        })
    }
}

/// Minimum cooked NIMG v1 payload size (64 KiB) above which multi-mip images stay outer-raw
/// (`NpakCompression::None`) so runtime loaders can range-read prefixes and individual mips.
const STREAMABLE_IMAGE_MIN_BYTES: usize = 64 * 1024;

/// Unified post-bytes outer NPAK compression decision executed AFTER final product bytes are
/// resolved. Guarantees NIC1 cache hits, Baozi imports, external importers, and texture-profile
/// re-encodes all follow the exact same streaming policy:
/// - Multi-mip `NIMG v1` (`mip_level_count > 1`) larger than 64 KiB -> `NpakCompression::None`.
/// - Streamable `NAUD v1` (`OggVorbis` / `Opus`) -> `NpakCompression::None`.
/// - Single-mip or small assets and `PcmWav` audio compress normally.
fn resolve_delivery_compression(
    kind: NpakEntryKind,
    final_bytes: &[u8],
    hint: ProductCompression,
) -> NpakCompression {
    match kind {
        NpakEntryKind::Video => return NpakCompression::None,
        NpakEntryKind::Image => {
            if let Ok(header) = ImageAsset::inspect_cooked(final_bytes) {
                if header.mip_level_count() > 1 && final_bytes.len() > STREAMABLE_IMAGE_MIN_BYTES {
                    return NpakCompression::None;
                }
                if hint == ProductCompression::Auto
                    && header.recommended_product_compression() == ProductCompression::None
                {
                    return NpakCompression::None;
                }
            }
        }
        NpakEntryKind::Audio => {
            if let Ok(codec) = nara_audio::cooked_audio_codec(final_bytes)
                && matches!(codec, AudioCodec::OggVorbis | AudioCodec::Opus)
            {
                return NpakCompression::None;
            }
        }
        _ => {}
    }
    let default_compress = match kind {
        NpakEntryKind::Custom(_) | NpakEntryKind::Font | NpakEntryKind::Audio => true,
        _ => final_bytes.len() >= 1_024,
    };
    match hint {
        ProductCompression::None => NpakCompression::None,
        ProductCompression::Lz4 => NpakCompression::Lz4,
        ProductCompression::Zstd => NpakCompression::Zstd,
        ProductCompression::Auto if !default_compress => NpakCompression::None,
        ProductCompression::Auto if final_bytes.len() <= MAX_NPAK_LZ4_BYTES => NpakCompression::Lz4,
        ProductCompression::Auto => NpakCompression::Zstd,
    }
}

fn material_uv_sets(material: &Material3dAsset) -> [bool; 2] {
    let (uv0, uv1) = material.descriptor().required_uv_sets();
    [uv0, uv1]
}

fn texture_format(profile: &str, image: &ImageAsset) -> Result<ImageFormat, &'static str> {
    use ImageFormat::*;
    if !matches!(
        profile,
        "default" | "rgba8" | "bc" | "bc7" | "etc2" | "astc"
    ) {
        return Err("unsupported texture profile");
    }
    if image.format().is_hdr() {
        return Ok(image.format());
    }
    let srgb = image.color_space() == ImageColorSpace::Srgb;
    Ok(match profile {
        "default" => image.format(),
        "rgba8" => Rgba8,
        "bc" if matches!(image.format(), Bc4 | Bc5 | Bc7) => image.format(),
        "bc" if image.flags().contains(ImageFlags::NORMAL_MAP) => Bc5,
        "bc" | "bc7" => Bc7,
        "etc2" if matches!(image.format(), Etc2Rgb8Unorm | Etc2Rgb8UnormSrgb) => image.format(),
        "etc2" if srgb => Etc2Rgba8UnormSrgb,
        "etc2" => Etc2Rgba8Unorm,
        "astc"
            if matches!(
                image.format(),
                Astc6x6Unorm | Astc6x6UnormSrgb | Astc8x8Unorm | Astc8x8UnormSrgb
            ) =>
        {
            image.format()
        }
        "astc" if srgb => Astc4x4UnormSrgb,
        "astc" => Astc4x4Unorm,
        _ => unreachable!("profile validated above"),
    })
}

#[cfg(test)]
mod policy_tests {
    use super::*;
    use nara_asset::image::{ImageExtent, NimgCompression, NimgEncodeOptions};

    fn multi_mip_nimg(width: u32, height: u32, compression: NimgCompression) -> Vec<u8> {
        let extent = ImageExtent::new(width, height);
        let count = extent.mip_level_count();
        let mut pixels = Vec::new();
        for level in 0..count {
            let ext = extent.mip_extent(level).unwrap();
            let len = (ext.width * ext.height * 4) as usize;
            // Incompressible pattern so NIMG size exceeds 64 KiB even under Lz4.
            pixels.extend((0..len).map(|i| ((i.wrapping_mul(251) ^ (i >> 3)) & 0xFF) as u8));
        }
        ImageAsset::with_mips(
            extent,
            ImageFormat::Rgba8,
            ImageColorSpace::Srgb,
            count,
            pixels,
        )
        .unwrap()
        .encode_cooked_with(NimgEncodeOptions {
            compression,
            ..Default::default()
        })
        .unwrap()
    }

    #[test]
    fn post_bytes_policy_keeps_large_multi_mip_images_and_ogg_opus_audio_uncompressed() {
        let large_multi = multi_mip_nimg(256, 256, NimgCompression::Raw);
        assert!(large_multi.len() > STREAMABLE_IMAGE_MIN_BYTES);
        for hint in [
            ProductCompression::Auto,
            ProductCompression::None,
            ProductCompression::Lz4,
            ProductCompression::Zstd,
        ] {
            assert_eq!(
                resolve_delivery_compression(NpakEntryKind::Image, &large_multi, hint),
                NpakCompression::None
            );
        }

        // Single-mip small raw NIMG still compresses normally under Auto/Lz4.
        let small_single = ImageAsset::new(
            ImageExtent::new(32, 32),
            ImageFormat::Rgba8,
            ImageColorSpace::Srgb,
            vec![0x55; 32 * 32 * 4],
        )
        .unwrap()
        .encode_cooked_with(NimgEncodeOptions {
            compression: NimgCompression::Raw,
            ..Default::default()
        })
        .unwrap();
        assert!(small_single.len() >= 1_024 && small_single.len() <= STREAMABLE_IMAGE_MIN_BYTES);
        assert_eq!(
            resolve_delivery_compression(
                NpakEntryKind::Image,
                &small_single,
                ProductCompression::Auto
            ),
            NpakCompression::Lz4
        );

        // Synthetic valid NAUD v1 headers for Vorbis (1), Opus (3), and PcmWav (2).
        let make_naud = |codec: u16| {
            let mut buf = Vec::with_capacity(64);
            buf.extend_from_slice(b"NAUD");
            buf.extend_from_slice(&1u16.to_le_bytes());
            buf.extend_from_slice(&codec.to_le_bytes());
            buf.extend_from_slice(&48_000u32.to_le_bytes());
            buf.extend_from_slice(&2u16.to_le_bytes());
            buf.extend_from_slice(&0u16.to_le_bytes());
            buf.extend_from_slice(&480u64.to_le_bytes());
            buf.extend_from_slice(&[0u8; 40]);
            buf
        };
        for codec in [1u16, 3u16] {
            let naud = make_naud(codec);
            for hint in [
                ProductCompression::Auto,
                ProductCompression::Lz4,
                ProductCompression::Zstd,
            ] {
                assert_eq!(
                    resolve_delivery_compression(NpakEntryKind::Audio, &naud, hint),
                    NpakCompression::None
                );
            }
        }
        let wav_naud = make_naud(2);
        assert_eq!(
            resolve_delivery_compression(NpakEntryKind::Audio, &wav_naud, ProductCompression::Auto),
            NpakCompression::Lz4
        );
    }
}
