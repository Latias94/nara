//! CPU-only octahedral impostor products for delivery importers.
use std::collections::BTreeMap;

use nara_asset::{
    AssetProductRef, ImportedBundle, ImportedProduct, NpakEntryKind, TextureRef,
    image::ImageAsset,
    model::{AlphaMode, Material3dAsset, Material3dDescriptor, MeshAsset, TextureBinding3d},
};
use nara_core::{AssetId, Vec4};
use nara_render_data_3d::{
    IMPOSTOR_BAKER_VERSION, ImpostorSubMesh, OctahedralImpostorBakeConfig,
    OctahedralImpostorManifest, bake_octahedral_impostor, build_impostor_billboard_mesh,
};

#[derive(Debug, thiserror::Error)]
pub enum ImpostorCookError {
    #[error("missing source image {0}")]
    MissingImage(AssetProductRef),
    #[error("the impostor baker requires product textures with untransformed UV0")]
    UnsupportedBinding,
    #[error(transparent)]
    Bake(#[from] nara_render_data_3d::ImpostorBakeError),
    #[error(transparent)]
    Decode(#[from] nara_asset::image::ImageMipLoadError),
    #[error(transparent)]
    Encode(#[from] nara_asset::image::CookedImageError),
    #[error(transparent)]
    Model(#[from] nara_asset::model::CookedModelAssetError),
    #[error(transparent)]
    Material(#[from] nara_asset::model::Material3dAssetError),
    #[error(transparent)]
    Bundle(#[from] nara_asset::ImportError),
}

/// The primary product is the billboard. Assign it, the material and manifest to the species.
/// Importers can use the digest as a cache version while retaining stable product identities.
pub struct ImpostorProducts {
    pub bundle: ImportedBundle,
    pub manifest: OctahedralImpostorManifest,
    pub material: AssetProductRef,
    pub base_color_alpha: AssetProductRef,
    pub normal_depth_roughness: AssetProductRef,
    pub digest: [u8; 32],
}

fn image_refs(id: AssetId) -> [AssetProductRef; 2] {
    [
        "impostor/base_color_alpha",
        "impostor/normal_depth_roughness",
    ]
    .map(|name| AssetProductRef::named(id, name).expect("static product name"))
}

pub(super) fn is_atlas(reference: AssetProductRef) -> bool {
    !reference.is_primary() && image_refs(reference.source_id()).contains(&reference)
}

/// Bake one model-space mesh. The material's color and normal slots carry the straight
/// color/coverage and packed normal/depth/roughness atlases respectively. Never generate
/// whole-atlas mips, which would sample adjacent frames across cell boundaries.
pub fn cook_impostor(
    id: AssetId,
    mesh: &MeshAsset,
    material: &Material3dAsset,
    images: &BTreeMap<AssetProductRef, ImageAsset>,
    config: OctahedralImpostorBakeConfig,
) -> Result<ImpostorProducts, ImpostorCookError> {
    let d = material.descriptor();
    let decode = |binding: &Option<TextureBinding3d>| -> Result<_, ImpostorCookError> {
        let Some(binding) = binding else {
            return Ok(None);
        };
        if binding.uv_set != Default::default() || binding.uv_transform != Default::default() {
            return Err(ImpostorCookError::UnsupportedBinding);
        }
        let key = binding
            .texture
            .product_ref()
            .ok_or(ImpostorCookError::UnsupportedBinding)?;
        let image = images
            .get(&key)
            .ok_or(ImpostorCookError::MissingImage(key))?;
        Ok(Some(image.materialize_base_rgba8()?))
    };
    let color = decode(&d.base_color_texture)?;
    let normal = decode(&d.normal_texture)?;
    let roughness = decode(&d.metallic_roughness_texture)?;
    let c = d.base_color;
    let atlas = bake_octahedral_impostor(
        config,
        &[ImpostorSubMesh {
            mesh,
            base_color: Vec4::new(c.r, c.g, c.b, c.a),
            alpha_mode: d.alpha_mode,
            metallic: d.metallic,
            roughness: d.roughness,
            base_color_map: color.as_ref(),
            normal_map: normal.as_ref(),
            roughness_map: roughness.as_ref(),
        }],
    )?;
    let mut digest = blake3::Hasher::new_derive_key("nara.cook.impostor.v1");
    digest.update(&IMPOSTOR_BAKER_VERSION.to_le_bytes());
    digest.update(blake3::hash(&mesh.encode_cooked()?).as_bytes());
    digest.update(blake3::hash(&material.encode_cooked()?).as_bytes());
    for (key, image) in images {
        digest.update(&key.to_bytes());
        digest.update(&image.content_hash().as_bytes());
    }
    // Includes the complete config, sphere and both mip chains.
    digest.update(&atlas.content_digest());
    let billboard = build_impostor_billboard_mesh(&atlas.manifest)?;
    let mesh_bytes = billboard
        .0
        .inline_asset()
        .expect("billboard builder returns geometry")
        .encode_cooked()?;
    let [base_color_alpha, normal_depth_roughness] = image_refs(id);
    let material = AssetProductRef::named(id, "impostor/material").expect("static product name");
    let descriptor = Material3dDescriptor {
        base_color_texture: TextureRef::product(base_color_alpha).into(),
        normal_texture: TextureRef::product(normal_depth_roughness).into(),
        alpha_mode: AlphaMode::Mask { cutoff: 0.5 },
        ..Default::default()
    };
    let bundle = ImportedBundle::new(
        ImportedProduct::new(
            AssetProductRef::primary(id),
            NpakEntryKind::Mesh,
            mesh_bytes,
            vec![],
        ),
        vec![
            ImportedProduct::new(
                material,
                NpakEntryKind::Material3d,
                Material3dAsset::new(descriptor)?.encode_cooked()?,
                vec![base_color_alpha, normal_depth_roughness],
            ),
            ImportedProduct::new(
                base_color_alpha,
                NpakEntryKind::Image,
                atlas.base_color_alpha.encode_cooked()?,
                vec![],
            ),
            ImportedProduct::new(
                normal_depth_roughness,
                NpakEntryKind::Image,
                atlas.normal_depth_roughness.encode_cooked()?,
                vec![],
            ),
        ],
    )?;
    Ok(ImpostorProducts {
        bundle,
        manifest: atlas.manifest,
        material,
        base_color_alpha,
        normal_depth_roughness,
        digest: *digest.finalize().as_bytes(),
    })
}
