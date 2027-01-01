//! CPU-only octahedral impostor products for delivery importers.
use std::collections::{BTreeMap, BTreeSet};

use nara_asset::{
    AssetProductRef, ImportedBundle, ImportedProduct, NpakEntryKind, TextureRef,
    image::{ImageAsset, ImageFormat, SamplerDescriptor},
    model::{
        AlphaMode, CustomShaderBinding3d, CustomShaderTexture3d, Material3dAsset,
        Material3dDescriptor, MeshAsset, TextureBinding3d,
    },
};
use nara_core::{AssetId, Vec4};
use nara_pbr_shader::{
    OctahedralImpostorParameters, Shader3dAssetError, builtin_octahedral_impostor_material,
};
use nara_render_data_3d::{
    IMPOSTOR_BAKER_VERSION, ImpostorSubMesh, OctahedralImpostorBakeConfig,
    OctahedralImpostorFrameMode, OctahedralImpostorManifest, bake_octahedral_impostor,
    build_impostor_billboard_mesh,
};

#[derive(Debug, thiserror::Error)]
pub enum ImpostorCookError {
    #[error("missing source image {0}")]
    MissingImage(AssetProductRef),
    #[error("the impostor baker requires product textures with untransformed UV0")]
    UnsupportedBinding,
    #[error("image format {0:?} lacks channels required for this impostor texture slot")]
    UnsupportedFormat(ImageFormat),
    #[error(transparent)]
    Bake(#[from] nara_render_data_3d::ImpostorBakeError),
    #[error(transparent)]
    Decode(#[from] nara_asset::image::ImageMipLoadError),
    #[error(transparent)]
    Image(#[from] nara_asset::image::ImageAssetCreateError),
    #[error(transparent)]
    Encode(#[from] nara_asset::image::CookedImageError),
    #[error(transparent)]
    Model(#[from] nara_asset::model::CookedModelAssetError),
    #[error(transparent)]
    Material(#[from] nara_asset::model::Material3dAssetError),
    #[error(transparent)]
    Shader(#[from] Shader3dAssetError),
    #[error(transparent)]
    Bundle(#[from] nara_asset::ImportError),
}

/// The primary product is the billboard. Assign it, the material and manifest to the species.
/// Importers can use the digest as a cache version while retaining stable product identities.
pub struct ImpostorProducts {
    pub bundle: ImportedBundle,
    pub manifest: OctahedralImpostorManifest,
    pub material: AssetProductRef,
    pub shader: AssetProductRef,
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

#[derive(Clone, Copy)]
enum TextureSlotKind {
    BaseColor,
    Normal,
    Roughness,
}

fn decode_slot(
    binding: &Option<TextureBinding3d>,
    slot: TextureSlotKind,
    images: &BTreeMap<AssetProductRef, ImageAsset>,
    referenced: &mut BTreeSet<AssetProductRef>,
) -> Result<Option<ImageAsset>, ImpostorCookError> {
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
    let format = image.format();
    match (slot, format) {
        (_, ImageFormat::Bc4) => return Err(ImpostorCookError::UnsupportedFormat(format)),
        (TextureSlotKind::BaseColor | TextureSlotKind::Roughness, ImageFormat::Bc5) => {
            return Err(ImpostorCookError::UnsupportedFormat(format));
        }
        _ => {}
    }
    referenced.insert(key);
    let decoded = image.materialize_base_rgba8()?;
    if matches!(slot, TextureSlotKind::Normal) && format == ImageFormat::Bc5 {
        // BC5 decodes two channels with B=0; reconstruct tangent-space Z so normals never invert.
        let mut rgba = decoded.pixels().to_vec();
        for px in rgba.as_chunks_mut::<4>().0 {
            let x = (f32::from(px[0]) / 255.0) * 2.0 - 1.0;
            let y = (f32::from(px[1]) / 255.0) * 2.0 - 1.0;
            let z = (1.0 - x * x - y * y).max(0.0).sqrt();
            px[2] = ((z * 0.5 + 0.5) * 255.0).round().clamp(0.0, 255.0) as u8;
        }
        return Ok(Some(ImageAsset::new(
            decoded.extent(),
            ImageFormat::Rgba8,
            decoded.color_space(),
            rgba,
        )?));
    }
    Ok(Some(decoded))
}

/// Bake one or more model-space meshes (e.g., trunk + canopy) into a single octahedral impostor.
/// Never generate whole-atlas mips, which would sample adjacent frames across cell boundaries.
pub fn cook_impostor_meshes(
    id: AssetId,
    parts: &[(&MeshAsset, &Material3dAsset)],
    images: &BTreeMap<AssetProductRef, ImageAsset>,
    config: OctahedralImpostorBakeConfig,
) -> Result<ImpostorProducts, ImpostorCookError> {
    let mut referenced = BTreeSet::new();
    let mut decoded_parts = Vec::with_capacity(parts.len());
    for &(mesh, material) in parts {
        let d = material.descriptor();
        let color = decode_slot(
            &d.base_color_texture,
            TextureSlotKind::BaseColor,
            images,
            &mut referenced,
        )?;
        let normal = decode_slot(
            &d.normal_texture,
            TextureSlotKind::Normal,
            images,
            &mut referenced,
        )?;
        let roughness = decode_slot(
            &d.metallic_roughness_texture,
            TextureSlotKind::Roughness,
            images,
            &mut referenced,
        )?;
        decoded_parts.push((mesh, d, color, normal, roughness));
    }
    let submeshes: Vec<_> = decoded_parts
        .iter()
        .map(|(mesh, d, color, normal, roughness)| {
            let c = d.base_color;
            ImpostorSubMesh {
                mesh,
                base_color: Vec4::new(c.r, c.g, c.b, c.a),
                alpha_mode: d.alpha_mode,
                metallic: d.metallic,
                roughness: d.roughness,
                base_color_map: color.as_ref(),
                normal_map: normal.as_ref(),
                roughness_map: roughness.as_ref(),
            }
        })
        .collect();
    let atlas = bake_octahedral_impostor(config, &submeshes)?;
    let mut digest = blake3::Hasher::new_derive_key("nara.cook.impostor.v1");
    digest.update(&IMPOSTOR_BAKER_VERSION.to_le_bytes());
    digest.update(&(parts.len() as u64).to_le_bytes());
    for &(mesh, material) in parts {
        digest.update(blake3::hash(&mesh.encode_cooked()?).as_bytes());
        digest.update(blake3::hash(&material.encode_cooked()?).as_bytes());
    }
    for key in referenced {
        digest.update(&key.to_bytes());
        digest.update(&images[&key].content_hash().as_bytes());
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
    let shader = AssetProductRef::named(id, "impostor/shader").expect("static product name");
    let shader_bytes = builtin_octahedral_impostor_material()?.encode_cooked()?;
    digest.update(blake3::hash(&shader_bytes).as_bytes());
    let parameters = OctahedralImpostorParameters {
        grid_size: atlas.manifest.config.grid_size,
        cell_size: atlas.manifest.config.cell_size,
        gutter_px: atlas.manifest.config.gutter_px,
        full_sphere: atlas.manifest.config.mode == OctahedralImpostorFrameMode::FullOctahedron,
    };
    let binding = CustomShaderBinding3d {
        shader,
        parameters: parameters.parameters(),
        textures: [base_color_alpha, normal_depth_roughness]
            .into_iter()
            .enumerate()
            .map(|(slot, texture)| CustomShaderTexture3d {
                slot: slot as u32,
                texture: TextureRef::product(texture),
                sampler: SamplerDescriptor::LINEAR_CLAMP,
            })
            .collect(),
        interface_digest: None,
    };
    let descriptor = Material3dDescriptor {
        alpha_mode: AlphaMode::Mask { cutoff: 0.5 },
        custom_shader: Some(Box::new(binding)),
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
                vec![shader, base_color_alpha, normal_depth_roughness],
            ),
            ImportedProduct::new(shader, NpakEntryKind::Shader3d, shader_bytes, vec![]),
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
        shader,
        base_color_alpha,
        normal_depth_roughness,
        digest: *digest.finalize().as_bytes(),
    })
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
    cook_impostor_meshes(id, &[(mesh, material)], images, config)
}
