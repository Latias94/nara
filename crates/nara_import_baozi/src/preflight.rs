//! Inspect the same selected scene, source ordinals and bindings used by the importer.
use crate::{
    BaoziImportSettings, ImportCompatibilityPolicy,
    appearance::{self, images},
    io, name_counts,
};
use baozi::{
    Scene,
    formats::gltf::{material_source_index, mesh_source_index},
    scene::{AlphaMode, ImageData, ShadingModel, TextureRole},
};
use nara_asset::{ImportContext, ImportError, image::ImageColorSpace};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreflightDisposition {
    Ready,
    /// Report the source defect during import. Cook validates the resolved product links.
    Warning,
    /// The author must convert the source before retrying.
    Convert,
    /// Requires a matching sidecar allow-list entry.
    DegradeExplicitly,
    Blocked,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreflightFinding {
    pub mesh_index: usize,
    pub primitive_index: usize,
    pub node_name: String,
    pub material_slot: String,
    pub subject: String,
    pub disposition: PreflightDisposition,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelImportPreflightReport {
    pub model: String,
    pub findings: Vec<PreflightFinding>,
    /// Actual downgrades on successful import. Empty for read-only previews.
    pub applied_degradations: Vec<PreflightFinding>,
}

#[derive(Debug, thiserror::Error)]
#[error("{model} mesh {mesh} primitive {primitive} node {node:?} {slot} {subject}: {detail}")]
struct Incompatible {
    model: String,
    mesh: usize,
    primitive: usize,
    node: String,
    slot: String,
    subject: String,
    detail: String,
}

impl ModelImportPreflightReport {
    pub fn check(&self, policy: &ImportCompatibilityPolicy) -> Result<(), ImportError> {
        use PreflightDisposition::*;
        for f in &self.findings {
            if matches!(f.disposition, Ready | Warning)
                || (f.disposition == DegradeExplicitly && policy.permits(&f.subject))
            {
                continue;
            }
            return Err(ImportError::adapter(Incompatible {
                model: self.model.clone(),
                mesh: f.mesh_index,
                primitive: f.primitive_index,
                node: f.node_name.clone(),
                slot: f.material_slot.clone(),
                subject: f.subject.clone(),
                detail: f.detail.clone(),
            }));
        }
        Ok(())
    }

    pub(crate) fn apply(
        &mut self,
        scene: &mut Scene,
        policy: &ImportCompatibilityPolicy,
    ) -> Result<(), ImportError> {
        self.check(policy)?;
        self.applied_degradations.extend(
            self.findings
                .iter()
                .filter(|f| f.disposition == PreflightDisposition::DegradeExplicitly)
                .cloned(),
        );
        if self.applied_degradations.is_empty() {
            return Ok(());
        }
        for material in &mut scene.materials {
            if policy.permits(SPECULAR) {
                material.specular = None;
            }
            let remove_iridescence = material.iridescence.is_some() && policy.permits(IRIDESCENCE);
            if remove_iridescence {
                material.iridescence = None;
            }
            if policy.permits(DISPERSION) {
                material.dispersion = None;
            }
            if policy.permits(TRANSMISSION) {
                material.diffuse_transmission = None;
            }
            material
                .bindings
                .retain(|binding| match extension_for_role(binding.role) {
                    Some(IRIDESCENCE) => !remove_iridescence,
                    Some(name) => !policy.permits(name),
                    None => true,
                });
        }
        Ok(())
    }
}

const SPECULAR: &str = "KHR_materials_specular";
const IRIDESCENCE: &str = "KHR_materials_iridescence";
const DISPERSION: &str = "KHR_materials_dispersion";
const TRANSMISSION: &str = "KHR_materials_diffuse_transmission";
const MTOON: &str = "VRMC_materials_mtoon";
pub(crate) fn extension_for_role(role: TextureRole) -> Option<&'static str> {
    use TextureRole::*;
    match role {
        SpecularFactor | SpecularColor => Some(SPECULAR),
        Iridescence | IridescenceThickness => Some(IRIDESCENCE),
        DiffuseTransmission | DiffuseTransmissionColor => Some(TRANSMISSION),
        _ => None,
    }
}

/// Inspect glTF JSON or GLB without producing cooked products.
pub fn preflight_gltf_bytes(
    bytes: &[u8],
    ctx: &ImportContext<'_>,
) -> Result<ModelImportPreflightReport, ImportError> {
    let (outcome, checklist) = inspect(bytes, ctx, &BaoziImportSettings::read(ctx)?)?;
    if outcome.report.format.id != "gltf" {
        return Err(ImportError::adapter("expected glTF or GLB"));
    }
    Ok(checklist)
}

/// Use the project's dependency reader and sidecar, including explicit material replacements.
pub fn preflight_model_source(
    bytes: &[u8],
    ctx: &ImportContext<'_>,
) -> Result<ModelImportPreflightReport, ImportError> {
    Ok(inspect(bytes, ctx, &BaoziImportSettings::read(ctx)?)?.1)
}

pub(crate) fn inspect(
    bytes: &[u8],
    ctx: &ImportContext<'_>,
    settings: &BaoziImportSettings,
) -> Result<(io::ReadOutcome, ModelImportPreflightReport), ImportError> {
    inspect_mode(bytes, ctx, settings, true)
}
pub(crate) fn inspect_mode(
    bytes: &[u8],
    ctx: &ImportContext<'_>,
    settings: &BaoziImportSettings,
    detail: bool,
) -> Result<(io::ReadOutcome, ModelImportPreflightReport), ImportError> {
    use PreflightDisposition::*;
    let outcome = io::read_with_settings(bytes, ctx, settings)?;
    let report = &outcome.report;
    let scene = &report.scene;
    let mut triangles = 0u64;
    let mut work = scene.mesh_instances.len();
    for primitive in scene.meshes.iter().flat_map(|mesh| &mesh.primitives) {
        if primitive.topology == baozi::scene::TopologyKind::Triangles {
            triangles = triangles
                .checked_add(primitive.face_count() as u64)
                .ok_or_else(|| ImportError::adapter("triangle count overflow"))?;
        }
        work = work
            .saturating_add(primitive.positions.len())
            .saturating_add(primitive.corner_count())
            .saturating_add(primitive.texcoords.len())
            .saturating_add(primitive.material.map_or(0, |id| scene[id].bindings.len()));
    }
    if let Some(limit) = settings.max_lod0_triangles
        && triangles > u64::from(limit)
    {
        return Err(ImportError::adapter(
            crate::ModelImportError::Lod0TriangleBudgetExceeded {
                actual: triangles,
                limit,
            },
        ));
    }
    for instance in &scene.mesh_instances {
        work = work.saturating_add(scene[instance.mesh].primitives.len());
    }
    if work > 64 * 1024 * 1024 {
        return Err(ImportError::adapter("model import work budget exceeded"));
    }
    let mut result = ModelImportPreflightReport {
        model: ctx
            .source_path()
            .map_or_else(|| ctx.source_id().to_string(), |p| p.as_str().to_owned()),
        findings: Vec::new(),
        applied_degradations: Vec::new(),
    };
    if let Some(strict_error) = &outcome.vrm_lenient_fallback {
        result.findings.push(PreflightFinding {
            mesh_index: 0,
            primitive_index: 0,
            node_name: String::new(),
            material_slot: String::new(),
            subject: "VRM_lenient_fallback".into(),
            disposition: Warning,
            detail: format!("VRM strict import failed ({strict_error}); retried in lenient mode"),
        });
    }
    let gltf = report.format.id == "gltf";
    let names = name_counts(
        scene
            .materials_iter()
            .filter_map(|(id, m)| material_source_index(scene, id).and(m.name.as_deref())),
    );
    let mut checks = std::collections::HashMap::new();
    let image_keys = images::Images::new(scene, report.format.id, ctx.texture_profile());
    let mut meshes = std::collections::HashSet::new();
    let mut materials = std::collections::HashSet::new();
    let mut diagnostic_bytes = 0usize;
    let mut decisions = Vec::new();
    let mut decision_bytes = 0usize;
    let mut overflow = false;
    let mut reported_bindings = std::collections::HashSet::new();
    for instance in &scene.mesh_instances {
        // All static checks depend on mesh data, never on the instance transform.
        if !meshes.insert(instance.mesh) {
            continue;
        }
        let mesh = &scene[instance.mesh];
        let mesh_index =
            mesh_source_index(scene, instance.mesh).map_or(instance.mesh.index(), |n| n as usize);
        let node_name = scene[instance.node]
            .name
            .clone()
            .unwrap_or_else(|| format!("node {}", instance.node.index()));
        for (primitive_index, primitive) in mesh.primitives.iter().enumerate() {
            let source = primitive
                .material
                .and_then(|id| material_source_index(scene, id));
            let material = primitive.material.map(|id| &scene[id]);
            let key = appearance::material_key(
                report.format.id,
                source,
                material.and_then(|m| m.name.as_deref()),
                &names,
            );
            let material_slot = appearance::material_slot_key(&key, source);
            if overflow {
                return Err(ImportError::adapter("preflight diagnostic budget exceeded"));
            }
            let mut add = |subject: &str, disposition, detail_text: String| {
                if !detail && matches!(disposition, Ready | Warning) {
                    return;
                }
                let size =
                    node_name.len() + material_slot.len() + subject.len() + detail_text.len();
                let sample = matches!(disposition, Ready | Warning);
                let (buffer, bytes) = if sample {
                    (&mut result.findings, &mut diagnostic_bytes)
                } else {
                    (&mut decisions, &mut decision_bytes)
                };
                if buffer.len() >= 8192 || size > 4 * 1024 * 1024 - *bytes {
                    overflow |= !sample;
                    return;
                }
                *bytes += size;
                buffer.push(PreflightFinding {
                    mesh_index,
                    primitive_index,
                    node_name: node_name.clone(),
                    material_slot: material_slot.clone(),
                    subject: subject.into(),
                    disposition,
                    detail: detail_text,
                })
            };
            add("primitive", Ready, format!("{:?}", primitive.topology));
            for set in 0..primitive.texcoords.len() {
                let subject = format!("TEXCOORD_{set}");
                if set < 2 {
                    add(&subject, Ready, format!("UV set {set}"));
                } else if gltf {
                    add(
                        &subject,
                        Convert,
                        "remap to TEXCOORD_0 or TEXCOORD_1 before import".into(),
                    );
                }
            }
            if let Some(influences) = &primitive.influences {
                let max = (0..primitive.positions.len())
                    .filter_map(|v| influences.row(v))
                    .map(|(_, weights)| weights.iter().filter(|&&w| w > 0.).count())
                    .max()
                    .unwrap_or(0);
                if max > 4 {
                    add(
                        "WEIGHTS_1",
                        Convert,
                        format!(
                            "more than four positive joint influences ({max}); truncate to the four strongest and renormalize before import"
                        ),
                    );
                } else {
                    add("WEIGHTS_0", Ready, format!("up to {max} positive weights"));
                }
            }
            if !primitive.material_variants.is_empty() {
                add(
                    "KHR_materials_variants",
                    Blocked,
                    "material variants are unsupported".into(),
                );
            }
            if let Some(target) = settings.material_overrides.get(&material_slot) {
                add("material override", Ready, target.to_string());
                continue;
            }
            let Some(m) = material else { continue };
            if materials.insert(primitive.material) {
                if let AlphaMode::Mask { cutoff } = m.alpha_mode {
                    add(
                        "AlphaMode::Mask",
                        Ready,
                        format!("cutout at {cutoff}, linear alpha coverage"),
                    );
                }
                for (present, extension, detail) in [
                    (
                        m.specular.is_some(),
                        SPECULAR,
                        "unsupported appearance; explicitly allow removal of this extension and its textures or replace the material",
                    ),
                    (
                        m.iridescence.is_some(),
                        IRIDESCENCE,
                        "unsupported appearance; explicitly allow removal of this extension and its textures or replace the material",
                    ),
                    (
                        m.dispersion.is_some(),
                        DISPERSION,
                        "unsupported appearance; explicitly allow removal of this extension and its textures or replace the material",
                    ),
                    (
                        m.diffuse_transmission.is_some(),
                        TRANSMISSION,
                        "unsupported appearance; explicitly allow removal of this extension and its textures or replace the material",
                    ),
                ] {
                    if present {
                        add(extension, DegradeExplicitly, detail.into());
                    }
                }
                if m.pbr_specular_glossiness.is_some() {
                    add(
                        "KHR_materials_pbrSpecularGlossiness",
                        Blocked,
                        "unsupported shading model; replace the material".into(),
                    );
                }
                for (present, name) in [
                    (m.clearcoat.is_some(), "KHR_materials_clearcoat"),
                    (m.sheen.is_some(), "KHR_materials_sheen"),
                    (m.transmission.is_some(), "KHR_materials_transmission"),
                    (m.volume.is_some(), "KHR_materials_volume"),
                    (m.anisotropy.is_some(), "KHR_materials_anisotropy"),
                    (
                        m.toon.is_some() || m.shading_model == ShadingModel::Toon,
                        MTOON,
                    ),
                ] {
                    if present {
                        add(name, Ready, "supported material extension".into());
                    }
                }
            }
            if !gltf {
                continue;
            }
            for binding in &m.bindings {
                if extension_for_role(binding.role).is_some()
                    && !(binding.role == TextureRole::IridescenceThickness
                        && m.iridescence.is_none())
                {
                    continue;
                }
                let role = format!("{:?}", binding.role);
                let set = binding.uv_set;
                if binding.role != TextureRole::Matcap && primitive.texcoord(set).is_none() {
                    add(
                        &role,
                        Warning,
                        format!("lacks UV set {set} for its {role} texture"),
                    );
                }
                let space = match appearance::texture_options(binding) {
                    Ok((space, _, _)) => space,
                    Err(reason) => {
                        add(&role, Blocked, reason.into());
                        continue;
                    }
                };
                let expected = match binding.role {
                    TextureRole::BaseColor
                    | TextureRole::Emissive
                    | TextureRole::SheenColor
                    | TextureRole::ShadeColor
                    | TextureRole::Matcap
                    | TextureRole::Rim => ImageColorSpace::Srgb,
                    _ => ImageColorSpace::Linear,
                };
                if space != expected {
                    add(
                        &role,
                        Convert,
                        format!("requires {expected:?} transfer, got {space:?}"),
                    );
                }
                let texture = &scene[binding.texture];
                let image = &scene[texture.image];
                let plan = appearance::VariantPlan::new(m, "gltf", binding.role, space);
                let mut needs_source = false;
                for profile in std::iter::once(plan.base).chain(plan.variant(primitive)) {
                    let (_, _, slot) = image_keys.keys(scene, "gltf", texture.image, profile)?;
                    if !reported_bindings.insert((
                        primitive.material,
                        role.clone(),
                        set,
                        slot.clone(),
                    )) {
                        continue;
                    }
                    if let Some(target) = settings.texture_overrides.get(&slot) {
                        add(
                            &slot,
                            Ready,
                            format!("explicit texture replacement {target}"),
                        );
                        continue;
                    }
                    needs_source = true;
                }
                if !needs_source {
                    continue;
                }
                let (format, disposition, reason) = checks
                    .entry((texture.image, space == ImageColorSpace::Srgb))
                    .or_insert_with(|| image_check(&image.data, space));
                let transfer = if space == ImageColorSpace::Srgb {
                    "sRGB"
                } else {
                    "linear"
                };
                add(
                    format,
                    *disposition,
                    format!(
                        "{role} {transfer} TEXCOORD_{set} image {} {reason}",
                        image.source_index.unwrap_or(texture.image.index() as u32)
                    ),
                );
            }
        }
    }
    if overflow {
        return Err(ImportError::adapter("preflight diagnostic budget exceeded"));
    }
    result.findings.extend(decisions);
    if !result
        .findings
        .iter()
        .any(|f| matches!(f.disposition, Blocked | Convert))
    {
        appearance::image_plan(scene, report.format.id, ctx, settings)?
            .images
            .admit(report.format.id)?;
    }
    Ok((outcome, result))
}

fn image_check(
    data: &ImageData,
    space: ImageColorSpace,
) -> (&'static str, PreflightDisposition, String) {
    use PreflightDisposition::*;
    if let ImageData::External { uri, .. } = data
        && uri.starts_with("basisu:")
    {
        return ("KHR_texture_basisu", Blocked, images::TRANSCODE.into());
    }
    let ImageData::Encoded {
        bytes, media_type, ..
    } = data
    else {
        return ("image", Blocked, "missing encoded image".into());
    };
    if bytes.starts_with(images::KTX2) || media_type.as_deref() == Some("image/ktx2") {
        return match images::ktx2(bytes) {
            Ok((_, _, actual, _)) if actual != space => (
                "KTX2",
                Convert,
                "convert transfer function to match texture role".into(),
            ),
            Ok(_) => ("KTX2", Ready, "uncompressed RGBA8".into()),
            Err(reason) => ("KTX2", Blocked, reason.into()),
        };
    }
    match images::raster_header(bytes, media_type.as_deref()) {
        Ok("image/png") => ("PNG", Ready, "RGBA8 source".into()),
        Ok(_) => ("JPEG", Ready, "opaque source".into()),
        Err(detail) => ("image", Convert, detail),
    }
}
