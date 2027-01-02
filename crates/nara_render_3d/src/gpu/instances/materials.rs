use nara_pbr_shader::{DetailLayerIssue, PsoAlphaMode};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    sync::Arc,
};

use nara_asset::{
    AssetSlotRevision,
    image::ImageAsset,
    model::{MToonOutlineWidthMode, Material3dAsset, Material3dDescriptor, ShadingModel3d},
};
use nara_ecs::World;
use nara_render_data::{
    MaterialParameterOverrides,
    material_animation::{ShaderOverrides, SurfaceOverrides},
};
use nara_render_data_3d::{
    DetailLayer3d,
    surface_packing::{
        DetailSnapshot, MToonSurfaceState, MaterialImages, SurfaceData, uses_stock_transmission,
    },
};

use crate::material::{Material3dOptions, MaterialLayoutTier, ShaderMaterial3d};

#[derive(Clone, Copy, PartialEq)]
pub(in crate::gpu) struct MaterialRoute {
    pub(in crate::gpu) scene_color: bool,
    pub(in crate::gpu) stock_transmission: bool,
    pub(in crate::gpu) pbr: bool,
    pub(in crate::gpu) unlit: bool,
    pub(super) padding: f32,
    pub(in crate::gpu) screen_outline_width: f32,
}

impl MaterialRoute {
    pub(super) fn new(material: &MaterialInputs<'_>, last_good: Option<Material3dOptions>) -> Self {
        let requested = material
            .shader
            .map_or_else(Material3dOptions::default, ShaderMaterial3d::options);
        let last_good = last_good.unwrap_or(requested);
        let is_mtoon = material.shader.is_none()
            && material
                .base
                .is_some_and(|asset| asset.descriptor().shading_model == ShadingModel3d::MToon);
        let (mtoon_outline_padding, screen_outline_width) = if is_mtoon {
            material
                .base
                .and_then(|asset| asset.descriptor().mtoon.as_deref())
                .filter(|mtoon| {
                    mtoon.outline_width_factor.is_finite() && mtoon.outline_width_factor > 0.0
                })
                .map_or((0.0, 0.0), |mtoon| match mtoon.outline_width_mode {
                    MToonOutlineWidthMode::WorldCoordinates => (mtoon.outline_width_factor, 0.0),
                    MToonOutlineWidthMode::ScreenCoordinates => (0.0, mtoon.outline_width_factor),
                    MToonOutlineWidthMode::None => (0.0, 0.0),
                })
        } else {
            (0.0, 0.0)
        };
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
                .max(last_good.vertex_bounds_padding)
                .max(mtoon_outline_padding),
            screen_outline_width,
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

impl MaterialKey {
    pub(super) fn is_impostor(&self) -> bool {
        static DIGEST: std::sync::OnceLock<Option<[u8; 32]>> = std::sync::OnceLock::new();
        self.shader.as_ref().is_some_and(|shader| {
            DIGEST
                .get_or_init(|| {
                    nara_pbr_shader::builtin_octahedral_impostor_material()
                        .ok()
                        .map(|asset| asset.compiled().digest())
                })
                .as_ref()
                == Some(&shader.digest)
        })
    }
}

pub(super) struct MaterialInputs<'a> {
    overrides: SurfaceOverrides,
    parameters: ShaderOverrides,
    surface: [u32; 6],
    detail: Option<Arc<DetailSnapshot>>,
    base: Option<&'a Arc<Material3dAsset>>,
    shader: Option<&'a ShaderMaterial3d>,
}

impl<'a> MaterialInputs<'a> {
    pub(super) fn new(
        base: Option<&'a Arc<Material3dAsset>>,
        shader: Option<&'a ShaderMaterial3d>,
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
        shader: Option<&'a ShaderMaterial3d>,
    ) -> Self {
        let mut inputs = Self::new(base, shader);
        if let Some(overrides) = entity.get::<MaterialParameterOverrides>() {
            inputs.overrides = overrides.surface();
            inputs.parameters = overrides.shader_overrides();
        }
        if let Some(layer) = entity.get::<DetailLayer3d>() {
            inputs.surface = layer.procedural_key();
            let supports_detail = shader.map_or_else(
                || {
                    base.is_none_or(|asset| {
                        asset.descriptor().shading_model != ShadingModel3d::MToon
                    })
                },
                |shader| shader.options().tier == MaterialLayoutTier::FullPbr,
            );
            if supports_detail {
                inputs.detail = DetailSnapshot::capture(world, layer).map(Arc::new);
            }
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

#[derive(Clone, Copy, Debug)]
pub(in crate::gpu) struct MToonMaterial {
    pub(in crate::gpu) params: nara_pbr_shader::MToonParams,
    pub(in crate::gpu) params_hash: blake3::Hash,
    pub(in crate::gpu) state: MToonSurfaceState,
}

fn pack_mtoon(descriptor: &Material3dDescriptor, images: &MaterialImages) -> Option<MToonMaterial> {
    let state = images.mtoon_state(descriptor)?;
    let mut params = nara_pbr_shader::MToonParams::from_descriptor(descriptor)
        .with_two_channel_normal(state.normal_two_channel)
        .with_base_color_premultiplied(state.base_color_premultiplied);
    // Keep normal mapping neutral while an authored product normal map is still unresolved.
    if images.slots[2].image.is_none() && images.slots[2].target.is_none() {
        params.flags[1] &= !nara_pbr_shader::MTOON_FLAG_HAS_NORMAL_MAP;
    }
    let bytes = params.to_bytes();
    let params_hash = blake3::hash(&bytes);
    Some(MToonMaterial {
        params,
        params_hash,
        state,
    })
}

/// Resources shared by every instance in a batch's Group 2.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(in crate::gpu) enum MaterialBindingKey {
    BindlessLean,
    StockSolid(MaterialLayoutTier),
    Textured {
        tier: MaterialLayoutTier,
        base: Option<usize>,
        detail_slot: Option<usize>,
    },
    MToon(usize),
}

pub(in crate::gpu) struct Material {
    pub(in crate::gpu) uses_tier2: bool,
    pub(in crate::gpu) images: MaterialImages,
    pub(in crate::gpu) alpha: PsoAlphaMode,
    pub(in crate::gpu) custom: Option<ShaderMaterial3d>,
    pub(in crate::gpu) mtoon: Option<MToonMaterial>,
    pub(super) double_sided: bool,
    pub(in crate::gpu) bloom_contribution: f32,
    pub(in crate::gpu) source: Option<Arc<Material3dAsset>>,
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
    bloom_exempt_count: usize,
    pub(super) reported: HashSet<DetailLayerIssue>,
}

impl Material {
    pub(in crate::gpu) fn apply_parameters(
        &self,
        validated: &ShaderMaterial3d,
    ) -> Option<ShaderMaterial3d> {
        validated.animated(&self.key.shader.as_ref()?.parameters)
    }

    // Capturing resident textures can advance the generation of the stored copy.
    pub(super) fn authored_generation(&self) -> Option<u64> {
        self.key.shader.as_ref().map(|shader| shader.generation)
    }

    pub(in crate::gpu) fn binding_key(
        &self,
        material_slot: usize,
        bindless: bool,
    ) -> MaterialBindingKey {
        if bindless {
            MaterialBindingKey::BindlessLean
        } else if self.mtoon.is_some() {
            MaterialBindingKey::MToon(material_slot)
        } else if self.images.is_solid_default_samplers() {
            MaterialBindingKey::StockSolid(self.tier())
        } else {
            MaterialBindingKey::Textured {
                tier: self.tier(),
                base: self.key.base,
                detail_slot: self.images.has_detail().then_some(material_slot),
            }
        }
    }

    pub(in crate::gpu) fn tier(&self) -> MaterialLayoutTier {
        if let Some(custom) = &self.custom {
            custom.options().tier
        } else if self.mtoon.is_some() {
            MaterialLayoutTier::MToon
        } else if self.uses_tier2 {
            MaterialLayoutTier::FullPbr
        } else {
            MaterialLayoutTier::LeanPbr
        }
    }

    pub(in crate::gpu) fn has_mtoon_outline(&self) -> bool {
        self.custom.is_none() && self.mtoon.is_some_and(|mtoon| mtoon.state.has_outline())
    }

    pub(in crate::gpu) fn has_animated_mtoon_uv(&self) -> bool {
        self.custom.is_none()
            && self.mtoon.is_some_and(|mtoon| {
                let [sx, sy, rot, _] = mtoon.params.uv_animation;
                sx != 0.0 || sy != 0.0 || rot != 0.0
            })
    }

    pub(in crate::gpu) fn transparent_with_z_write(&self) -> bool {
        self.custom.is_none()
            && self.alpha.blend().is_some()
            && self
                .mtoon
                .is_some_and(|mtoon| mtoon.state.transparent_with_z_write)
    }

    pub(in crate::gpu) fn render_queue_offset(&self) -> i8 {
        self.mtoon
            .map_or(0, |mtoon| mtoon.state.render_queue_offset)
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

    pub(in crate::gpu) fn has_bloom_exempt(&self) -> bool {
        self.bloom_exempt_count > 0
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
        let mtoon = inputs
            .shader
            .is_none()
            .then(|| pack_mtoon(descriptor, &images))
            .flatten();
        let custom = inputs.shader.cloned().map(|mut material| {
            material.capture_textures(world);
            material
        });
        let bloom_contribution = surface.bloom_contribution();
        let material = Some(Material {
            uses_tier2: mtoon.is_none()
                && (images.has_detail()
                    || nara_render_data_3d::surface_packing::uses_tier2_layers(descriptor)),
            alpha: descriptor.alpha_mode.into(),
            double_sided: descriptor.double_sided,
            bloom_contribution,
            images,
            custom,
            mtoon,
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
        if bloom_contribution < 1.0 {
            self.bloom_exempt_count += 1;
        }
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
            if material.bloom_contribution < 1.0 {
                self.bloom_exempt_count = self.bloom_exempt_count.saturating_sub(1);
            }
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
        extra_casters: impl IntoIterator<Item = (usize, bool)>,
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
                if material.custom.is_none() {
                    material.mtoon = pack_mtoon(desc, &material.images);
                }
                changed = true;
            }
        }
        use super::{caster_geometry, coverage_alpha};
        const BASE_COLOR: u16 = 1;
        const METALLIC_ROUGHNESS: u16 = 1 << 1;
        const MTOON_UV_ANIM_MASK: u16 = 1 << 7;
        const TRANSMISSION: u16 = 1 << 10;
        const HEIGHT: u16 = 1 << 14;
        let affects_shadow_mask = |slot: usize, transmission: bool| {
            let material = self.get(slot);
            let delta = material.image_delta;
            // fs_shadow_mask uses parallax-adjusted UVs, MToon UV animation masks,
            // and attenuates transmitted coverage by the sampled metallic factor.
            (delta & BASE_COLOR != 0
                || material.mtoon.is_some() && delta & MTOON_UV_ANIM_MASK != 0
                || transmission && delta & (TRANSMISSION | METALLIC_ROUGHNESS) != 0
                || delta & HEIGHT != 0
                    && material
                        .source
                        .as_ref()
                        .is_some_and(|asset| asset.descriptor().height_scale > 0.0))
                && coverage_alpha(material.alpha, transmission) == PsoAlphaMode::Mask
        };
        changed
            && (draws.iter().any(|d| {
                caster_geometry(d) && affects_shadow_mask(d.material, d.route.stock_transmission)
            }) || extra_casters
                .into_iter()
                .any(|(slot, transmission)| affects_shadow_mask(slot, transmission)))
    }
}
