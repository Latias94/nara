use std::{
    collections::{BTreeMap, HashMap, HashSet},
    error::Error,
};

use baozi::{
    Scene,
    formats::gltf::material_source_index,
    scene::{
        AlphaMode, AttributeDomain, BlendMode, ColorChannel, ColorInterpretation, Material,
        MaterialId, MeshId, MipmapFilter, PbrMetallicRoughness, Primitive, Sampler, ShadingModel,
        TexelFilter, TextureAddressMode, TextureBinding, TextureBlendOp,
        TextureChannelSwizzle as Swizzle, TextureRole, ToonFactors, ToonOutlineWidthMode,
    },
};
use nara_asset::{
    AssetProductRef, ImportContext, ImportError, ImportedProduct, NpakEntryKind,
    image::{AddressMode, FilterMode, ImageColorSpace, MipmapFilterMode, SamplerDescriptor},
    model::{
        AlphaMode as NaraAlphaMode, MTOON_RENDER_QUEUE_OFFSET_MAX, MTOON_RENDER_QUEUE_OFFSET_MIN,
        MToonDescriptor, MToonOutlineWidthMode as NaraMToonOutlineWidthMode, Material3dAsset,
        Material3dDescriptor, ShadingModel3d, TextureBinding3d, TextureUvSet, UvTransform2d,
    },
};
use nara_core::{Color, LinearRgb, Vec2};

use super::{BaoziImportSettings, ModelImportWarning, settings::is_slot_label};

pub(crate) mod images;
#[cfg(test)]
mod tests;

use images::ImageProfile;

#[derive(Debug, Default)]
pub(super) struct EncodedAppearance {
    pub slot_by_material: HashMap<MaterialId, String>,
    pub materials: HashMap<(MeshId, usize), AssetProductRef>,
    pub material_slots: BTreeMap<String, AssetProductRef>,
    pub texture_slots: BTreeMap<String, AssetProductRef>,
}

#[cfg(test)]
pub(super) fn encode(
    scene: &Scene,
    format: &str,
    ctx: &ImportContext<'_>,
    settings: &BaoziImportSettings,
    products: &mut Vec<ImportedProduct>,
    warnings: &mut Vec<ModelImportWarning>,
) -> Result<EncodedAppearance, ImportError> {
    encode_with_ordinals(
        scene,
        format,
        ctx,
        settings,
        &HashMap::new(),
        products,
        warnings,
    )
}

type PrimitiveUses = HashMap<MaterialId, Vec<(MeshId, usize)>>;
pub(crate) struct ImagePlan<'a> {
    pub(crate) images: images::Images<'a>,
    used_primitives: PrimitiveUses,
    name_counts: HashMap<&'a str, usize>,
}
/// Plan all emitted materials (including uninstantiated source materials). Only
/// instantiated slots are replaceable. The encoder may only resolve planned keys.
pub(crate) fn image_plan<'a>(
    scene: &'a Scene,
    format: &str,
    ctx: &ImportContext<'_>,
    settings: &BaoziImportSettings,
) -> Result<ImagePlan<'a>, ImportError> {
    let mut images = images::Images::new(scene, format);
    let mut used_primitives = HashMap::<MaterialId, Vec<_>>::new();
    let used_meshes: HashSet<_> = scene
        .mesh_instances
        .iter()
        .map(|instance| instance.mesh)
        .collect();
    for (mesh, source) in scene
        .meshes_iter()
        .filter(|(mesh, _)| used_meshes.contains(mesh))
    {
        for (index, primitive) in source.primitives.iter().enumerate() {
            if let Some(material) = primitive.material {
                used_primitives
                    .entry(material)
                    .or_default()
                    .push((mesh, index));
            }
        }
    }
    let name_counts = material_name_counts(scene, format);
    for (id, material) in scene.materials_iter() {
        let source = material_source_index(scene, id);
        let key = material_key(format, source, material.name.as_deref(), &name_counts);
        let uses = used_primitives.get(&id).map_or(&[][..], Vec::as_slice);
        if !uses.is_empty()
            && settings
                .material_overrides
                .contains_key(&material_slot_key(&key, source))
        {
            continue;
        }
        for binding in &material.bindings {
            if crate::preflight::extension_for_role(binding.role).is_some()
                && !(binding.role == TextureRole::IridescenceThickness
                    && material.iridescence.is_none())
            {
                continue;
            }
            let (space, _, _) = texture_options(binding).map_err(|e| {
                material_error(
                    material,
                    source.map_or(id.index(), |i| i as usize),
                    format!("{:?} texture: {e}", binding.role),
                )
            })?;
            let plan = VariantPlan::new(material, format, binding.role, space);
            let profiles = std::iter::once(plan.base).chain(
                uses.iter()
                    .filter_map(|&(mesh, p)| plan.variant(&scene[mesh].primitives[p])),
            );
            for profile in profiles {
                images.request(
                    scene,
                    format,
                    ctx,
                    scene[binding.texture].image,
                    profile,
                    &settings.texture_overrides,
                )?;
            }
        }
    }
    Ok(ImagePlan {
        images,
        used_primitives,
        name_counts,
    })
}
pub(super) fn encode_with_ordinals(
    scene: &Scene,
    format: &str,
    ctx: &ImportContext<'_>,
    settings: &BaoziImportSettings,
    split_mesh_ordinals: &HashMap<MeshId, u32>,
    products: &mut Vec<ImportedProduct>,
    warnings: &mut Vec<ModelImportWarning>,
) -> Result<EncodedAppearance, ImportError> {
    let mut materials = HashMap::new();
    let mut staged = Vec::with_capacity(scene.materials.len());
    let ImagePlan {
        images,
        used_primitives,
        name_counts,
    } = image_plan(scene, format, ctx, settings)?;
    let mut material_slots = BTreeMap::new();
    let mut slot_by_material = HashMap::new();
    let mut replaced = HashSet::new();
    for (id, material) in scene.materials_iter() {
        let source_index = material_source_index(scene, id);
        let index = source_index.map_or(id.index(), |source| source as usize);
        let key = material_key(format, source_index, material.name.as_deref(), &name_counts);
        let embedded = ctx.named_subproduct(&key)?;
        let slot = material_slot_key(&key, source_index);
        let primitives = used_primitives.get(&id).map_or(&[][..], Vec::as_slice);
        let is_slot = !primitives.is_empty();
        let target = if is_slot {
            slot_by_material.insert(id, slot.clone());
            settings.material_overrides.get(&slot).copied()
        } else {
            None
        };
        let reference = target.unwrap_or(embedded);
        if let ("gltf", Some(ordinal), Some(name)) = (format, source_index, material.name.as_ref())
            && let Some(&count @ 2..) = name_counts.get(name.as_str())
        {
            warnings.push(ModelImportWarning::DuplicateMaterialName {
                name: name.clone(),
                count,
                ordinal,
                product: target.is_none().then_some(embedded),
            });
        }
        materials.extend(primitives.iter().map(|&primitive| (primitive, reference)));
        if target.is_some() {
            material_slots.insert(slot, reference);
            replaced.insert(id);
            continue;
        }
        let mut descriptor = material_descriptor(material, format)
            .map_err(|reason| material_error(material, index, reason))?;
        let mut emission_strength = 1.0;
        let mut variants = Vec::new();
        for binding in &material.bindings {
            use TextureRole::*;
            let role = binding.role;
            let texture_error =
                |reason| material_error(material, index, format!("{role:?} texture: {reason}"));
            let (color_space, uv_set, uv_transform) =
                texture_options(binding).map_err(texture_error)?;
            let plan = VariantPlan::new(material, format, role, color_space);
            let mut mask_profiles = BTreeMap::<_, Vec<_>>::new();
            for &(mesh, index) in primitives {
                if let Some(profile) = plan.variant(&scene[mesh].primitives[index]) {
                    mask_profiles
                        .entry(profile)
                        .or_default()
                        .push((mesh, index));
                }
            }
            let profile = plan.base;
            let slot = match role {
                BaseColor | Diffuse => &mut descriptor.base_color_texture,
                MetallicRoughness => &mut descriptor.metallic_roughness_texture,
                Normal => {
                    descriptor.normal_scale = binding.strength;
                    &mut descriptor.normal_texture
                }
                Occlusion => {
                    descriptor.occlusion_strength = binding.strength;
                    &mut descriptor.occlusion_texture
                }
                Emissive => {
                    emission_strength = binding.strength;
                    &mut descriptor.emissive_texture
                }
                Clearcoat => &mut descriptor.clearcoat_texture,
                ClearcoatRoughness => &mut descriptor.clearcoat_roughness_texture,
                ClearcoatNormal => {
                    descriptor.clearcoat_normal_scale = binding.strength;
                    &mut descriptor.clearcoat_normal_texture
                }
                SheenColor => &mut descriptor.sheen_color_texture,
                SheenRoughness => &mut descriptor.sheen_roughness_texture,
                Transmission => &mut descriptor.transmission_texture,
                Thickness => &mut descriptor.thickness_texture,
                // Restored by the glTF extension adapter after loading the red-channel mask.
                IridescenceThickness => &mut descriptor.subsurface_texture,
                Anisotropy => &mut descriptor.anisotropy_texture,
                Height | Displacement => {
                    descriptor.height_scale = binding.strength;
                    &mut descriptor.height_texture
                }
                ShadeColor => {
                    &mut descriptor
                        .mtoon
                        .as_deref_mut()
                        .ok_or_else(|| {
                            texture_error("MToon texture role requires an MToon material")
                        })?
                        .shade_color_texture
                }
                ShadingShift => {
                    let mtoon = descriptor.mtoon.as_deref_mut().ok_or_else(|| {
                        texture_error("MToon texture role requires an MToon material")
                    })?;
                    mtoon.shading_shift_scale = binding.strength;
                    &mut mtoon.shading_shift_texture
                }
                Matcap => {
                    &mut descriptor
                        .mtoon
                        .as_deref_mut()
                        .ok_or_else(|| {
                            texture_error("MToon texture role requires an MToon material")
                        })?
                        .matcap_texture
                }
                Rim => {
                    &mut descriptor
                        .mtoon
                        .as_deref_mut()
                        .ok_or_else(|| {
                            texture_error("MToon texture role requires an MToon material")
                        })?
                        .rim_texture
                }
                OutlineWidth => {
                    &mut descriptor
                        .mtoon
                        .as_deref_mut()
                        .ok_or_else(|| {
                            texture_error("MToon texture role requires an MToon material")
                        })?
                        .outline_width_texture
                }
                UvAnimationMask => {
                    &mut descriptor
                        .mtoon
                        .as_deref_mut()
                        .ok_or_else(|| {
                            texture_error("MToon texture role requires an MToon material")
                        })?
                        .uv_animation_mask_texture
                }
                _ => return Err(texture_error("unsupported texture role")),
            };
            if slot.is_some() {
                return Err(texture_error(
                    "multiple layers for this role are unsupported",
                ));
            }
            let texture = &scene[binding.texture];
            let source = &scene[texture.image];
            let image = images.resolve(scene, format, texture.image, profile)?;
            if image.source_id() == ctx.source_id()
                && matches!(source.data, baozi::scene::ImageData::External { .. })
                && role == Diffuse
            {
                return Err(material_error(
                    material,
                    index,
                    "declared map_Kd image is unavailable",
                ));
            }
            let sampler = texture.sampler.map(|id| &scene[id]);
            *slot = Some(TextureBinding3d {
                texture: image.into(),
                sampler: sampler_descriptor(sampler).map_err(texture_error)?,
                uv_set,
                uv_transform,
            });

            if !mask_profiles.is_empty() {
                for (profile, primitives) in mask_profiles {
                    let profile_image = images.resolve(scene, format, texture.image, profile)?;
                    let variant = if profile_image == image {
                        reference
                    } else {
                        let variant =
                            ctx.named_subproduct(&format!("material:variant:{profile}:{key}"))?;
                        variants.push((variant, profile_image));
                        variant
                    };
                    materials.extend(primitives.into_iter().map(|primitive| (primitive, variant)));
                }
            }
        }
        descriptor.emissive = emissive(material, emission_strength)
            .map_err(|reason| material_error(material, index, reason))?;
        let colored: Vec<_> = primitives
            .iter()
            .copied()
            .filter(|&(mesh, primitive)| {
                vertex_color(&scene[mesh].primitives[primitive], format).is_some()
            })
            .collect();
        let color_usage: HashSet<_> = colored
            .iter()
            .map(|primitive| materials[primitive])
            .collect();
        let encode_product = |reference, descriptor| {
            let asset = Material3dAsset::new(descriptor)
                .map_err(|error| material_error(material, index, error))?;
            let mut dependencies: Vec<_> = asset
                .dependencies()
                .map(|(reference, _)| reference)
                .collect();
            dependencies.sort_unstable();
            dependencies.dedup();
            Ok::<_, ImportError>(ImportedProduct::new(
                reference,
                NpakEntryKind::Material3d,
                asset.encode_cooked().map_err(ImportError::adapter)?,
                dependencies,
            ))
        };
        let mut color_variants = HashMap::new();
        for (reference, image) in std::iter::once((reference, None)).chain(
            variants
                .into_iter()
                .map(|(reference, image)| (reference, Some(image))),
        ) {
            let mut variant = descriptor.clone();
            if let (Some(texture), Some(image)) = (&mut variant.base_color_texture, image) {
                texture.texture = image.into();
            }
            if color_usage.contains(&reference) {
                let colored_ref =
                    ctx.named_subproduct(&format!("material:vertex-colors:{reference}"))?;
                color_variants.insert(reference, colored_ref);
                staged.push(encode_product(
                    colored_ref,
                    Material3dDescriptor {
                        use_vertex_colors: true,
                        ..variant.clone()
                    },
                )?);
            }
            staged.push(encode_product(reference, variant)?);
        }
        for primitive in colored {
            if let Some(&variant) = color_variants.get(&materials[&primitive]) {
                materials.insert(primitive, variant);
            }
        }
        if is_slot {
            let effective = primitives.iter().map(|primitive| materials[primitive]);
            let preferred = effective
                .clone()
                .find(|&product| product == embedded)
                .or_else(|| {
                    let colored = color_variants.get(&embedded)?;
                    effective.clone().find(|product| product == colored)
                })
                .or_else(|| effective.min());
            if let Some(preferred) = preferred {
                material_slots.insert(slot, preferred);
            }
        }
    }
    validate_uv_sets(scene, &replaced, split_mesh_ordinals, warnings)?;
    warnings.extend(
        settings
            .material_overrides
            .keys()
            .filter(|slot| !material_slots.contains_key(*slot))
            .map(|slot| ModelImportWarning::UnusedMaterialOverride { slot: slot.clone() }),
    );
    warnings.extend(
        settings
            .texture_overrides
            .keys()
            .filter(|slot| !images.uses_slot(slot))
            .map(|slot| ModelImportWarning::UnusedTextureOverride { slot: slot.clone() }),
    );
    let texture_slots = images.encode(format, &mut staged)?;
    products.extend(staged);
    Ok(EncodedAppearance {
        slot_by_material,
        materials,
        material_slots,
        texture_slots,
    })
}

pub(super) fn material_name_counts<'a>(scene: &'a Scene, format: &str) -> HashMap<&'a str, usize> {
    if format != "gltf" {
        return HashMap::new();
    }
    super::name_counts(scene.materials_iter().filter_map(|(id, material)| {
        material_source_index(scene, id).and(material.name.as_deref())
    }))
}

pub(crate) fn material_key(
    format: &str,
    source: Option<u32>,
    name: Option<&str>,
    names: &HashMap<&str, usize>,
) -> String {
    match (format, source) {
        ("gltf", Some(index)) => gltf_material_key(index, name, names),
        ("obj", _) => name.map_or_else(
            || "material:obj-default:default".into(),
            |name| format!("material:obj:{name}"),
        ),
        _ => format!("material:{format}:default"),
    }
}

/// All uses retain the base material, even if every primitive needs a variant.
pub(crate) struct VariantPlan<'a> {
    format: &'a str,
    role: TextureRole,
    space: ImageColorSpace,
    descriptor: Material3dDescriptor,
    pub base: ImageProfile,
}
impl<'a> VariantPlan<'a> {
    pub(crate) fn new(
        material: &Material,
        format: &'a str,
        role: TextureRole,
        space: ImageColorSpace,
    ) -> Self {
        let mut descriptor = Material3dDescriptor::default();
        if let AlphaMode::Mask { cutoff } = material.alpha_mode {
            descriptor.alpha_mode = NaraAlphaMode::Mask { cutoff };
            if let Some(pbr) = material.pbr_metallic_roughness {
                descriptor.base_color.a = pbr.base_color[3];
            }
        }
        let base = ImageProfile::for_binding(role, space, format, &descriptor, 1.);
        Self {
            format,
            role,
            space,
            descriptor,
            base,
        }
    }
    pub(crate) fn variant(&self, primitive: &Primitive) -> Option<ImageProfile> {
        if !matches!(self.base, ImageProfile::AlphaCoverage { cutoff: 1.. }) {
            return None;
        }
        let alpha = constant_vertex_alpha(primitive, self.format).filter(|&a| a < 1.)?;
        let profile =
            ImageProfile::for_binding(self.role, self.space, self.format, &self.descriptor, alpha);
        (profile != self.base).then_some(profile)
    }
}
pub(super) fn gltf_material_key(
    ordinal: u32,
    name: Option<&str>,
    name_counts: &HashMap<&str, usize>,
) -> String {
    name.filter(|name| name_counts.get(name) == Some(&1))
        .map_or_else(
            || format!("material:gltf:{ordinal}"),
            |name| format!("material:name:{name}"),
        )
}

pub(super) fn material_slot_key(key: &str, source_index: Option<u32>) -> String {
    match (source_index, key.strip_prefix("material:name:")) {
        (Some(ordinal), Some(name)) if !is_slot_label(name) => format!("material:gltf:{ordinal}"),
        _ => key.to_owned(),
    }
}

pub(super) fn vertex_color<'a>(primitive: &'a Primitive, format: &str) -> Option<&'a ColorChannel> {
    if format == "gltf" {
        primitive
            .colors
            .iter()
            .find(|color| color.name.as_deref() == Some("COLOR_0"))
    } else {
        primitive.primary_color()
    }
}

pub(super) fn prepare_vertex_color_materials(scene: &mut Scene, format: &str) {
    let needs_default = |primitive: &Primitive| {
        primitive.material.is_none() && vertex_color(primitive, format).is_some()
    };
    let mut colors = scene
        .meshes
        .iter()
        .flat_map(|mesh| &mesh.primitives)
        .filter(|primitive| needs_default(primitive))
        .filter_map(|primitive| vertex_color(primitive, format))
        .peekable();
    if colors.peek().is_none() {
        return;
    }
    let mut material = Material::pbr_metallic_roughness(PbrMetallicRoughness {
        metallic: 0.0,
        ..Default::default()
    });
    if colors.any(|color| color.values.iter().any(|rgba| rgba[3] < 1.0)) {
        material.alpha_mode = AlphaMode::Blend(BlendMode::Alpha);
    }
    let id = scene.add_material(material);
    for primitive in scene
        .meshes
        .iter_mut()
        .flat_map(|mesh| &mut mesh.primitives)
    {
        if needs_default(primitive) {
            primitive.material = Some(id);
        }
    }
}

fn constant_vertex_alpha(primitive: &Primitive, format: &str) -> Option<f32> {
    let color = vertex_color(primitive, format)?;
    // Indexed primitives can share one accessor while drawing different subsets of vertices.
    let corners = 0..primitive.corner_count();
    let mut alphas = corners.map(|corner| {
        let row = match color.domain {
            AttributeDomain::Vertex => primitive.vertex_index(corner),
            AttributeDomain::Corner => corner,
            _ => return None,
        };
        color.values.get(row).map(|rgba| rgba[3])
    });
    let alpha = alphas.next()??;
    alphas.all(|value| value == Some(alpha)).then_some(alpha)
}

fn material_descriptor(
    material: &Material,
    format: &str,
) -> Result<Material3dDescriptor, MaterialIssue> {
    for (present, extension) in [
        (
            material.pbr_specular_glossiness.is_some(),
            "KHR_materials_pbrSpecularGlossiness",
        ),
        (material.dispersion.is_some(), "KHR_materials_dispersion"),
        (
            material.diffuse_transmission.is_some(),
            "KHR_materials_diffuse_transmission",
        ),
        (material.specular.is_some(), "KHR_materials_specular"),
        (material.iridescence.is_some(), "KHR_materials_iridescence"),
    ] {
        if present {
            return Err(MaterialIssue::UnsupportedExtension(extension));
        }
    }
    let is_mtoon = material.shading_model == ShadingModel::Toon || material.toon.is_some();
    let (base_color, metallic, roughness) = if is_mtoon {
        let pbr = material.pbr_metallic_roughness.unwrap_or_default();
        (pbr.base_color, pbr.metallic, pbr.roughness)
    } else {
        match material.shading_model {
            ShadingModel::PbrMetallicRoughness | ShadingModel::Unlit => {
                let pbr = material
                    .pbr_metallic_roughness
                    .ok_or(MaterialIssue::Invalid("missing metallic-roughness factors"))?;
                (pbr.base_color, pbr.metallic, pbr.roughness)
            }
            ShadingModel::LegacyPhong => {
                let legacy = material
                    .legacy
                    .ok_or(MaterialIssue::Invalid("missing OBJ Phong factors"))?;
                let [r, g, b] = legacy.diffuse;
                ([r, g, b, legacy.opacity], 0.0, 1.0)
            }
            _ => return Err(MaterialIssue::Invalid("unsupported shading model")),
        }
    };
    let alpha_mode = match material.alpha_mode {
        AlphaMode::Opaque => NaraAlphaMode::Opaque,
        AlphaMode::Mask { cutoff } => NaraAlphaMode::Mask { cutoff },
        AlphaMode::Blend(BlendMode::Alpha) => {
            NaraAlphaMode::Blend(nara_asset::BlendMode::Premultiplied)
        }
        _ => return Err(MaterialIssue::Invalid("unsupported alpha mode")),
    };
    let [r, g, b, a] = base_color;
    let mut descriptor = Material3dDescriptor {
        base_color: Color::rgba(r, g, b, a),
        metallic,
        roughness,
        alpha_mode,
        double_sided: material.double_sided,
        shading_model: if is_mtoon {
            ShadingModel3d::MToon
        } else if material.shading_model == ShadingModel::Unlit {
            ShadingModel3d::Unlit
        } else {
            ShadingModel3d::Pbr
        },
        mtoon: is_mtoon.then(|| Box::new(mtoon_descriptor(material.toon.unwrap_or_default()))),
        ..Default::default()
    };
    if let Some(clearcoat) = material.clearcoat {
        descriptor.clearcoat_factor = clearcoat.factor;
        descriptor.clearcoat_roughness = clearcoat.roughness;
    }
    if let Some(sheen) = material.sheen {
        descriptor.sheen_color = sheen.color.into();
        descriptor.sheen_roughness = sheen.roughness;
    }
    if let Some(transmission) = material.transmission {
        descriptor.transmission_factor = transmission.factor;
    }
    if format == "gltf" {
        descriptor.ior = material.ior.unwrap_or(1.5);
    }
    if let Some(volume) = material.volume {
        descriptor.thickness_factor = volume.thickness;
        descriptor.attenuation_distance = volume.attenuation_distance.unwrap_or(f32::INFINITY);
        descriptor.attenuation_color = volume.attenuation_color.into();
    }
    if let Some(anisotropy) = material.anisotropy {
        descriptor.anisotropy_strength = anisotropy.strength;
        descriptor.anisotropy_rotation = anisotropy.rotation;
    }
    super::gltf_displacement::apply_subsurface(material, &mut descriptor);
    Ok(descriptor)
}

fn mtoon_descriptor(toon: ToonFactors) -> MToonDescriptor {
    let outline_width_mode = match toon.outline_width_mode {
        ToonOutlineWidthMode::WorldCoordinates => NaraMToonOutlineWidthMode::WorldCoordinates,
        ToonOutlineWidthMode::ScreenCoordinates => NaraMToonOutlineWidthMode::ScreenCoordinates,
        _ => NaraMToonOutlineWidthMode::None,
    };
    MToonDescriptor {
        shade_color: toon.shade_color.into(),
        shading_shift: toon.shading_shift,
        shading_shift_scale: 1.0,
        shading_toony: toon.shading_toony,
        gi_equalization: toon.gi_equalization,
        matcap_color: toon.matcap_color.into(),
        parametric_rim_color: toon.rim_color.into(),
        parametric_rim_fresnel_power: toon.rim_fresnel_power,
        parametric_rim_lift: toon.rim_lift,
        rim_lighting_mix: toon.rim_lighting_mix,
        outline_width_mode,
        outline_width_factor: toon.outline_width,
        outline_color: toon.outline_color.into(),
        outline_lighting_mix: toon.outline_lighting_mix,
        uv_animation_scroll_x_speed: toon.uv_animation_scroll_x,
        uv_animation_scroll_y_speed: toon.uv_animation_scroll_y,
        uv_animation_rotation_speed: toon.uv_animation_rotation,
        transparent_with_z_write: toon.transparent_with_z_write,
        render_queue_offset: toon.render_queue_offset.clamp(
            i32::from(MTOON_RENDER_QUEUE_OFFSET_MIN),
            i32::from(MTOON_RENDER_QUEUE_OFFSET_MAX),
        ) as i8,
        ..MToonDescriptor::default()
    }
}

fn emissive(material: &Material, texture_strength: f32) -> Result<LinearRgb, &'static str> {
    let strength = f64::from(material.emissive_strength) * f64::from(texture_strength);
    let narrowed = material
        .emissive
        .map(|value| (f64::from(value) * strength) as f32);
    if narrowed.iter().any(|value| !value.is_finite()) {
        return Err("effective emissive factor exceeds the f32 range");
    }
    Ok(narrowed.into())
}

pub(crate) fn texture_options(
    binding: &TextureBinding,
) -> Result<(ImageColorSpace, TextureUvSet, UvTransform2d), &'static str> {
    use TextureRole::*;
    let swizzle_ok = match binding.role {
        BaseColor | Diffuse => binding.swizzle == Swizzle::RGBA,
        MetallicRoughness => binding.swizzle == Swizzle::BLUE_GREEN,
        Normal | Emissive | ClearcoatNormal | SheenColor | Anisotropy | ShadeColor | Matcap
        | Rim => binding.swizzle == Swizzle::RGB,
        Occlusion | Clearcoat | Transmission | Height | Displacement | IridescenceThickness
        | ShadingShift => binding.swizzle == Swizzle::RED,
        ClearcoatRoughness | Thickness => binding.swizzle == Swizzle::GREEN,
        OutlineWidth => binding.swizzle == Swizzle::GREEN,
        UvAnimationMask => binding.swizzle == Swizzle::BLUE,
        SheenRoughness => binding.swizzle == Swizzle::ALPHA,
        _ => return Err("unsupported role"),
    };
    if !swizzle_ok {
        return Err("unsupported channel mapping");
    }
    if binding.blend_op != TextureBlendOp::Replace {
        return Err("unsupported blend operation");
    }
    if !matches!(
        binding.role,
        Normal | Occlusion | Emissive | ClearcoatNormal | Height | Displacement | ShadingShift
    ) && binding.strength != 1.0
    {
        return Err("texture strength must be one for this role");
    }
    let uv_set = if binding.role == Matcap {
        // MatCap samples view-space normals rather than mesh UVs; ignore any authored texCoord.
        TextureUvSet::Uv0
    } else {
        match binding.uv_set {
            0 => TextureUvSet::Uv0,
            1 => TextureUvSet::Uv1,
            _ => return Err("only UV sets 0 and 1 are supported"),
        }
    };
    let color = match binding.color_interpretation {
        ColorInterpretation::SrgbColor => ImageColorSpace::Srgb,
        ColorInterpretation::LinearColor | ColorInterpretation::Data => ImageColorSpace::Linear,
        _ => return Err("unsupported texture color interpretation"),
    };
    Ok((color, uv_set, uv_transform_from_baozi(binding.transform)))
}

pub(crate) fn uv_transform_from_baozi(transform: baozi::scene::TextureTransform) -> UvTransform2d {
    let [sx, sy] = transform.scale.to_array().map(f64::from);
    let [px, py] = transform.pivot.to_array().map(f64::from);
    let [ox, oy] = transform.offset.to_array().map(f64::from);
    let (sin, cos) = f64::from(transform.rotation).sin_cos();
    // Fold (I - R * S) * pivot into the offset using Nara's top-left UV rotation.
    let offset = Vec2::new(
        (ox + (1.0 - cos * sx) * px - sin * sy * py) as f32,
        (oy + sin * sx * px + (1.0 - cos * sy) * py) as f32,
    );
    UvTransform2d {
        offset,
        scale: Vec2::from_array(transform.scale.to_array()),
        rotation: transform.rotation,
    }
}

fn sampler_descriptor(sampler: Option<&Sampler>) -> Result<SamplerDescriptor, &'static str> {
    let default = Sampler::default();
    let sampler = sampler.unwrap_or(&default);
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
    };
    let mipmap_filter = match sampler.mipmap {
        MipmapFilter::None => MipmapFilterMode::BaseOnly,
        MipmapFilter::Nearest => MipmapFilterMode::Nearest,
        MipmapFilter::Linear => MipmapFilterMode::Linear,
        _ => return Err("unsupported mipmap filter"),
    };
    Ok(SamplerDescriptor {
        min_filter: filter(sampler.minification)?,
        mag_filter: filter(sampler.magnification)?,
        mipmap_filter,
        address_mode_u: address(sampler.address_u)?,
        address_mode_v: address(sampler.address_v)?,
        ..SamplerDescriptor::LINEAR_CLAMP
    })
}

fn validate_uv_sets(
    scene: &Scene,
    replaced: &HashSet<MaterialId>,
    split_mesh_ordinals: &HashMap<MeshId, u32>,
    warnings: &mut Vec<ModelImportWarning>,
) -> Result<(), ImportError> {
    let mut emitted = HashSet::new();
    for (mesh_index, mesh) in scene.meshes_iter() {
        let mesh_ordinal = mesh
            .source_index
            .or_else(|| split_mesh_ordinals.get(&mesh_index).copied())
            .map_or(mesh_index.index(), |index| index as usize);
        for (primitive_index, primitive) in mesh.primitives.iter().enumerate() {
            if !primitive.material_variants.is_empty() {
                return Err(ImportError::adapter(MaterialIssue::UnsupportedExtension(
                    "KHR_materials_variants",
                )));
            }
            let Some(material) = primitive.material else {
                continue;
            };
            if replaced.contains(&material) {
                continue;
            }
            let mut missing = std::collections::BTreeSet::new();
            for binding in &scene[material].bindings {
                if binding.role == TextureRole::Matcap {
                    continue;
                }
                let set = binding.uv_set;
                if primitive
                    .texcoord(set)
                    .is_none_or(|channel| channel.values.is_empty())
                {
                    missing.insert(set);
                }
            }
            for expected_set in missing {
                if emitted.insert((mesh_ordinal, primitive_index, expected_set)) {
                    warnings.push(ModelImportWarning::MissingTexcoordAttribute {
                        mesh_ordinal,
                        primitive: primitive_index,
                        expected_set,
                    });
                }
            }
        }
    }
    Ok(())
}

#[derive(Debug, thiserror::Error)]
enum MaterialIssue {
    #[error("{0} is unsupported")]
    UnsupportedExtension(&'static str),
    #[error("{0}")]
    Invalid(&'static str),
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct ConversionError(String);

#[derive(Debug, thiserror::Error)]
#[error("material {index} ({name:?}): {source}")]
struct MaterialConversionError {
    index: usize,
    name: String,
    source: Box<dyn Error + Send + Sync>,
}

fn material_error(
    material: &Material,
    index: usize,
    reason: impl Into<Box<dyn Error + Send + Sync>>,
) -> ImportError {
    ImportError::adapter(MaterialConversionError {
        index,
        name: material.name.clone().unwrap_or_else(|| "unnamed".into()),
        source: reason.into(),
    })
}
