use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
};

use nara_asset::{AssetServer, Assets, Handle, image::ImageAsset, model::Material3dAsset};
use nara_ecs::{
    EntityRef, World,
    bevy_ecs::change_detection::{DetectChanges, Tick},
};
use nara_render_core::RenderImage2d;

use crate::{
    BaseColorRenderImage, Material3d, Material3dOptions, MaterialLayoutTier, StandardMaterial,
    gpu::material::{Alpha, MaterialImages, SurfaceData, uses_stock_transmission},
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
        let stock_transmission = material.shader.is_none()
            && material
                .base
                .is_some_and(|asset| uses_stock_transmission(asset.descriptor()));
        let requested = material
            .shader
            .map_or_else(Material3dOptions::default, Material3d::options);
        let last_good = last_good.unwrap_or(requested);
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
    base: Option<usize>,
    image: Option<Handle<RenderImage2d>>,
    shader: Option<ShaderKey>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct ShaderKey {
    generation: u64,
    digest: [u8; 32],
    uniforms: Option<Arc<[u8]>>,
    resources: [u8; 32],
}

pub(super) struct MaterialInputs<'a> {
    base: Option<&'a Arc<Material3dAsset>>,
    image: Option<Handle<RenderImage2d>>,
    shader: Option<&'a Material3d>,
}

impl<'a> MaterialInputs<'a> {
    pub(super) fn get(
        entity: EntityRef<'a>,
        override_material: Option<&'a Arc<Material3dAsset>>,
        shader: Option<&'a Material3d>,
    ) -> Self {
        Self {
            base: override_material
                .or_else(|| entity.get::<StandardMaterial>().map(|material| &material.0)),
            image: entity.get::<BaseColorRenderImage>().map(|image| image.0),
            shader,
        }
    }

    fn base_key(&self) -> Option<usize> {
        self.base.map(|base| Arc::as_ptr(base) as usize)
    }

    fn key(&self) -> MaterialKey {
        MaterialKey {
            base: self.base_key(),
            image: self.image,
            shader: self.shader.map(|shader| ShaderKey {
                generation: shader.material_gen(),
                digest: shader.digest(),
                uniforms: shader.uniform_data().cloned(),
                resources: shader.resource_digest(),
            }),
        }
    }

    pub(super) fn matches(&self, key: &MaterialKey) -> bool {
        self.base_key() == key.base
            && self.image == key.image
            && match (self.shader, &key.shader) {
                (None, None) => true,
                (Some(shader), Some(key)) => {
                    shader.material_gen() == key.generation
                        && shader.digest() == key.digest
                        && shader.uniform_data() == key.uniforms.as_ref()
                        && shader.resource_digest() == key.resources
                }
                _ => false,
            }
    }
}

pub(in crate::gpu) struct Material {
    pub(in crate::gpu) images: MaterialImages,
    pub(in crate::gpu) alpha: Alpha,
    pub(in crate::gpu) custom: Option<Material3d>,
    pub(super) double_sided: bool,
    pub(super) source: Option<Arc<Material3dAsset>>,
    pub(super) key: MaterialKey,
    references: usize,
}

#[derive(Default)]
pub(in crate::gpu) struct MaterialTable {
    pub(in crate::gpu) entries: Vec<Option<Material>>,
    pub(in crate::gpu) surfaces: Vec<SurfaceData>,
    pub(super) keys: HashMap<MaterialKey, usize>,
    pub(super) free: BTreeSet<usize>,
    default: Material3dAsset,
    image_ticks: [Option<Tick>; 2],
}

impl Material {
    pub(in crate::gpu) fn surface_binding(&self) -> (Option<usize>, Option<Handle<RenderImage2d>>) {
        (self.key.base, self.key.image)
    }

    pub(in crate::gpu) fn tier(&self) -> MaterialLayoutTier {
        self.custom
            .as_ref()
            .map_or(MaterialLayoutTier::FullPbr, |material| {
                material.options().tier
            })
    }

    pub(in crate::gpu) fn alpha_mode(&self) -> nara_asset::model::MaterialAlphaMode {
        self.source
            .as_ref()
            .map_or(nara_asset::model::MaterialAlphaMode::Opaque, |asset| {
                asset.descriptor().alpha_mode
            })
    }
}

impl MaterialTable {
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
        let descriptor = source.as_deref().unwrap_or(&self.default).descriptor();
        let images =
            MaterialImages::capture(world, descriptor, inputs.image, inputs.shader.is_some());
        let surface = images.surface_data(descriptor);
        let material = Some(Material {
            alpha: descriptor.alpha_mode.into(),
            double_sided: descriptor.double_sided,
            images,
            custom: inputs.shader.cloned(),
            source,
            key: key.clone(),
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

    pub(super) fn refresh_images(&mut self, world: &World, since: Option<Tick>) {
        let ticks = [
            world
                .get_resource_ref::<AssetServer>()
                .map(|assets| assets.last_changed()),
            world
                .get_resource_ref::<Assets<ImageAsset>>()
                .map(|assets| assets.last_changed()),
        ];
        if self.image_ticks == ticks && !ticks.iter().flatten().any(|&tick| since == Some(tick)) {
            return;
        }
        self.image_ticks = ticks;
        for (entry, surface) in self.entries.iter_mut().zip(&mut self.surfaces) {
            let Some(material) = entry else { continue };
            let asset = material.source.as_deref().unwrap_or(&self.default);
            if asset.dependencies().next().is_some() {
                material.images = MaterialImages::capture(
                    world,
                    asset.descriptor(),
                    material.key.image,
                    material.custom.is_some(),
                );
                *surface = material.images.surface_data(asset.descriptor());
            }
        }
    }
}
