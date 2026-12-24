use nara_asset::{
    AssetProductRef, ImportError, ImporterRegistry, MATERIAL_3D_EXTENSIONS, MATERIAL_3D_IMPORTER,
    NpakEntryKind, TextureRef,
    image::SamplerDescriptor,
    model::{
        AlphaMode, Material3dAsset, Material3dDescriptor, ShadingModel3d, TextureBinding3d,
        TextureUvSet, UvTransform2d,
    },
};
use nara_core::{Color, LinearRgb, Vec2};
use serde::{Deserialize, Deserializer};

use super::utf8;

pub(super) fn register(importers: &mut ImporterRegistry) -> Result<(), ImportError> {
    super::register(
        importers,
        MATERIAL_3D_IMPORTER,
        MATERIAL_3D_EXTENSIONS,
        "nara.material-3d.nmat.v1",
        64 * 1024,
        NpakEntryKind::Material3d,
        |bytes, _| {
            let AuthoredMaterial(descriptor) =
                nara_asset::parse_authoring_ron(utf8(bytes)?).map_err(ImportError::adapter)?;
            let material = Material3dAsset::new(descriptor).map_err(ImportError::adapter)?;
            Ok((
                material.encode_cooked().map_err(ImportError::adapter)?,
                material
                    .dependencies()
                    .map(|(reference, _)| reference)
                    .collect(),
            ))
        },
    )
}

#[derive(Deserialize)]
#[serde(transparent)]
struct AuthoredMaterial(#[serde(with = "Descriptor")] Material3dDescriptor);

#[derive(Deserialize)]
#[serde(
    remote = "Material3dDescriptor",
    default = "Material3dDescriptor::default",
    deny_unknown_fields
)]
struct Descriptor {
    #[serde(with = "ShadingModel")]
    shading_model: ShadingModel3d,
    base_color: Color,
    metallic: f32,
    roughness: f32,
    emissive: LinearRgb,
    normal_scale: f32,
    occlusion_strength: f32,
    alpha_mode: AlphaMode,
    double_sided: bool,
    clearcoat_factor: f32,
    clearcoat_roughness: f32,
    clearcoat_normal_scale: f32,
    sheen_color: LinearRgb,
    sheen_roughness: f32,
    transmission_factor: f32,
    ior: f32,
    thickness_factor: f32,
    attenuation_distance: f32,
    attenuation_color: LinearRgb,
    subsurface_factor: f32,
    subsurface_color: LinearRgb,
    subsurface_radius: f32,
    anisotropy_strength: f32,
    anisotropy_rotation: f32,
    height_scale: f32,
    use_vertex_colors: bool,
    sharp_bilinear: bool,
    #[serde(deserialize_with = "texture")]
    base_color_texture: Option<TextureBinding3d>,
    #[serde(deserialize_with = "texture")]
    metallic_roughness_texture: Option<TextureBinding3d>,
    #[serde(deserialize_with = "texture")]
    normal_texture: Option<TextureBinding3d>,
    #[serde(deserialize_with = "texture")]
    occlusion_texture: Option<TextureBinding3d>,
    #[serde(deserialize_with = "texture")]
    emissive_texture: Option<TextureBinding3d>,
    #[serde(deserialize_with = "texture")]
    clearcoat_texture: Option<TextureBinding3d>,
    #[serde(deserialize_with = "texture")]
    clearcoat_roughness_texture: Option<TextureBinding3d>,
    #[serde(deserialize_with = "texture")]
    clearcoat_normal_texture: Option<TextureBinding3d>,
    #[serde(deserialize_with = "texture")]
    sheen_color_texture: Option<TextureBinding3d>,
    #[serde(deserialize_with = "texture")]
    sheen_roughness_texture: Option<TextureBinding3d>,
    #[serde(deserialize_with = "texture")]
    transmission_texture: Option<TextureBinding3d>,
    #[serde(deserialize_with = "texture")]
    thickness_texture: Option<TextureBinding3d>,
    #[serde(deserialize_with = "texture")]
    subsurface_texture: Option<TextureBinding3d>,
    #[serde(deserialize_with = "texture")]
    anisotropy_texture: Option<TextureBinding3d>,
    #[serde(deserialize_with = "texture")]
    height_texture: Option<TextureBinding3d>,
}

#[derive(Deserialize)]
#[serde(remote = "ShadingModel3d")]
enum ShadingModel {
    Pbr,
    Unlit,
}

#[derive(Deserialize)]
#[serde(remote = "TextureBinding3d", deny_unknown_fields)]
struct Texture {
    #[serde(deserialize_with = "image_product")]
    texture: TextureRef,
    #[serde(default)]
    sampler: SamplerDescriptor,
    #[serde(default, with = "UvSet")]
    uv_set: TextureUvSet,
    #[serde(default, with = "UvTransform")]
    uv_transform: UvTransform2d,
}

fn image_product<'de, D: Deserializer<'de>>(deserializer: D) -> Result<TextureRef, D::Error> {
    AssetProductRef::deserialize(deserializer).map(TextureRef::product)
}

#[derive(Deserialize)]
#[serde(remote = "TextureUvSet")]
enum UvSet {
    Uv0,
    Uv1,
}

#[derive(Deserialize)]
#[serde(
    remote = "UvTransform2d",
    default = "UvTransform2d::default",
    deny_unknown_fields
)]
struct UvTransform {
    offset: Vec2,
    scale: Vec2,
    rotation: f32,
}

fn texture<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<TextureBinding3d>, D::Error> {
    #[derive(Deserialize)]
    #[serde(transparent)]
    struct AuthoredTexture(#[serde(with = "Texture")] TextureBinding3d);

    Option::<AuthoredTexture>::deserialize(deserializer).map(|value| value.map(|entry| entry.0))
}
