use std::{collections::HashMap, sync::Arc};

use nara_asset::{AssetSlotRevision, Assets, Handle};
use nara_ecs::World;
use nara_pbr_shader::CompiledMaterial3d;
use nara_render_core::shader::ShaderAssetFailure;

use super::{
    Material3d, Material3dShaderAsset, MaterialBindingError, MaterialParameterValues,
    MaterialParameters, matching_parameters, next_material_gen,
};

type ShaderHandle = Handle<Material3dShaderAsset>;
type ShaderAssets = Assets<Material3dShaderAsset>;

#[derive(Clone, Debug)]
pub(super) struct LiveShader {
    handle: ShaderHandle,
    revision: AssetSlotRevision,
}

impl Material3d {
    /// Binds a resident cooked shader slot. Rendering follows subsequent publications at
    /// this handle, holding the last validated pass group during a replacement. Component
    /// getters and resource setters use the layout supplied at construction.
    pub fn from_live_asset(
        handle: Handle<Material3dShaderAsset>,
        assets: &Assets<Material3dShaderAsset>,
    ) -> Result<Self, MaterialBindingError> {
        Self::bind_live(handle, assets, |asset| Ok(Self::from_cooked(asset)))
    }

    /// Binds a resident shader slot with values keyed by its reflected field IDs.
    pub fn from_live_asset_with_values(
        handle: Handle<Material3dShaderAsset>,
        assets: &Assets<Material3dShaderAsset>,
        values: MaterialParameterValues,
    ) -> Result<Self, MaterialBindingError> {
        Self::bind_live(handle, assets, |asset| {
            Self::from_cooked_with_values(asset, values)
        })
    }

    /// Binds a resident shader slot with parameters matching its reflected uniform.
    pub fn from_live_asset_parameters<T: MaterialParameters>(
        handle: Handle<Material3dShaderAsset>,
        assets: &Assets<Material3dShaderAsset>,
        parameters: &T,
    ) -> Result<Self, MaterialBindingError> {
        Self::bind_live(handle, assets, |asset| {
            Self::from_cooked_parameters(asset, parameters)
        })
    }

    fn bind_live(
        handle: ShaderHandle,
        assets: &ShaderAssets,
        create: impl FnOnce(&Material3dShaderAsset) -> Result<Self, MaterialBindingError>,
    ) -> Result<Self, MaterialBindingError> {
        let asset = assets
            .get(handle)
            .ok_or(MaterialBindingError::ShaderNotResident(handle.id()))?;
        let mut material = create(asset)?;
        material.live_shader = Some(LiveShader {
            handle,
            revision: assets.slot_revision(handle),
        });
        Ok(material)
    }

    /// Returns the asset handle followed by this material, when configured.
    #[must_use]
    pub fn shader_asset(&self) -> Option<Handle<Material3dShaderAsset>> {
        Some(self.live_shader.as_ref()?.handle)
    }

    /// Reads a failed import or decode for this material's watched shader.
    #[must_use]
    pub fn shader_asset_failure<'a>(&self, world: &'a World) -> Option<ShaderAssetFailure<'a>> {
        ShaderAssetFailure::for_handle(world, self.shader_asset()?)
    }

    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn shared_shader(&self) -> &Arc<CompiledMaterial3d> {
        &self.shader
    }

    // Rebuild from the authored values on every layout change. A removed field can
    // return in a later revision. Missing or incompatible inputs keep the ordinary
    // validation failure, so the pipeline retains its last admitted material.
    fn rebind_parameters(&mut self, authored: &Self) {
        let Ok(original) = authored.uniform() else {
            return;
        };
        self.uniform = authored.uniform.clone();
        let Some(layout) = self.shader.parameter_layout() else {
            self.uniform = None;
            return;
        };
        if self.shader.generated_parameters() != authored.shader.generated_parameters() {
            // The same string can identify unrelated reflected and semantic fields.
            self.uniform = None;
            return;
        }
        if matching_parameters(&self.shader, layout, &original.layout) {
            return;
        }
        // Reflected IDs are positional within one layout. Keep the IDs of the
        // authored generation, matching each new member by its WGSL name and type.
        let remapped;
        let layout = if self.shader.generated_parameters() {
            layout
        } else {
            let fields = layout
                .fields()
                .iter()
                .map(|field| {
                    let source = original
                        .layout
                        .fields()
                        .iter()
                        .find(|old| old.name() == field.name() && old.kind() == field.kind())?;
                    super::MaterialUniformField::new(
                        source.id(),
                        field.name(),
                        field.kind(),
                        field.offset(),
                    )
                    .ok()
                })
                .collect::<Option<Vec<_>>>();
            let Some(fields) = fields else { return };
            let Ok(mapped) = super::MaterialParameterLayout::new(fields, layout.byte_size()) else {
                return;
            };
            remapped = mapped;
            &remapped
        };
        let mut values = MaterialParameterValues::new();
        for field in layout.fields() {
            let Some(value) = original
                .values
                .get(field.id())
                .filter(|v| v.kind() == field.kind())
            else {
                return;
            };
            values.insert(field.id().to_owned(), *value);
        }
        if let Ok(uniform) = super::MaterialUniform::new(Arc::new(layout.clone()), values) {
            self.uniform = Some(super::UniformParameters::Typed(Arc::new(uniform)));
        }
    }

    pub(crate) fn validate_live_parameters(&self) -> Result<(), MaterialBindingError> {
        if self.live_shader.is_some()
            && let Ok(uniform) = self.uniform()
            && !self.shader.parameter_layout().is_some_and(|reflected| {
                matching_parameters(&self.shader, reflected, &uniform.layout)
            })
        {
            return Err(MaterialBindingError::ParameterLayout);
        }
        Ok(())
    }

    pub(crate) fn matches_resident_shader(&self, authored: &Self, world: &World) -> bool {
        match (&self.live_shader, authored.shader_asset()) {
            (None, None) => true,
            (Some(active), Some(handle)) if active.handle == handle => {
                world.get_resource::<ShaderAssets>().is_some_and(|assets| {
                    active
                        .revision
                        .same_generation(&assets.slot_revision(handle))
                })
            }
            _ => false,
        }
    }
}

#[derive(Default)]
pub(crate) struct LiveMaterialSnapshots {
    assets: HashMap<ShaderHandle, ObservedShader>,
    materials: HashMap<u64, (bool, Material3d)>,
}

#[derive(Default)]
struct ObservedShader {
    seen: bool,
    failed: bool,
    #[cfg(not(target_family = "wasm"))]
    reloaded: bool,
    resident: Option<(AssetSlotRevision, Arc<CompiledMaterial3d>)>,
}

impl LiveMaterialSnapshots {
    pub(crate) fn begin(&mut self) {
        for asset in self.assets.values_mut() {
            asset.seen = false;
        }
        for (seen, _) in self.materials.values_mut() {
            *seen = false;
        }
    }

    pub(crate) fn resolve<'a>(
        &'a mut self,
        world: &World,
        material: Option<&'a Material3d>,
    ) -> Option<&'a Material3d> {
        let material = material?;
        let Some(live) = &material.live_shader else {
            return Some(material);
        };
        let asset = self.assets.entry(live.handle).or_default();
        if !std::mem::replace(&mut asset.seen, true) {
            asset.failed = material.shader_asset_failure(world).is_some();
            let resident = world.get_resource::<ShaderAssets>().and_then(|assets| {
                let shader = assets.get(live.handle)?;
                let revision = assets.slot_revision(live.handle);
                #[cfg(not(target_family = "wasm"))]
                {
                    asset.reloaded = revision.was_modified()
                        || asset
                            .resident
                            .as_ref()
                            .is_some_and(|(previous, _)| asset.reloaded || previous != &revision);
                }
                let shader = if revision == live.revision {
                    Arc::clone(&material.shader)
                } else if let Some((previous, shader)) = &asset.resident
                    && *previous == revision
                {
                    Arc::clone(shader)
                } else {
                    Arc::new(shader.compiled().clone())
                };
                Some((revision, shader))
            });
            asset.resident = resident;
        }
        let (revision, shader) = asset.resident.as_ref()?;
        #[cfg(not(target_family = "wasm"))]
        {
            asset.reloaded |= *revision != live.revision;
        }
        if *revision == live.revision {
            return Some(material);
        }
        let (seen, resolved) = self
            .materials
            .entry(material.material_gen())
            .or_insert_with(|| (true, material.clone()));
        *seen = true;
        let source = resolved.live_shader.as_mut()?;
        if source.revision != *revision {
            let previous = &resolved.shader;
            if !source.revision.same_generation(revision)
                || previous.digest() != shader.digest()
                || previous.parameter_layout() != shader.parameter_layout()
                || previous.generated_parameters() != shader.generated_parameters()
            {
                resolved.material_gen = next_material_gen();
                resolved.shader = Arc::clone(shader);
                resolved.rebind_parameters(material);
            }
            resolved.live_shader.as_mut()?.revision = *revision;
        }
        Some(resolved)
    }

    pub(crate) fn reload_failed(&self, material: &Material3d) -> bool {
        material
            .shader_asset()
            .and_then(|handle| self.assets.get(&handle))
            .is_some_and(|asset| asset.failed)
    }

    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn shader_reloaded(&self, material: &Material3d) -> bool {
        material
            .shader_asset()
            .and_then(|handle| self.assets.get(&handle))
            .is_some_and(|asset| asset.reloaded)
    }

    pub(crate) fn finish(&mut self) {
        self.assets.retain(|_, asset| asset.seen);
        self.materials.retain(|_, (seen, _)| *seen);
    }
}
