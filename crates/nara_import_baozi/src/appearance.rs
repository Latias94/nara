use std::{
    collections::{HashMap, HashSet},
    fmt::Display,
};

use baozi::{
    AlphaMode, AttributeDomain, ColorInterpretation, MaterialBindingRef, MaterialId, MaterialRef,
    MetadataOwnerRef, MipmapFilter, ProvenanceKindRef, ProvenanceOperationKindRef, SamplerState,
    SceneProfileOwner, ShadingModel, SourceIdentityRef, SourceObjectKind, SourceObjectLocatorRef,
    TexelFilter, TextureAddressMode, TextureBlendOperation, TextureChannel, TextureRole,
    TextureTransform, ValidatedScene,
};
use nara_asset::{
    AssetProductRef, ImportContext, ImportError, ImportedProduct, NpakEntryKind,
    image::{AddressMode, FilterMode, ImageColorSpace, MipmapFilterMode, SamplerDescriptor},
    model::{
        Material3dAsset, Material3dDescriptor, MaterialAlphaMode, MaterialTexture, TextureUvSet,
    },
};
use nara_core::{Color, Vec3};

mod images;
#[cfg(test)]
mod tests;

use images::ImageProfile;

pub(super) fn encode(
    scene: &ValidatedScene,
    ctx: &ImportContext<'_>,
    products: &mut Vec<ImportedProduct>,
) -> Result<HashMap<MaterialId, AssetProductRef>, ImportError> {
    let mut materials = HashMap::with_capacity(scene.material_count());
    let mut staged = Vec::with_capacity(scene.material_count());
    let mut images = images::Images::default();
    // The OBJ parser can preserve a declaration after an optional image read fails.
    let declared_diffuse_maps: HashSet<_> = scene
        .metadata_entries()
        .filter(|entry| entry.key() == "obj:map_kd")
        .filter_map(|entry| match entry.owner() {
            MetadataOwnerRef::Entity(owner) => match owner.descriptor() {
                SceneProfileOwner::Material(index) => Some(index),
                _ => None,
            },
            _ => None,
        })
        .collect();
    for (index, material) in scene.materials().enumerate() {
        let stl_default = is_stl_default(scene, material)?;
        let mut descriptor = material_descriptor(material, stl_default)
            .map_err(|reason| material_error(material, index, reason))?;
        let reference = if stl_default {
            ctx.named_subproduct("material:stl:default")?
        } else {
            material_reference(scene, ctx, material, index)?
        };
        let mut emission_strength = 1.0;
        for binding in material.bindings() {
            let role = binding.role();
            let texture_error =
                |reason| material_error(material, index, format!("{role:?} texture: {reason}"));
            let (color_space, sampler, uv_set) = texture_options(binding).map_err(texture_error)?;
            let strength = binding.strength().get();
            let slot = match (material.shading_model(), role) {
                (ShadingModel::PbrMetallicRoughness, TextureRole::BaseColor)
                | (ShadingModel::Phong, TextureRole::Diffuse) => &mut descriptor.base_color_texture,
                (ShadingModel::PbrMetallicRoughness, TextureRole::MetallicRoughness) => {
                    &mut descriptor.metallic_roughness_texture
                }
                (ShadingModel::PbrMetallicRoughness, TextureRole::Normal) => {
                    descriptor.normal_scale = strength;
                    &mut descriptor.normal_texture
                }
                (ShadingModel::PbrMetallicRoughness, TextureRole::Occlusion) => {
                    descriptor.occlusion_strength = strength;
                    &mut descriptor.occlusion_texture
                }
                (ShadingModel::PbrMetallicRoughness, TextureRole::Emissive) => {
                    emission_strength = strength;
                    &mut descriptor.emissive_texture
                }
                _ => return Err(texture_error("role is unsupported for this shading model")),
            };
            *slot = Some(MaterialTexture {
                image: images.request(
                    scene,
                    ctx,
                    binding.texture().image(),
                    ImageProfile::for_binding(role, color_space),
                )?,
                sampler,
                uv_set,
            });
        }
        if descriptor.base_color_texture.is_none()
            && matches!(material.metadata_owner().descriptor(), SceneProfileOwner::Material(row) if declared_diffuse_maps.contains(&row))
        {
            return Err(material_error(
                material,
                index,
                "declared map_Kd image is unavailable",
            ));
        }
        descriptor.emissive = emissive(material, emission_strength)
            .map_err(|reason| material_error(material, index, reason))?;
        let asset = Material3dAsset::new(descriptor)
            .map_err(|error| material_error(material, index, error))?;
        let mut dependencies: Vec<_> = asset
            .dependencies()
            .map(|(reference, _)| reference)
            .collect();
        dependencies.sort_unstable();
        dependencies.dedup();
        staged.push(ImportedProduct::new(
            reference,
            NpakEntryKind::Material3d,
            asset.encode_cooked().map_err(ImportError::adapter)?,
            dependencies,
        ));
        materials.insert(material.id(), reference);
    }
    validate_uv_sets(scene)?;
    images.encode(&mut staged)?;
    products.extend(staged);
    Ok(materials)
}

fn is_stl_default(scene: &ValidatedScene, material: MaterialRef<'_>) -> Result<bool, ImportError> {
    if material.shading_model() != ShadingModel::Unspecified || material.binding_count() != 0 {
        return Ok(false);
    }
    // Baozi's synthetic STL material is attached directly to the only source object, the document.
    let mut provenance = scene
        .owner_provenance(material.metadata_owner())
        .map_err(ImportError::adapter)?;
    if provenance.len() != 1 {
        return Ok(false);
    }
    let Some(ProvenanceKindRef::Source(source)) = provenance.next().map(|entry| entry.kind())
    else {
        return Ok(false);
    };
    Ok(source.format() == "org.baozi.stl"
        && matches!(
            source.locator(),
            SourceObjectLocatorRef::Indexed {
                kind: SourceObjectKind::Document,
                index: 0
            }
        ))
}

fn material_reference(
    scene: &ValidatedScene,
    ctx: &ImportContext<'_>,
    material: MaterialRef<'_>,
    index: usize,
) -> Result<AssetProductRef, ImportError> {
    if material.shading_model() == ShadingModel::Phong {
        let name = material
            .name()
            .ok_or_else(|| material_error(material, index, "OBJ material has no name"))?;
        return ctx.named_subproduct(&format!("material:obj:{name}"));
    }
    for provenance in scene
        .owner_provenance(material.metadata_owner())
        .map_err(ImportError::adapter)?
    {
        match provenance.kind() {
            ProvenanceKindRef::Source(source) => {
                if let Some(index) = gltf_index(source, "material") {
                    return ctx.named_subproduct(&format!("material:gltf:{index}"));
                }
            }
            ProvenanceKindRef::Operation(operation)
                if operation.kind() == ProvenanceOperationKindRef::Generated =>
            {
                return ctx.named_subproduct("material:gltf:default");
            }
            _ => {}
        }
    }
    Err(material_error(
        material,
        index,
        "glTF material has no source identity",
    ))
}

// The locator also carries byte ranges that change when the source is rewritten.
fn gltf_index(source: SourceIdentityRef<'_>, kind: &str) -> Option<u64> {
    let SourceObjectLocatorRef::Namespaced {
        schema: "org.baozi.gltf:source-object",
        schema_version: 1,
        value,
    } = source.locator()
    else {
        return None;
    };
    let (source_kind, fields) = value
        .strip_prefix("kind=")?
        .split_once(";parent=-;index=")?;
    if source_kind != kind {
        return None;
    }
    fields.split_once(';')?.0.parse().ok()
}

fn material_descriptor(
    material: MaterialRef<'_>,
    stl_default: bool,
) -> Result<Material3dDescriptor, String> {
    let factors = material.factors();
    for (present, name) in [
        (
            factors.pbr_specular_glossiness().is_some(),
            "specular-glossiness",
        ),
        (factors.clearcoat().is_some(), "clearcoat"),
        (factors.transmission().is_some(), "transmission"),
        (factors.thickness().is_some(), "thickness"),
        (factors.sheen().is_some(), "sheen"),
    ] {
        if present {
            return Err(format!("{name} factors are unsupported"));
        }
    }
    let (base_color, metallic, roughness) = match (material.shading_model(), stl_default) {
        (ShadingModel::PbrMetallicRoughness, _) | (ShadingModel::Unspecified, true) => {
            let pbr = factors
                .pbr_metallic_roughness()
                .ok_or("missing metallic-roughness factors")?;
            let color = pbr.base_color();
            (
                Color::rgba(color.r, color.g, color.b, color.a),
                pbr.metallic(),
                pbr.roughness(),
            )
        }
        (ShadingModel::Phong, _) => {
            let legacy = factors.legacy().ok_or("missing OBJ Phong factors")?;
            let diffuse = legacy.diffuse();
            // The OBJ compatibility material retains diffuse, opacity and emission under PBR lighting.
            (
                Color::rgba(diffuse.x, diffuse.y, diffuse.z, legacy.opacity()),
                0.0,
                1.0,
            )
        }
        (model, _) => return Err(format!("shading model {model:?} is unsupported")),
    };
    let alpha_mode = match material.alpha_mode() {
        AlphaMode::Opaque => MaterialAlphaMode::Opaque,
        AlphaMode::Mask(cutoff) => MaterialAlphaMode::Mask {
            cutoff: cutoff.get(),
        },
        AlphaMode::Blend => MaterialAlphaMode::Blend,
    };
    Ok(Material3dDescriptor {
        base_color,
        metallic,
        roughness,
        alpha_mode,
        double_sided: material.double_sided(),
        ..Material3dDescriptor::default()
    })
}

fn emissive(material: MaterialRef<'_>, texture_strength: f32) -> Result<Vec3, &'static str> {
    let rgb = material.factors().emission().effective_rgb();
    let scaled = rgb.map(|value| value * f64::from(texture_strength));
    let narrowed = scaled.map(|value| value as f32);
    if scaled
        .into_iter()
        .zip(narrowed)
        .any(|(wide, narrow)| !narrow.is_finite() || (wide != 0.0 && narrow == 0.0))
    {
        return Err("effective emissive factor exceeds the f32 range");
    }
    Ok(Vec3::from_array(narrowed))
}

fn texture_options(
    binding: MaterialBindingRef<'_>,
) -> Result<(ImageColorSpace, SamplerDescriptor, TextureUvSet), &'static str> {
    use TextureChannel::{Alpha, Blue, Green, Red};
    let channels: &[TextureChannel] = match binding.role() {
        TextureRole::BaseColor | TextureRole::Diffuse => &[Red, Green, Blue, Alpha],
        TextureRole::MetallicRoughness => &[Blue, Green],
        TextureRole::Normal | TextureRole::Emissive => &[Red, Green, Blue],
        TextureRole::Occlusion => &[Red],
        _ => return Err("unsupported role"),
    };
    if binding.channel_mapping().as_slice() != channels {
        return Err("unsupported channel mapping");
    }
    if binding.transform() != TextureTransform::IDENTITY {
        return Err("UV transforms are unsupported");
    }
    if binding.blend() != TextureBlendOperation::Replace {
        return Err("unsupported blend operation");
    }
    if matches!(
        binding.role(),
        TextureRole::BaseColor | TextureRole::Diffuse
    ) && binding.strength().get() != 1.0
    {
        return Err("base color and diffuse texture strength must be one");
    }
    let uv_set = match binding.uv_set() {
        0 => TextureUvSet::Uv0,
        1 => TextureUvSet::Uv1,
        _ => return Err("only UV sets 0 and 1 are supported"),
    };
    let color = match binding.color_interpretation() {
        ColorInterpretation::SrgbColor => ImageColorSpace::Srgb,
        ColorInterpretation::LinearColor | ColorInterpretation::Data => ImageColorSpace::Linear,
    };
    Ok((color, sampler(binding.texture().sampler().state())?, uv_set))
}

fn sampler(state: SamplerState) -> Result<SamplerDescriptor, &'static str> {
    let filter = |filter| match filter {
        TexelFilter::Nearest => Ok(FilterMode::Nearest),
        TexelFilter::Linear => Ok(FilterMode::Linear),
        _ => Err("unsupported texel filter"),
    };
    let address = |address| match address {
        TextureAddressMode::ClampToEdge => Ok(AddressMode::ClampToEdge),
        TextureAddressMode::Repeat => Ok(AddressMode::Repeat),
        TextureAddressMode::MirroredRepeat => Ok(AddressMode::MirrorRepeat),
        TextureAddressMode::Decal => Err("Decal addressing (MTL -clamp on) is unsupported"),
        TextureAddressMode::ClampToBorder => Err("ClampToBorder addressing is unsupported"),
        _ => Err("unsupported address mode"),
    };
    let mipmap_filter = match state.mipmap() {
        MipmapFilter::None => MipmapFilterMode::BaseOnly,
        MipmapFilter::Nearest => MipmapFilterMode::Nearest,
        MipmapFilter::Linear => MipmapFilterMode::Linear,
        _ => return Err("unsupported mipmap filter"),
    };
    Ok(SamplerDescriptor {
        min_filter: filter(state.minification())?,
        mag_filter: filter(state.magnification())?,
        mipmap_filter,
        address_mode_u: address(state.address_u())?,
        address_mode_v: address(state.address_v())?,
        ..SamplerDescriptor::LINEAR_CLAMP
    })
}

fn validate_uv_sets(scene: &ValidatedScene) -> Result<(), ImportError> {
    for (mesh_index, mesh) in scene.meshes().enumerate() {
        for (primitive_index, primitive) in mesh.primitives().enumerate() {
            let Some(material) = primitive.effective_material() else {
                continue;
            };
            for binding in material.bindings() {
                let set = u32::from(binding.uv_set());
                if [AttributeDomain::Vertex, AttributeDomain::Corner]
                    .into_iter()
                    .all(|domain| primitive.texcoords(set, domain).is_none())
                {
                    return Err(ImportError::adapter(ConversionError(format!(
                        "mesh {mesh_index} primitive {primitive_index} lacks UV set {set} for its {:?} texture",
                        binding.role(),
                    ))));
                }
            }
        }
    }
    Ok(())
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct ConversionError(String);

fn material_error(material: MaterialRef<'_>, index: usize, reason: impl Display) -> ImportError {
    let name = material.name().unwrap_or("unnamed");
    ImportError::adapter(ConversionError(format!(
        "material {index} ({name:?}): {reason}"
    )))
}
