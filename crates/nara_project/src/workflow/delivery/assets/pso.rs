use std::collections::{BTreeMap, BTreeSet};

use nara_asset::{
    AssetProductRef,
    model::{Material3dDescriptor, MaterialAlphaMode, MeshTopology, ShadingModel3d},
};
use nara_render_core::material::{
    CompiledMaterial3d, MAX_PSO_MANIFEST_BYTES, MaterialLayoutTier, PsoAlphaMode, PsoManifest,
    PsoManifestEntry, PsoManifestError, PsoPassMask, stock_shader_digest,
};

use super::Payload;
use crate::workflow::delivery::DeliveryError;

type Draw = (AssetProductRef, Option<AssetProductRef>);

#[derive(Default)]
pub(super) struct PsoProducts {
    pub(super) meshes: BTreeMap<AssetProductRef, MeshTopology>,
    pub(super) materials: BTreeMap<AssetProductRef, Surface>,
    pub(super) shaders: BTreeMap<AssetProductRef, Shader>,
    pub(super) models: BTreeMap<AssetProductRef, BTreeSet<Draw>>,
    pub(super) model_overrides: BTreeSet<(AssetProductRef, AssetProductRef)>,
    pub(super) draws: BTreeSet<Draw>,
}

#[derive(Clone, Copy)]
pub(super) struct Surface {
    alpha: PsoAlphaMode,
    double_sided: bool,
    transmission: bool,
}

impl Default for Surface {
    fn default() -> Self {
        Self {
            alpha: PsoAlphaMode::Opaque,
            double_sided: false,
            transmission: false,
        }
    }
}

impl From<&Material3dDescriptor> for Surface {
    fn from(material: &Material3dDescriptor) -> Self {
        Self {
            alpha: match material.alpha_mode {
                MaterialAlphaMode::Opaque => PsoAlphaMode::Opaque,
                MaterialAlphaMode::Mask { .. } => PsoAlphaMode::Mask,
                MaterialAlphaMode::Blend => PsoAlphaMode::Blend,
            },
            double_sided: material.double_sided,
            transmission: material.shading_model == ShadingModel3d::Pbr
                && material.transmission_factor > 0.0,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Shader {
    tier: MaterialLayoutTier,
    uses_scene_color: bool,
    digest: [u8; 32],
}

impl From<&CompiledMaterial3d> for Shader {
    fn from(shader: &CompiledMaterial3d) -> Self {
        Self {
            tier: shader.options().tier,
            uses_scene_color: shader.options().uses_scene_color,
            digest: shader.digest(),
        }
    }
}

impl PsoProducts {
    pub(super) fn manifest(
        &self,
        products: &BTreeMap<AssetProductRef, Payload>,
        stop: &mut impl FnMut() -> bool,
    ) -> Result<PsoManifest, DeliveryError> {
        let authored = self.draws.iter().chain(self.models.values().flatten());
        let mut used_meshes = BTreeSet::new();
        let mut used_materials = BTreeSet::new();
        for &(mesh, material) in authored.clone() {
            used_meshes.insert(mesh);
            used_materials.extend(material);
        }
        let overrides = self.model_overrides.iter().flat_map(|&(model, material)| {
            self.models
                .get(&model)
                .into_iter()
                .flatten()
                .map(move |&(mesh, _)| (mesh, Some(material)))
        });
        used_materials.extend(
            self.model_overrides
                .iter()
                .filter_map(|&(model, material)| {
                    self.models.contains_key(&model).then_some(material)
                }),
        );

        // An importer can link a material to exact custom shader products in its bundle.
        let mut shader_links = BTreeMap::<_, Vec<_>>::new();
        let mut used_shaders = BTreeSet::new();
        for &material in self.materials.keys() {
            let links = products[&material]
                .all_dependencies()
                .filter(|shader| self.shaders.contains_key(shader))
                .collect::<Vec<_>>();
            if !links.is_empty() {
                used_shaders.extend(links.iter().copied());
                shader_links.insert(material, links);
            }
        }

        let draws = authored
            .copied()
            .chain(overrides)
            .map(|(mesh, material)| (self.meshes[&mesh], material));
        let standalone_meshes = self.meshes.iter().filter_map(|(mesh, &topology)| {
            (!used_meshes.contains(mesh)).then_some((topology, None))
        });
        let standalone_materials = self.materials.keys().filter_map(|material| {
            (!used_materials.contains(material))
                .then_some((MeshTopology::TriangleList, Some(*material)))
        });
        let stock_tier = MaterialLayoutTier::FullPbr;
        let stock = Shader {
            tier: stock_tier,
            uses_scene_color: false,
            digest: stock_shader_digest(stock_tier),
        };
        let variants = draws
            .chain(standalone_meshes)
            .chain(standalone_materials)
            .flat_map(|(topology, material)| {
                let surface = material
                    .map(|material| self.materials[&material])
                    .unwrap_or_default();
                let links = material.and_then(|material| shader_links.get(&material));
                let default = variant(topology, surface, None, stock);
                let custom = links
                    .into_iter()
                    .flatten()
                    .map(move |&key| variant(topology, surface, Some(key), self.shaders[&key]));
                std::iter::once(default).chain(custom)
            });
        let standalone_shaders = self
            .shaders
            .iter()
            .filter(|(key, _)| !used_shaders.contains(*key))
            .map(|(&key, &shader)| {
                variant(
                    MeshTopology::TriangleList,
                    Surface::default(),
                    Some(key),
                    shader,
                )
            });
        let mut stopped = false;
        let manifest = PsoManifest::new(variants.chain(standalone_shaders).take_while(|_| {
            stopped = stop();
            !stopped
        }));
        if stopped {
            return Err(DeliveryError::Interrupted);
        }
        Ok(manifest?)
    }
}

fn variant(
    topology: MeshTopology,
    surface: Surface,
    custom_shader: Option<AssetProductRef>,
    shader: Shader,
) -> PsoManifestEntry {
    let uses_scene_color =
        shader.uses_scene_color || (custom_shader.is_none() && surface.transmission);
    let mut passes = PsoPassMask::MESH | PsoPassMask::OUTLINE | PsoPassMask::WIREFRAME;
    if surface.alpha != PsoAlphaMode::Blend {
        if !uses_scene_color {
            passes = passes | PsoPassMask::DEPTH;
        }
        if topology == MeshTopology::TriangleList {
            passes = passes | PsoPassMask::SHADOW;
        }
    }
    PsoManifestEntry {
        tier: shader.tier,
        alpha: surface.alpha,
        topology,
        double_sided: surface.double_sided,
        uses_scene_color,
        custom_shader,
        shader_digest: Some(shader.digest),
        passes,
    }
}

pub(in crate::workflow::delivery) fn encode_pso_manifest_json(
    manifest: &PsoManifest,
) -> Result<Vec<u8>, DeliveryError> {
    let mut bytes = serde_json::to_vec(manifest).map_err(|_| PsoManifestError::Limit)?;
    bytes.push(b'\n');
    if bytes.len() > MAX_PSO_MANIFEST_BYTES {
        return Err(PsoManifestError::Limit.into());
    }
    Ok(bytes)
}

#[cfg(test)]
pub(in crate::workflow::delivery) fn decode_pso_manifest_json(
    bytes: &[u8],
) -> Result<PsoManifest, String> {
    if bytes.len() > MAX_PSO_MANIFEST_BYTES {
        return Err(PsoManifestError::Limit.to_string());
    }
    serde_json::from_slice(bytes).map_err(|error| error.to_string())
}
