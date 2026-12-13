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

/// A distance band for assets already held by a code-first game.
#[derive(Debug, Clone, PartialEq)]
pub struct LodLevel3dHandles {
    pub max_distance: f32,
    pub mesh: AssetSlot<MeshAsset>,
    pub material: Option<AssetSlot<Material3dAsset>>,
}

/// Supplies code-first levels for the associated [`LodGroup3d`].
/// These levels use the entity's hysteresis and [`LodSettings3d`].
#[derive(Debug, Clone, Component)]
#[require(LodGroup3d)]
pub struct LodGroup3dHandles(pub Vec<LodLevel3dHandles>);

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Selection {
    Authored,
    Culled,
    Level(usize),
}

#[derive(Clone, Copy)]
pub(crate) struct Band {
    pub(crate) index: usize,
    pub(crate) limit: f32,
}

/// Captures valid, distinct cutoffs in order of distance. The first entry wins equal cutoffs.
pub(crate) fn capture_bands(
    bands: &mut Vec<Band>,
    group: &LodGroup3d,
    handles: Option<&LodGroup3dHandles>,
) {
    bands.clear();
    if let Some(handles) = handles {
        bands.extend(handles.0.iter().enumerate().map(|(index, level)| Band {
            index,
            limit: level.max_distance,
        }));
    } else {
        bands.extend(group.levels.iter().enumerate().map(|(index, level)| Band {
            index,
            limit: level.max_distance.map_or(f32::INFINITY, |distance| {
                if distance.is_finite() {
                    distance
                } else {
                    f32::NAN
                }
            }),
        }));
    }
    bands.retain(|band| band.limit >= 0.0);
    bands.sort_unstable_by(|a, b| {
        a.limit
            .partial_cmp(&b.limit)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.index.cmp(&b.index))
    });
    bands.dedup_by(|a, b| a.limit == b.limit);
}

pub(crate) fn select(
    bands: &[Band],
    distance: f32,
    previous: Option<Selection>,
    margin: f32,
) -> Selection {
    if bands.is_empty() || !distance.is_finite() {
        return Selection::Authored;
    }
    let previous_limit = match previous {
        Some(Selection::Level(index)) => bands
            .iter()
            .find(|band| band.index == index)
            .map(|band| band.limit),
        Some(Selection::Culled) => Some(f32::INFINITY),
        _ => None,
    };
    bands
        .iter()
        .find_map(|band| {
            let threshold = match previous_limit {
                // An unbounded level accepts every finite distance, including on return from culling.
                Some(last) if band.limit < last || previous == Some(Selection::Culled) => {
                    (band.limit - margin).max(0.0)
                }
                Some(_) => band.limit + margin,
                None => band.limit,
            };
            (distance <= threshold).then_some(Selection::Level(band.index))
        })
        .unwrap_or(Selection::Culled)
}

pub(crate) fn transition(
    bands: &[Band],
    distance: f32,
    width: f32,
) -> Option<(usize, Option<usize>, f32)> {
    if width <= 0.0 || !width.is_finite() || !distance.is_finite() {
        return None;
    }
    bands.iter().enumerate().find_map(|(i, band)| {
        let previous_limit = i
            .checked_sub(1)
            .map_or(0.0, |previous| bands[previous].limit);
        let next = bands.get(i + 1);
        let left = (width * 0.5).min((band.limit - previous_limit) * 0.5);
        let right =
            (width * 0.5).min(next.map_or(f32::INFINITY, |next| (next.limit - band.limit) * 0.5));
        let start = band.limit - left;
        let end = band.limit + right;
        (start < distance && distance < end).then(|| {
            (
                band.index,
                next.map(|next| next.index),
                (distance - start) / (end - start),
            )
        })
    })
}

pub(crate) fn install(app: &mut App) -> Result<(), PluginError> {
    app.register_required_components::<LodGroup3d, LodState>(crate::RENDER_3D_CORE_PLUGIN_ID)?;
    app.world_mut()?
        .register_component_hooks::<LodGroup3d>()
        .try_on_remove(|mut world, context| {
            world
                .commands()
                .entity(context.entity)
                .try_remove::<(LodState, LodGroup3dHandles)>();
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

type LodEntities =
    QueryState<Entity, Or<(With<LodGroup3d>, With<LodState>, With<LodGroup3dHandles>)>>;

fn hydrate_lod_products(
    world: &mut World,
    groups: &mut LodEntities,
    mut entities: Local<Vec<Entity>>,
    mut snapshots: Local<LodSnapshots>,
) {
    entities.extend(groups.iter(world));
    for entity in entities.drain(..) {
        if world.get::<LodGroup3d>(entity).is_none() {
            world
                .entity_mut(entity)
                .remove::<(LodState, LodGroup3dHandles)>();
            continue;
        }
        if let Some(handles) = world.get::<LodGroup3dHandles>(entity) {
            let levels = handles.0.clone();
            for level in &levels {
                let _ = AssetResolver::request(world, &level.mesh);
            }
            request_material_products(world, levels.into_iter().filter_map(|level| level.material));
        }
        let group = world.get::<LodGroup3d>(entity).expect("retained LOD group");
        if world.get::<LodGroup3dHandles>(entity).is_some() || group.levels.is_empty() {
            if world
                .get::<LodState>(entity)
                .is_some_and(|state| !state.levels.is_empty())
            {
                world.entity_mut(entity).insert(LodState::default());
            }
            continue;
        }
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
