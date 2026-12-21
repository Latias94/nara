use nara_pbr_shader::{DetailLayerIssue, PsoAlphaMode};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    sync::Arc,
};

use crate::DetailLayer3d;
use nara_asset::{AssetSlotRevision, image::ImageAsset, model::Material3dAsset};
use nara_ecs::World;
use nara_render_data::{
    MaterialParameterOverrides,
    material_animation::{ShaderOverrides, SurfaceOverrides},
    surface_packing::DetailSnapshot,
};

use crate::{
    Material3d, Material3dOptions, MaterialLayoutTier,
    gpu::material::{MaterialImages, SurfaceData, uses_stock_transmission},
};

#[derive(Clone, Copy, PartialEq)]
pub(in crate::gpu) struct MaterialRoute {
    pub(in crate::gpu) scene_color: bool,
    pub(in crate::gpu) stock_transmission: bool,
    pub(in crate::gpu) pbr: bool,
    pub(in crate::gpu) unlit: bool,
    pub(super) padding: f32,
}

impl MaterialRoute {
    pub(super) fn new(material: &MaterialInputs<'_>, last_good: Option<Material3dOptions>) -> Self {
        let requested = material
            .shader
            .map_or_else(Material3dOptions::default, Material3d::options);
        let last_good = last_good.unwrap_or(requested);
        let stock_transmission = last_good.tier == MaterialLayoutTier::FullPbr
            && (material.shader.is_none() || last_good.uses_scene_color)
            && material
                .base
                .is_some_and(|asset| uses_stock_transmission(asset.descriptor()));
        Self {
            scene_color: stock_transmission || last_good.uses_scene_color,
            stock_transmission,
            pbr: requested.tier != MaterialLayoutTier::UnlitCustom
                || last_good.tier != MaterialLayoutTier::UnlitCustom,
            unlit: requested.tier == MaterialLayoutTier::UnlitCustom
                || last_good.tier == MaterialLayoutTier::UnlitCustom,
            padding: requested
                .vertex_bounds_padding
                .max(last_good.vertex_bounds_padding),
        }
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct MaterialKey {
    overrides: SurfaceOverrides,
    surface: [u32; 6],
    pub(super) detail: Option<Arc<DetailSnapshot>>,
    base: Option<usize>,
    shader: Option<ShaderKey>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct ShaderKey {
    generation: u64,
    digest: [u8; 32],
    parameters: ShaderOverrides,
    resources: [u8; 32],
}

pub(super) struct MaterialInputs<'a> {
    overrides: SurfaceOverrides,
    parameters: ShaderOverrides,
    surface: [u32; 6],
    detail: Option<Arc<DetailSnapshot>>,
    base: Option<&'a Arc<Material3dAsset>>,
    shader: Option<&'a Material3d>,
}

impl<'a> MaterialInputs<'a> {
    pub(super) fn new(
        base: Option<&'a Arc<Material3dAsset>>,
        shader: Option<&'a Material3d>,
    ) -> Self {
        Self {
            base,
            shader,
            overrides: SurfaceOverrides::default(),
            parameters: ShaderOverrides::default(),
            surface: [0; 6],
            detail: None,
        }
    }

    pub(super) fn from_entity(
        world: &World,
        entity: super::EntityRef<'_>,
        base: Option<&'a Arc<Material3dAsset>>,
        shader: Option<&'a Material3d>,
    ) -> Self {
        let mut inputs = Self::new(base, shader);
        if let Some(overrides) = entity.get::<MaterialParameterOverrides>() {
            inputs.overrides = overrides.surface();
            inputs.parameters = overrides.shader_overrides();
        }
        inputs.surface = entity
            .get::<crate::StandardMaterial3d>()
            .copied()
            .unwrap_or_default()
            .key();
        if shader.is_none_or(|shader| shader.options().tier == MaterialLayoutTier::FullPbr)
            && let Some(layer) = entity.get::<DetailLayer3d>()
        {
            inputs.detail = DetailSnapshot::capture(world, layer).map(Arc::new);
        }
        inputs
    }

    fn base_key(&self) -> Option<usize> {
        self.base.map(|base| Arc::as_ptr(base) as usize)
    }

    pub(super) fn key(&self) -> MaterialKey {
        MaterialKey {
            base: self.base_key(),
            overrides: self.overrides,
            surface: self.surface,
            detail: self.detail.clone(),
            shader: self.shader.map(|shader| ShaderKey {
                generation: shader.material_gen(),
                digest: shader.digest(),
                parameters: self.parameters.clone(),
                resources: shader.resource_digest(),
            }),
        }
    }
}

pub(in crate::gpu) struct Material {
    pub(in crate::gpu) uses_tier2: bool,
    pub(in crate::gpu) images: MaterialImages,
    pub(in crate::gpu) alpha: PsoAlphaMode,
    pub(in crate::gpu) custom: Option<Material3d>,
    pub(super) double_sided: bool,
    pub(super) source: Option<Arc<Material3dAsset>>,
    pub(super) key: MaterialKey,
    image_delta: u16,
    references: usize,
}

#[derive(Default)]
pub(in crate::gpu) struct MaterialTable {
    pub(in crate::gpu) entries: Vec<Option<Material>>,
    pub(in crate::gpu) surfaces: Vec<SurfaceData>,
    pub(super) keys: HashMap<MaterialKey, usize>,
    pub(super) free: BTreeSet<usize>,
    default: Material3dAsset,
    images: Option<AssetSlotRevision>,
    pub(super) reported: HashSet<DetailLayerIssue>,
}

impl Material {
    pub(in crate::gpu) fn apply_parameters(&self, validated: &Material3d) -> Option<Material3d> {
        validated.animated(&self.key.shader.as_ref()?.parameters)
    }

    // Capturing resident textures can advance the generation of the stored copy.
    pub(super) fn authored_generation(&self) -> Option<u64> {
        self.key.shader.as_ref().map(|shader| shader.generation)
    }

    pub(in crate::gpu) fn surface_binding(&self) -> Option<usize> {
        self.key.base
    }

    pub(in crate::gpu) fn tier(&self) -> MaterialLayoutTier {
        if let Some(custom) = &self.custom {
            custom.options().tier
        } else if self.uses_tier2 {
            MaterialLayoutTier::FullPbr
        } else {
            MaterialLayoutTier::LeanPbr
        }
    }

    pub(in crate::gpu) fn alpha_mode(&self) -> nara_asset::model::AlphaMode {
        self.source
            .as_ref()
            .map_or(nara_asset::model::AlphaMode::Opaque, |asset| {
                asset.descriptor().alpha_mode
            })
    }
}

impl MaterialTable {
    pub(super) fn take_history(&mut self) -> Self {
        Self {
            reported: std::mem::take(&mut self.reported),
            ..Default::default()
        }
    }

    pub(super) fn report_detail(&mut self, layer: &DetailLayer3d, tier: MaterialLayoutTier) {
        let Some(active) = layer.active() else { return };
        let mut report = |issue: DetailLayerIssue| {
            if self.reported.insert(issue) {
                nara_app::diagnostics::emit_diagnostic_to_tracing(&issue.warning());
            }
        };
        if tier != MaterialLayoutTier::FullPbr {
            report(DetailLayerIssue::UnsupportedTier(tier));
        }
        for field in active.render_target_fields() {
            report(DetailLayerIssue::ScalarAtlasRenderTarget(field));
        }
    }

    pub(in crate::gpu) fn get(&self, slot: usize) -> &Material {
        self.entries[slot].as_ref().expect("referenced material")
    }

    pub(super) fn acquire(
        &mut self,
        world: &World,
        inputs: MaterialInputs<'_>,
    ) -> Result<usize, &'static str> {
        const CAPACITY: &str = "3D surface buffer";
        let key = inputs.key();
        if let Some(&slot) = self.keys.get(&key) {
            self.entries[slot]
                .as_mut()
                .expect("resident material")
                .references += 1;
            return Ok(slot);
        }
        let source = inputs.base.cloned();
        let descriptor = &key
            .overrides
            .apply(source.as_deref().unwrap_or(&self.default).descriptor());
        let mut images = MaterialImages::capture(world, descriptor, inputs.shader.is_some());
        if let Some(detail) = &key.detail {
            images.set_detail(Some(detail));
        }
        let surface =
            crate::material::surface::pack_surface(images.surface_data(descriptor), key.surface);
        let custom = inputs.shader.cloned().map(|mut material| {
            material.capture_textures(world);
            material
        });
        let material = Some(Material {
            uses_tier2: images.has_detail()
                || nara_render_data::surface_packing::uses_tier2_layers(descriptor),
            alpha: descriptor.alpha_mode.into(),
            double_sided: descriptor.double_sided,
            images,
            custom,
            source,
            key: key.clone(),
            image_delta: 0,
            references: 1,
        });
        self.keys.try_reserve(1).map_err(|_| CAPACITY)?;
        let slot = if let Some(slot) = self.free.pop_first() {
            self.entries[slot] = material;
            self.surfaces[slot] = surface;
            slot
        } else {
            let slot = self.entries.len();
            self.entries.try_reserve(1).map_err(|_| CAPACITY)?;
            self.surfaces.try_reserve(1).map_err(|_| CAPACITY)?;
            self.entries.push(material);
            self.surfaces.push(surface);
            slot
        };
        self.keys.insert(key, slot);
        Ok(slot)
    }

    pub(super) fn retain(&mut self, slot: usize) {
        self.entries[slot]
            .as_mut()
            .expect("resident material")
            .references += 1;
    }

    pub(super) fn release(&mut self, slot: usize) {
        let material = self.entries[slot].as_mut().expect("referenced material");
        material.references -= 1;
        if material.references == 0 {
            self.keys.remove(&material.key);
            self.entries[slot] = None;
            self.free.insert(slot);
        }
    }

    fn trim(&mut self) {
        while self.entries.last().is_some_and(Option::is_none) {
            self.entries.pop();
            self.surfaces.pop();
            self.free.remove(&self.entries.len());
        }
    }

    pub(super) fn compact(&mut self) -> HashMap<usize, usize> {
        let mut remapped = HashMap::new();
        self.trim();
        while let Some(hole) = self.free.pop_first() {
            let last = self.entries.len() - 1;
            self.entries.swap_remove(hole);
            self.surfaces.swap_remove(hole);
            let material = self.entries[hole].as_ref().expect("last live material");
            *self.keys.get_mut(&material.key).expect("resident material") = hole;
            remapped.insert(last, hole);
            self.trim();
        }
        remapped
    }

    pub(super) fn refresh_images(
        &mut self,
        world: &World,
        inspect: bool,
        draws: &[super::Draw],
    ) -> bool {
        let revision = super::store_revision::<ImageAsset>(world);
        if !inspect && self.images == revision {
            return false;
        }
        self.images = revision;
        let mut changed = false;
        for (slot, entry) in self.entries.iter_mut().enumerate() {
            let Some(material) = entry else { continue };
            if let Some(custom) = &mut material.custom {
                custom.capture_textures(world);
            }
            let Some(asset) = material.source.as_ref() else {
                continue;
            };
            let desc = &material.key.overrides.apply(asset.descriptor());
            material.image_delta = material
                .images
                .refresh(world, desc, material.custom.is_some());
            if material.image_delta != 0 {
                self.surfaces[slot] = crate::material::surface::pack_surface(
                    material.images.surface_data(desc),
                    material.key.surface,
                );
                changed = true;
            }
        }
        use crate::gpu::shadows::{caster_geometry, coverage_alpha};
        const BASE_COLOR: u16 = 1;
        const METALLIC_ROUGHNESS: u16 = 1 << 1;
        const TRANSMISSION: u16 = 1 << 10;
        const HEIGHT: u16 = 1 << 14;
        changed
            && draws.iter().any(|d| {
                let material = self.get(d.material);
                let delta = material.image_delta;
                let transmission = d.route.stock_transmission;
                // fs_shadow_mask uses parallax-adjusted UVs and attenuates
                // transmitted coverage by the sampled metallic factor.
                (delta & BASE_COLOR != 0
                    || transmission && delta & (TRANSMISSION | METALLIC_ROUGHNESS) != 0
                    || delta & HEIGHT != 0
                        && material
                            .source
                            .as_ref()
                            .is_some_and(|asset| asset.descriptor().height_scale > 0.0))
                    && caster_geometry(d)
                    && coverage_alpha(material.alpha, transmission) == PsoAlphaMode::Mask
            })
    }
}
