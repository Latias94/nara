use std::{cmp::Ordering, sync::Arc};

use nara_app::{App, CoreStage, PluginError};
use nara_asset::{
    Assets, Handle,
    image::ImageAsset,
    model::{Material3dAsset, MeshAsset},
};
use nara_core::Vec3;
use nara_ecs::{
    Component, DetectChanges, Entity, EntityWorldMut, Has, IntoScheduleConfigs, Local, Or,
    QueryState, Ref, With, World,
};
use nara_render_core::runtime_integration::RenderExtractSet;
use nara_scene::spatial::{GlobalTransform3d, InheritedVisibility, propagate_spatial_3d};
use nara_window::{PrimaryWindowId, WindowId};

use crate::{Camera3d, Mesh3d, StandardMaterial, authored::resident_handle, model_scene::share};

pub use nara_render_data::{LodGroup3d, LodLevel3d};

/// A distance band for assets already held by a code-first game.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LodLevel3dHandles {
    pub max_distance: f32,
    pub mesh: Handle<MeshAsset>,
    pub material: Option<Handle<StandardMaterial>>,
}

/// Supplies code-first levels for the associated [`LodGroup3d`].
/// The group's hysteresis applies to these levels.
#[derive(Debug, Clone, Component)]
#[require(LodGroup3d)]
pub struct LodGroup3dHandles(pub Vec<LodLevel3dHandles>);

fn select(
    distance: f32,
    previous: Option<usize>,
    hysteresis: f32,
    len: usize,
    limit: impl Fn(usize) -> f32,
) -> Selection {
    let margin = if hysteresis.is_finite() {
        hysteresis.max(0.0)
    } else {
        0.0
    };
    let previous_limit = previous.filter(|&index| index < len).map(&limit);
    let mut levels = (0..len)
        .map(|index| (index, limit(index)))
        .filter(|&(_, limit)| limit >= 0.0)
        .peekable();
    if levels.peek().is_none() {
        return Selection::Authored;
    }
    levels
        .filter(|&(_, limit)| {
            let threshold = match previous {
                None => limit,
                Some(_) if previous_limit.is_none_or(|last| limit < last) => {
                    (limit - margin).max(0.0)
                }
                Some(_) => limit + margin,
            };
            distance <= threshold
        })
        .min_by(|(_, a), (_, b)| a.partial_cmp(b).unwrap_or(Ordering::Equal))
        .map_or(Selection::Culled, |(index, _)| Selection::Level(index))
}

/// Runtime distance culling consumed by instance extraction.
#[derive(Component)]
#[component(clone_behavior = Ignore)]
pub(crate) struct LodCulled3d;

/// Tracks the active replacement and preserves the authored draw while switching LODs.
#[derive(Clone, Default, Component)]
#[component(clone_behavior = Ignore)]
pub struct LodState {
    index: Option<usize>,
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
    Level(usize),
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
        Option<Ref<'static, LodGroup3dHandles>>,
        Option<&'static GlobalTransform3d>,
        Option<&'static LodState>,
        Has<LodCulled3d>,
    ),
    Or<(
        With<LodGroup3d>,
        With<LodState>,
        With<LodCulled3d>,
        With<LodGroup3dHandles>,
    )>,
>;

pub(crate) fn install(app: &mut App) -> Result<(), PluginError> {
    app.register_required_components::<LodGroup3d, LodState>(crate::RENDER_3D_PLUGIN_ID)?;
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
        groups.filter_map(|(entity, group, handles, transform, state, culled)| {
            let has_group = group.is_some();
            let selection = match (camera, group, transform) {
                (Some(camera), Some(group), Some(transform))
                    if transform.translation().is_finite() =>
                {
                    let len = handles
                        .as_ref()
                        .map_or(group.levels.len(), |handles| handles.0.len());
                    let previous = if group.is_changed()
                        || handles.as_ref().is_some_and(|handles| handles.is_changed())
                    {
                        None
                    } else if culled {
                        Some(len)
                    } else {
                        state.and_then(|state| state.index)
                    };
                    select(
                        camera.distance(transform.translation()),
                        previous,
                        group.hysteresis,
                        len,
                        |index| {
                            handles.as_ref().map_or_else(
                                || match group.levels[index].max_distance {
                                    None => f32::INFINITY,
                                    Some(distance) if distance.is_finite() => distance,
                                    Some(_) => f32::NAN,
                                },
                                |handles| handles.0[index].max_distance,
                            )
                        },
                    )
                }
                _ => Selection::Authored,
            };
            match selection {
                Selection::Authored
                    if state.is_some_and(|state| state.index.is_none()) && !culled && has_group =>
                {
                    None
                }
                Selection::Culled if culled && state.is_some() => None,
                selection => Some((entity, selection)),
            }
        }),
    );

    for (entity, selection) in pending.drain(..) {
        let Ok(mut instance) = world.get_entity_mut(entity) else {
            continue;
        };
        if instance.get::<LodGroup3d>().is_some() {
            instance.insert_if_new(LodState::default());
        }
        match selection {
            Selection::Authored => restore_authored(&mut instance),
            Selection::Culled => {
                instance.insert(LodCulled3d);
            }
            Selection::Level(index) => {
                instance.remove::<LodCulled3d>();
                apply_level(world, entity, index);
            }
        }
    }
}

fn level_assets(
    world: &mut World,
    entity: Entity,
    index: usize,
) -> Option<(Mesh3d, Option<StandardMaterial>)> {
    if let Some(handles) = world.get::<LodGroup3dHandles>(entity) {
        let level = *handles.0.get(index)?;
        let material = match level.material {
            Some(handle) => Some(
                world
                    .get_resource::<Assets<StandardMaterial>>()?
                    .get(handle)?
                    .clone(),
            ),
            None => None,
        };
        return Some((Mesh3d(share(world, level.mesh).ok()?), material));
    }
    let level = *world.get::<LodGroup3d>(entity)?.levels.get(index)?;
    let handle = resident_handle::<MeshAsset>(world, level.mesh)?;
    let mesh = Mesh3d(share(world, handle).ok()?);
    let material = match level.material {
        Some(reference) => {
            let handle = resident_handle::<Material3dAsset>(world, reference)?;
            let material = share(world, handle).ok()?;
            for (image, _) in material.dependencies() {
                resident_handle::<ImageAsset>(world, image);
            }
            Some(StandardMaterial(material))
        }
        None => None,
    };
    Some((mesh, material))
}

fn apply_level(world: &mut World, entity: Entity, index: usize) {
    let Some((mesh, material)) = level_assets(world, entity, index) else {
        return;
    };
    let Ok(mut entity) = world.get_entity_mut(entity) else {
        return;
    };
    let mut state = entity.get::<LodState>().cloned().unwrap_or_default();
    let mesh_changed = apply_replacement(&mut entity, &mut state.mesh, Some(mesh), |a, b| {
        Arc::ptr_eq(&a.0, &b.0)
    });
    let material_changed = apply_replacement(&mut entity, &mut state.material, material, |a, b| {
        Arc::ptr_eq(&a.0, &b.0)
    });
    if mesh_changed || material_changed || state.index != Some(index) {
        state.index = Some(index);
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
    if entity.contains::<LodGroup3d>() {
        entity.insert(LodState::default());
    } else {
        entity.remove::<LodGroup3dHandles>();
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
