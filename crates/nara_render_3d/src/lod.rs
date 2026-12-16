use std::sync::Arc;

use nara_app::{App, CoreStage, PluginError};
use nara_asset::{
    AssetResolver, AssetSlot, AssetSnapshots,
    model::{Material3dAsset, MeshAsset},
};
use nara_ecs::{Component, Entity, IntoScheduleConfigs, Local, Or, QueryState, With, World};
use nara_render_core::runtime_integration::RenderExtractSet;

use crate::authored::request_material_products;

pub use nara_render_data::{LodGroup3d, LodLevel3d, LodSettings3d, ShadowLodPolicy};

/// Resident products for the authored LOD bands. View selection lives in the renderer.
#[derive(Clone, Default, Component)]
#[component(clone_behavior = Ignore)]
pub struct LodState {
    levels: Vec<Option<(LodLevel3d, LodDraw)>>,
}

#[derive(Clone)]
pub(crate) struct LodDraw {
    pub(crate) mesh: Arc<MeshAsset>,
    pub(crate) material: Option<Arc<Material3dAsset>>,
}

impl LodState {
    /// Returns the resident mesh captured for an authored band once its draw products are ready.
    #[must_use]
    pub fn resident_mesh(&self, index: usize) -> Option<&MeshAsset> {
        let (_, draw) = self.levels.get(index)?.as_ref()?;
        Some(&draw.mesh)
    }

    pub(crate) fn draw(&self, index: usize, level: &LodLevel3d) -> Option<&LodDraw> {
        let (source, draw) = self.levels.get(index)?.as_ref()?;
        (source == level).then_some(draw)
    }
}

pub(crate) use nara_render_data::lod_selection::{
    Band, Selection, capture_bands, select, transition,
};
pub(crate) fn install(app: &mut App) -> Result<(), PluginError> {
    app.register_required_components::<LodGroup3d, LodState>(crate::RENDER_3D_CORE_PLUGIN_ID)?;
    app.world_mut()?
        .register_component_hooks::<LodGroup3d>()
        .try_on_remove(|mut world, context| {
            world
                .commands()
                .entity(context.entity)
                .try_remove::<LodState>();
        })
        .ok_or_else(|| PluginError::SetupFailed {
            plugin: crate::RENDER_3D_CORE_PLUGIN_ID,
            message: "LodGroup3d already has a removal hook".into(),
        })?;
    app.add_systems(
        CoreStage::Extract,
        hydrate_lod_products.before(RenderExtractSet::Views),
    )?;
    Ok(())
}

type LodEntities = QueryState<Entity, Or<(With<LodGroup3d>, With<LodState>)>>;

fn hydrate_lod_products(
    world: &mut World,
    groups: &mut LodEntities,
    mut entities: Local<Vec<Entity>>,
    mut snapshots: Local<LodSnapshots>,
) {
    entities.extend(groups.iter(world));
    for entity in entities.drain(..) {
        let Some(group) = world.get::<LodGroup3d>(entity) else {
            world.entity_mut(entity).remove::<LodState>();
            continue;
        };
        let levels = group.levels.clone();
        for level in &levels {
            let _ = AssetResolver::request(world, &level.mesh);
        }
        request_material_products(
            world,
            levels.iter().filter_map(|level| level.material.clone()),
        );
        let levels = levels
            .into_iter()
            .map(|level| {
                snapshots
                    .resolve(world, &level.mesh, level.material.as_ref())
                    .map(|draw| (level, draw))
            })
            .collect::<Vec<_>>();
        if world.get::<LodState>(entity).is_some_and(|state| {
            state.levels.len() == levels.len()
                && state.levels.iter().zip(&levels).all(|(a, b)| match (a, b) {
                    (Some((a_ref, a)), Some((b_ref, b))) => {
                        a_ref == b_ref
                            && Arc::ptr_eq(&a.mesh, &b.mesh)
                            && match (&a.material, &b.material) {
                                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                                (None, None) => true,
                                _ => false,
                            }
                    }
                    (None, None) => true,
                    _ => false,
                })
        }) {
            continue;
        }
        world.entity_mut(entity).insert(LodState { levels });
    }
    snapshots.prune();
}

#[derive(Default)]
pub(crate) struct LodSnapshots {
    meshes: AssetSnapshots<MeshAsset>,
    materials: AssetSnapshots<Material3dAsset>,
}

impl LodSnapshots {
    pub(crate) fn resolve(
        &mut self,
        world: &World,
        mesh: &AssetSlot<MeshAsset>,
        material: Option<&AssetSlot<Material3dAsset>>,
    ) -> Option<LodDraw> {
        let mesh = self.meshes.resolve(world, mesh)?;
        let material = match material {
            Some(material) => Some(self.materials.resolve(world, material)?),
            None => None,
        };
        Some(LodDraw { mesh, material })
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.meshes.is_empty() && self.materials.is_empty()
    }

    pub(crate) fn prune(&mut self) {
        self.meshes.prune();
        self.materials.prune();
    }
}

#[cfg(test)]
#[path = "../tests/unit/lod/tests.rs"]
mod tests;
