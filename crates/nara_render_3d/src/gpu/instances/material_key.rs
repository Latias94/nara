//! Material variant identity and descriptor-backed shader resolution.

use super::*;

// A weak owner keeps the allocation address unique without keeping the asset resident.
#[derive(Clone, Debug)]
pub(in crate::gpu) struct InlineMaterial(pub(super) std::sync::Weak<Material3dAsset>);
impl PartialEq for InlineMaterial {
    fn eq(&self, other: &Self) -> bool {
        self.0.ptr_eq(&other.0)
    }
}
impl Eq for InlineMaterial {}
impl std::hash::Hash for InlineMaterial {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(&self.0.as_ptr(), state);
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub(in crate::gpu) enum MaterialVariantKey {
    Ecs,
    Product(nara_asset::AssetProductRef),
    Handle(nara_asset::AssetHandleId),
    Inline(InlineMaterial),
}

pub(in crate::gpu) type MaterialId = (Entity, MaterialVariantKey);

impl MaterialVariantKey {
    pub(super) fn for_slot(slot: &nara_asset::AssetSlot<Material3dAsset>) -> Self {
        match slot {
            nara_asset::AssetSlot::Product(id) => Self::Product(*id),
            nara_asset::AssetSlot::Handle(handle) => Self::Handle(handle.id()),
            nara_asset::AssetSlot::Inline(asset) => {
                Self::Inline(InlineMaterial(Arc::downgrade(asset)))
            }
        }
    }

    pub(super) fn for_draw(row: EntityRef<'_>, variant: Variant, multi: bool) -> Self {
        if row.contains::<ShaderMaterial3d>() {
            return Self::Ecs;
        }
        let slot = if multi {
            row.get::<crate::MultiMesh3d>()
                .and_then(|m| m.material.as_ref())
        } else if let Variant::Level(i) | Variant::Dithered(_, i) = variant {
            row.get::<LodGroup3d>()
                .and_then(|g| g.levels.get(i)?.material.as_ref())
        } else {
            None
        };
        slot.or_else(|| row.get::<StandardMaterial>().map(|m| &m.0))
            .map_or(Self::Ecs, Self::for_slot)
    }

    pub(in crate::gpu) fn retained(
        &self,
        world: &World,
        entity: Entity,
        active: Option<&ShaderMaterial3d>,
    ) -> bool {
        if world
            .get::<crate::MultiMesh3d>(entity)
            .is_some_and(|multi| {
                multi
                    .lods
                    .iter()
                    .filter_map(|lod| lod.material.as_ref())
                    .any(|slot| {
                        Self::for_slot(slot) == *self
                            && nara_render_data_3d::render_assets3d::material_custom_shader(
                                world, slot,
                            )
                            .is_some()
                    })
            })
        {
            return true;
        }
        if let Some(shader) = world.get::<ShaderMaterial3d>(entity) {
            return *self == Self::Ecs
                && active.is_none_or(|m| m.matches_resident_shader(shader, world));
        }
        world
            .get::<StandardMaterial>(entity)
            .map(|m| &m.0)
            .into_iter()
            .chain(
                world
                    .get::<crate::MultiMesh3d>(entity)
                    .and_then(|m| m.material.as_ref()),
            )
            .chain(
                world
                    .get::<LodGroup3d>(entity)
                    .into_iter()
                    .flat_map(|g| g.levels.iter().filter_map(|l| l.material.as_ref())),
            )
            .any(|slot| {
                Self::for_slot(slot) == *self
                    && nara_render_data_3d::render_assets3d::material_custom_shader(world, slot)
                        .is_some()
            })
    }
}

type BindingFailure = nara_render_core::gpu::WgpuRenderError;
#[derive(Default)]
pub(super) struct DescriptorShaders {
    pub(super) retry: bool,
    pub(super) cache: HashMap<
        usize,
        (
            std::sync::Weak<Material3dAsset>,
            AssetSlotRevision,
            ShaderMaterial3d,
        ),
    >,
    pub(super) blocked: HashMap<MaterialId, Option<BindingFailure>>,
}

impl InstanceTable {
    pub(in crate::gpu) fn blocked_shader(
        &self,
        id: &MaterialId,
    ) -> Option<&Option<BindingFailure>> {
        self.descriptor_shaders.blocked.get(id)
    }
    pub(in crate::gpu) fn binding_errors(&self) -> impl Iterator<Item = (Entity, &BindingFailure)> {
        self.descriptor_shaders
            .blocked
            .iter()
            .filter_map(|(&(entity, _), error)| Some((entity, error.as_ref()?)))
    }
}

impl DescriptorShaders {
    pub(super) fn resolve<'a>(
        &'a mut self,
        world: &World,
        entity: EntityRef<'a>,
        base: Option<&Arc<Material3dAsset>>,
        id: &MaterialId,
        live: &'a mut LiveMaterialSnapshots,
        previous: &'a HashMap<MaterialId, ShaderMaterial3d>,
    ) -> Option<&'a ShaderMaterial3d> {
        if id.1 == MaterialVariantKey::Ecs
            && let Some(explicit) = entity.get::<ShaderMaterial3d>()
        {
            return live.resolve(world, Some(explicit));
        }
        let base = base?;
        let binding = base.descriptor().custom_shader.as_ref()?;
        let key = Arc::as_ptr(base) as usize;
        let resolved = ShaderMaterial3d::resolve_descriptor(
            world,
            Some(binding),
            |handle, assets, binding| {
                let revision = assets.slot_revision(handle);
                if !self.cache.get(&key).is_some_and(|(owner, old, s)| {
                    owner.strong_count() > 0 && *old == revision && s.shader_asset() == Some(handle)
                }) {
                    let shader =
                        ShaderMaterial3d::from_descriptor_binding(handle, assets, binding)?;
                    self.cache
                        .insert(key, (Arc::downgrade(base), revision, shader));
                }
                Ok(&self.cache[&key].2)
            },
        );
        use crate::material::DescriptorResolution::*;
        let error = match resolved {
            NoCustom => return None,
            Ready(shader) => return live.resolve(world, Some(shader)),
            WaitingAssets => None,
            BindingError(error) => Some(BindingFailure::Validation(format!(
                "NMAT shader {:?}: {error}",
                binding.shader
            ))),
        };
        self.blocked.insert(id.clone(), error);
        previous.get(id)
    }
}
