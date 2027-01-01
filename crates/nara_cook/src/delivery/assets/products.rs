use crate::delivery::product_validation::{self, Decoded};
#[cfg(any(feature = "2d", feature = "3d"))]
use nara_asset::cooked::NpakEntryKind;
use nara_asset::{
    AssetProductRef, ImportedProduct,
    image::{
        ImageAsset, ImageFormat, NimgCompression, NimgEncodeOptions, NimgPayloadCodec,
        selection::{ImageUsage, select_format},
    },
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
        let (decoded, refs) = product_validation::decode(reference, kind, &bytes, &dependencies)
            .map_err(|error| asset.error(error))?;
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
                #[cfg(feature = "3d")]
                if crate::delivery::impostor::is_atlas(reference) {
                    links.require_rgba8(reference);
                }
                let extent = image.extent();
                let mut final_format = image.format();
                let color_space = image.color_space();
                let constraints = links.textures.get(&reference.source_id());
                // Only the stock raster importer verifies the encoded mip chain. Its
                // explicit cutoff marks the importer's storage decision as final, even
                // for a cached RGBA8 fallback with no material referring to the image.
                let cutout = if reference.is_primary()
                    && asset.meta.importer() == nara_asset::IMAGE_IMPORTER
                    && super::importers::is_stock(self.importers.resolve(asset.meta)?)?
                {
                    Some(
                        nara_asset::image::ImageImportSettings::from_meta(asset.meta)
                            .map_err(|error| asset.error(error))?,
                    )
                    .filter(|settings| settings.alpha_cutoff.is_some())
                } else {
                    None
                };
                let explicit = cutout.is_some_and(|settings| settings.allows_cutout_compression());
                let exact = constraints.is_some_and(|c| c.requires_rgba8(reference, explicit));
                if let Some(target) = cutout.and_then(|settings| settings.alpha_cutoff)
                    && let Some(consumers) = constraints.filter(|c| !c.rgba8.contains(&reference))
                    && (consumers.unpassable_mask
                        || (consumers.masks.contains(&reference)
                            && consumers.alpha_cutoffs.is_empty())
                        || consumers
                            .alpha_cutoffs
                            .iter()
                            .any(|code| code.abs_diff(target) > 1))
                {
                    let mut warning = crate::diagnostics::Diagnostic::warning(
                        "nara.image.alpha_cutoff_conflict",
                        "cook",
                        format!(
                            "Image {reference} uses explicit alpha_cutoff {target} for material passing codes {:?}{}",
                            consumers.alpha_cutoffs,
                            if consumers.unpassable_mask
                                || (consumers.masks.contains(&reference)
                                    && consumers.alpha_cutoffs.is_empty())
                            {
                                " (including an unpassable mask)"
                            } else {
                                ""
                            }
                        ),
                    );
                    warning.asset_id = Some(reference.source_id());
                    warning.product_ref = Some(reference);
                    links.texture_warnings.push(warning);
                }
                if exact && image.format() != ImageFormat::Rgba8 {
                    return Err(DeliveryError::RequiresRgba8 {
                        reference,
                        actual: image.format(),
                    });
                }
                if !exact
                    && cutout.is_none()
                    && let Some(profile) =
                        self.export_profile.as_ref().and_then(|p| p.texture_profile)
                {
                    // The stock model importer owns material semantics. In particular, an
                    // aligned RGBA8 mask retains exact alpha codes across every target.
                    let exact_model_image = image.format() == ImageFormat::Rgba8
                        && asset.meta.importer() == nara_asset::MODEL_IMPORTER
                        && super::importers::is_stock(self.importers.resolve(asset.meta)?)?;
                    let usage = if exact_model_image {
                        ImageUsage::AlphaCoverage
                    } else {
                        ImageUsage::Standard
                    };
                    let format = select_format(profile, &image, usage);
                    if image.format() != format {
                        if image.format() != ImageFormat::Rgba8 {
                            return Err(asset.error(format!(
                                "texture profile {profile} cannot re-encode {:?} without losing data. Supply RGBA8 or a matching texture",
                                image.format()
                            )));
                        }
                        let encoded = image.compress(format).map_err(|error| asset.error(error))?;
                        final_format = encoded.format();
                        let compression = match ImageAsset::inspect_cooked(&bytes)
                            .map_err(|error| asset.error(error))?
                            .payload_codec()
                        {
                            NimgPayloadCodec::Raw => NimgCompression::Raw,
                            NimgPayloadCodec::Lz4 => NimgCompression::Lz4,
                            NimgPayloadCodec::Zstd => NimgCompression::Zstd,
                        };
                        bytes = encoded
                            .encode_cooked_with(NimgEncodeOptions {
                                compression,
                                ..Default::default()
                            })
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
                if let Some(rig_ref) = model.character_rig() {
                    links.character_rigs.push((reference, rig_ref));
                }
            }
            Decoded::Material(material) => {
                // Embedded masks have already been filtered by Baozi. Inspect resolved
                // external bindings on both fresh imports and NIC1 hits.
                let descriptor = material.descriptor();
                if let nara_asset::AlphaMode::Mask { cutoff } = descriptor.alpha_mode
                    && let Some(image) = descriptor
                        .base_color_texture
                        .as_ref()
                        .and_then(|binding| binding.texture.product_ref())
                    && image.source_id() != reference.source_id()
                {
                    links.require_mask(image, descriptor.base_color.a, cutoff);
                }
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
        let policy = product_validation::spec(kind);
        let deferred_dependencies = links.record_references(
            asset,
            reference,
            policy.links,
            refs,
            &mut dependencies,
            stop,
        )?;
        policy
            .check_size(bytes.len())
            .map_err(|error| asset.error(error))?;
        let compression =
            product_validation::resolve_delivery_compression(kind, &bytes, compression);
        Ok(Payload {
            kind,
            bytes,
            compression,
            dependencies,
            deferred_dependencies,
        })
    }
}

fn material_uv_sets(material: &Material3dAsset) -> [bool; 2] {
    let (uv0, uv1) = material.descriptor().required_uv_sets();
    [uv0, uv1]
}
