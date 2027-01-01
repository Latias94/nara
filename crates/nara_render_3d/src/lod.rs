use std::sync::Arc;

use nara_app::{App, CoreStage, PluginError};
use nara_asset::{
    AssetSlot, AssetSnapshots,
    model::{Material3dAsset, MeshAsset},
};
use nara_ecs::{
    Changed, Component, DetectChanges, Entity, IntoScheduleConfigs, Local, Or, Query,
    RemovedComponents, With, Without, World, bevy_ecs::system::SystemState,
};
use nara_render_core::runtime_integration::RenderExtractSet;
use nara_render_data_3d::model_scene::Render3dPrepStats;
use nara_scene::spatial::SpatialExtractSet;

pub use nara_render_data_3d::{LodGroup3d, LodLevel3d, LodSettings3d, ShadowLodPolicy};

/// Resident products for the authored LOD bands. View selection lives in the renderer.
#[derive(Clone, Default, Component)]
#[component(clone_behavior = Ignore)]
pub struct LodState {
    pub levels: Arc<[Option<LodDraw>]>,
    pub bands: Vec<Band>,
    pub group_tick: Option<nara_ecs::bevy_ecs::change_detection::Tick>,
}

#[derive(Clone)]
pub struct LodDraw {
    pub mesh: Arc<MeshAsset>,
    pub material: Option<Arc<Material3dAsset>>,
}

impl LodState {
    /// Returns the resident mesh captured for an authored band once its draw products are ready.
    #[must_use]
    pub fn resident_mesh(&self, index: usize) -> Option<&MeshAsset> {
        let draw = self.levels.get(index)?.as_ref()?;
        Some(&draw.mesh)
    }
}

pub use nara_render_data_3d::lod_selection::Band;
pub(crate) use nara_render_data_3d::lod_selection::{Selection, capture_bands, select, transition};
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
        hydrate_lod_products
            .before(SpatialExtractSet::PrepareCamera)
            .before(RenderExtractSet::Views),
    )?;
    Ok(())
}

type LodChanges = SystemState<(
    Query<
        'static,
        'static,
        Entity,
        (
            With<LodGroup3d>,
            Or<(
                Changed<LodGroup3d>,
                Changed<crate::ShaderMaterial3d>,
                Without<LodState>,
            )>,
        ),
    >,
    RemovedComponents<'static, 'static, LodGroup3d>,
    RemovedComponents<'static, 'static, crate::ShaderMaterial3d>,
)>;

fn hydrate_lod_products(
    world: &mut World,
    changes: &mut LodChanges,
    mut prep: Local<
        nara_render_data_3d::render_assets3d::RenderAssetRequests3d<crate::Shader3dAsset>,
    >,
    mut snapshots: Local<LodSnapshots>,
) {
    prep.begin(world);
    let (changed, mut removed, mut shaders) = changes.get(world).expect("LOD change readers");
    prep.dirty.extend(changed.iter());
    prep.dirty.extend(removed.read());
    prep.dirty.extend(
        shaders
            .read()
            .filter(|e| world.get::<LodGroup3d>(*e).is_some()),
    );
    let mut dirty = std::mem::take(&mut prep.dirty);
    let prune = !dirty.is_empty();
    let mut visited = 0;
    let mut rebuilt = 0;

    for entity in dirty.drain() {
        prep.remove(entity);
        let Some(group) = world.get::<LodGroup3d>(entity) else {
            continue;
        };
        visited += 1;
        let group_tick = world
            .entity(entity)
            .get_ref::<LodGroup3d>()
            .map(|g| g.last_changed());
        let allow_host_shader = world.get::<crate::ShaderMaterial3d>(entity).is_none();
        let levels = group.levels.clone();
        for level in &levels {
            prep.mesh(world, entity, &level.mesh);
            if let Some(slot) = &level.material {
                crate::authored::request_material(
                    &mut prep,
                    world,
                    entity,
                    slot,
                    allow_host_shader,
                );
            }
        }
        let levels = levels
            .iter()
            .map(|level| snapshots.resolve(world, &level.mesh, level.material.as_ref()))
            .collect();
        rebuilt += 1;
        let mut bands = Vec::new();
        capture_bands(
            &mut bands,
            world.get::<LodGroup3d>(entity).expect("current group"),
        );
        world.entity_mut(entity).insert(LodState {
            levels,
            bands,
            group_tick,
        });
    }
    if prune {
        snapshots.prune();
    }
    prep.dirty = dirty;
    let requested = prep.mesh_requests();
    prep.finish();
    let mut stats = world.get_resource_or_init::<Render3dPrepStats>();
    stats.lod_groups_visited = visited;
    stats.lod_groups_rebuilt = rebuilt;
    stats.lod_levels_requested = requested;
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
#[path = "../tests/unit/extract/lod/tests.rs"]
mod tests;
