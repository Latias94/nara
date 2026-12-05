use std::{cmp::Ordering, sync::Arc};

use nara_app::{App, CoreStage, PluginError};
use nara_asset::{Assets, Handle, model::MeshAsset};
use nara_core::Vec3;
use nara_ecs::{
    Component, DetectChanges, Entity, EntityWorldMut, Has, IntoScheduleConfigs, Local, Or,
    QueryState, Ref, With, World,
};
use nara_render_core::runtime_integration::RenderExtractSet;
use nara_scene::spatial::{
    GlobalTransform3d, InheritedVisibility, Transform3d, propagate_spatial_3d,
};
use nara_window::{PrimaryWindowId, WindowId};

use crate::{Camera3d, Mesh3d, StandardMaterial, model_scene::share};

/// One distance band for a [`LodGroup3d`]. Mesh and material handles refer to resident assets.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LodLevel3d {
    /// Inclusive distance in world units. Positive infinity keeps the level visible at any range.
    pub max_distance: f32,
    pub mesh: Handle<MeshAsset>,
    /// A material in `Assets<StandardMaterial>`. `None` uses the entity's authored material.
    pub material: Option<Handle<StandardMaterial>>,
}

/// Selects one mesh and optional material using the distance from this entity's world origin
/// to the primary 3D camera. Attach it to a mesh instance or let it supply the mesh itself.
///
/// The enabled, visible camera targeting the primary window takes precedence. Within that group,
/// or when falling back to another target, the lowest camera order wins, then entity order.
/// With no eligible camera, the entity uses its authored mesh and material.
/// Unavailable level assets keep the current mesh and material in use until both are resident.
#[derive(Debug, Default, Clone, PartialEq, Component)]
#[require(Transform3d)]
pub struct LodGroup3d {
    /// Uses the nearest applicable distance cutoff. Equal cutoffs prefer the first entry.
    /// Negative and NaN cutoffs are ignored. An empty list leaves the entity as authored.
    pub levels: Vec<LodLevel3d>,
    /// Extra travel past a level boundary before switching, in world units.
    /// The farthest boundary applies this margin to culling and becoming visible again.
    pub hysteresis: f32,
}

impl LodGroup3d {
    fn select(&self, distance: f32, previous: Option<usize>) -> Selection {
        let margin = if self.hysteresis.is_finite() {
            self.hysteresis.max(0.0)
        } else {
            0.0
        };
        let previous_limit = previous
            .and_then(|index| self.levels.get(index))
            .map(|level| level.max_distance);
        let mut levels = self
            .levels
            .iter()
            .copied()
            .enumerate()
            .filter(|(_, level)| level.max_distance >= 0.0)
            .peekable();
        if levels.peek().is_none() {
            return Selection::Authored;
        }
        levels
            .filter(|(_, level)| {
                let limit = level.max_distance;
                let threshold = match previous {
                    None => limit,
                    Some(_) if previous_limit.is_none_or(|last| limit < last) => {
                        (limit - margin).max(0.0)
                    }
                    Some(_) => limit + margin,
                };
                distance <= threshold
            })
            .min_by(|(_, a), (_, b)| {
                a.max_distance
                    .partial_cmp(&b.max_distance)
                    .unwrap_or(Ordering::Equal)
            })
            .map_or(Selection::Culled, |(index, level)| {
                Selection::Level(index, level)
            })
    }
}

/// Runtime distance culling consumed by instance extraction.
#[derive(Component)]
#[component(clone_behavior = Ignore)]
pub(crate) struct LodCulled3d;

#[derive(Clone, Component)]
#[component(clone_behavior = Ignore)]
struct LodState {
    index: usize,
    mesh: Option<Replacement<Mesh3d>>,
    material: Option<Replacement<StandardMaterial>>,
}

#[derive(Clone)]
struct Replacement<T> {
    authored: Option<T>,
    // The applied value identifies whether later user edits still belong to this replacement.
    applied: T,
}

enum Selection {
    Authored,
    Culled,
    Level(usize, LodLevel3d),
}

type Cameras = QueryState<(
    Entity,
    &'static Camera3d,
    &'static GlobalTransform3d,
    &'static InheritedVisibility,
)>;
type LodEntities = QueryState<
    (
        Entity,
        Option<Ref<'static, LodGroup3d>>,
        Option<&'static GlobalTransform3d>,
        Option<&'static LodState>,
        Has<LodCulled3d>,
    ),
    Or<(With<LodGroup3d>, With<LodState>, With<LodCulled3d>)>,
>;

pub(crate) fn install(app: &mut App) -> Result<(), PluginError> {
    app.init_resource::<Assets<StandardMaterial>>()?
        .add_systems(
            CoreStage::Extract,
            update_lod_groups
                .after(propagate_spatial_3d)
                .before(RenderExtractSet::AdditionalViews),
        )?;
    Ok(())
}

fn primary_camera_position(world: &World, cameras: &mut Cameras) -> Option<Vec3> {
    let primary = world
        .get_resource::<PrimaryWindowId>()
        .map_or(WindowId::PRIMARY, |window| window.0);
    cameras
        .iter(world)
        .filter_map(|(entity, camera, global, visibility)| {
            let position = global.translation();
            let other_target = camera.target.window_id(Some(primary)) != Some(primary);
            (camera.enabled && visibility.get() && position.is_finite())
                .then_some(((other_target, camera.order, entity.index()), position))
        })
        .min_by_key(|(key, _)| *key)
        .map(|(_, position)| position)
}

fn update_lod_groups(
    world: &mut World,
    cameras: &mut Cameras,
    groups: &mut LodEntities,
    mut pending: Local<Vec<(Entity, Selection)>>,
) {
    let mut groups = groups.iter(world).peekable();
    if groups.peek().is_none() {
        return;
    }
    let camera = primary_camera_position(world, cameras);
    pending.extend(
        groups.filter_map(|(entity, group, transform, state, culled)| {
            let selection = match (camera, group, transform) {
                (Some(camera), Some(group), Some(transform))
                    if transform.translation().is_finite() =>
                {
                    let previous = if group.is_changed() {
                        None
                    } else if culled {
                        Some(group.levels.len())
                    } else {
                        state.map(|state| state.index)
                    };
                    group.select(camera.distance(transform.translation()), previous)
                }
                _ => Selection::Authored,
            };
            match selection {
                Selection::Authored if state.is_none() && !culled => None,
                Selection::Culled if culled => None,
                selection => Some((entity, selection)),
            }
        }),
    );

    for (entity, selection) in pending.drain(..) {
        let Ok(mut instance) = world.get_entity_mut(entity) else {
            continue;
        };
        match selection {
            Selection::Authored => restore_authored(&mut instance),
            Selection::Culled => {
                instance.insert(LodCulled3d);
            }
            Selection::Level(index, level) => {
                instance.remove::<LodCulled3d>();
                apply_level(world, entity, index, level);
            }
        }
    }
}

fn apply_level(world: &mut World, entity: Entity, index: usize, level: LodLevel3d) {
    let material = if let Some(handle) = level.material {
        let Some(material) = world
            .get_resource::<Assets<StandardMaterial>>()
            .and_then(|assets| assets.get(handle))
        else {
            return;
        };
        Some(material.clone())
    } else {
        None
    };
    let Ok(mesh) = share(world, level.mesh) else {
        return;
    };
    let Ok(mut entity) = world.get_entity_mut(entity) else {
        return;
    };
    let mut state = entity.get::<LodState>().cloned().unwrap_or(LodState {
        index,
        mesh: None,
        material: None,
    });
    let mesh_changed =
        apply_replacement(&mut entity, &mut state.mesh, Some(Mesh3d(mesh)), |a, b| {
            Arc::ptr_eq(&a.0, &b.0)
        });
    let material_changed = apply_replacement(&mut entity, &mut state.material, material, |a, b| {
        Arc::ptr_eq(&a.0, &b.0)
    });
    if mesh_changed || material_changed || state.index != index {
        state.index = index;
        entity.insert(state);
    }
}

fn restore_authored(entity: &mut EntityWorldMut<'_>) {
    entity.remove::<LodCulled3d>();
    if let Some(mut state) = entity.take::<LodState>() {
        apply_replacement(entity, &mut state.mesh, None, |a, b| {
            Arc::ptr_eq(&a.0, &b.0)
        });
        apply_replacement(entity, &mut state.material, None, |a, b| {
            Arc::ptr_eq(&a.0, &b.0)
        });
    }
}

fn apply_replacement<T: Clone + Component>(
    entity: &mut EntityWorldMut<'_>,
    previous: &mut Option<Replacement<T>>,
    next: Option<T>,
    same: impl Fn(&T, &T) -> bool,
) -> bool {
    let current = entity.get::<T>();
    let managed = current
        .zip(previous.as_ref())
        .is_some_and(|(current, previous)| same(current, &previous.applied));
    if let Some(next) = next {
        let current_matches = current.is_some_and(|current| same(current, &next));
        if managed && current_matches {
            return false;
        }
        let authored = if managed {
            previous.take().and_then(|previous| previous.authored)
        } else {
            current.cloned()
        };
        if !current_matches {
            entity.insert(next.clone());
        }
        *previous = Some(Replacement {
            authored,
            applied: next,
        });
        true
    } else if let Some(previous) = previous.take() {
        if managed {
            match previous.authored {
                Some(authored) if !same(&previous.applied, &authored) => {
                    entity.insert(authored);
                }
                Some(_) => {}
                None => {
                    entity.remove::<T>();
                }
            }
        }
        true
    } else {
        false
    }
}

#[cfg(test)]
mod tests;
