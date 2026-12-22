use nara_app::{App, CoreStage, PluginError};
use nara_ecs::{
    Commands, Component, DetectChangesMut, Entity, Mut, Or, Query, SystemSet, With,
    schedule::IntoScheduleConfigs,
};
use nara_scene::{SceneUpdateSet, components::Camera2dSource};

use crate::Camera2d;

/// Applies authored camera values after ready scene switches in [`CoreStage::TaskUpdate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, SystemSet)]
pub struct CameraSourceHydrationSet;

pub(super) fn install(app: &mut App) -> Result<(), PluginError> {
    app.add_systems(
        CoreStage::TaskUpdate,
        hydrate_cameras
            .in_set(CameraSourceHydrationSet)
            .in_set(nara_scene::spatial::SpatialTaskSet::Cameras)
            .after(SceneUpdateSet),
    )?;
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Component)]
pub(super) struct HydratedCamera2d {
    applied: Camera2dSource,
    created_camera: bool,
}

impl HydratedCamera2d {
    pub(super) fn is_active(&self) -> bool {
        self.applied.active
    }
}

type CameraSources<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        Option<&'static Camera2dSource>,
        Option<&'static mut Camera2d>,
        Option<&'static mut HydratedCamera2d>,
    ),
    Or<(With<Camera2dSource>, With<HydratedCamera2d>)>,
>;

fn hydrate_cameras(mut commands: Commands, mut sources: CameraSources) {
    for (entity, source, camera, tracked) in &mut sources {
        let Some(&source) = source else {
            let mut entity = commands.entity(entity);
            if tracked.is_some_and(|tracked| tracked.created_camera) {
                entity.try_remove::<Camera2d>();
            }
            entity.try_remove::<HydratedCamera2d>();
            continue;
        };

        let authored = Camera2d {
            viewport_height: source.viewport_height,
            clear_color: source.clear_color,
            order: source.order,
            ..camera.as_deref().copied().unwrap_or_default()
        };
        let mut hydrated = tracked.as_deref().copied().unwrap_or(HydratedCamera2d {
            applied: source,
            created_camera: false,
        });
        hydrated.applied.active = source.active;
        if let Some(mut camera) = camera {
            if tracked.is_some() {
                merge_source_field(
                    camera
                        .reborrow()
                        .map_unchanged(|camera| &mut camera.viewport_height),
                    &mut hydrated.applied.viewport_height,
                    authored.viewport_height,
                );
                merge_source_field(
                    camera
                        .reborrow()
                        .map_unchanged(|camera| &mut camera.clear_color),
                    &mut hydrated.applied.clear_color,
                    authored.clear_color,
                );
                merge_source_field(
                    camera.map_unchanged(|camera| &mut camera.order),
                    &mut hydrated.applied.order,
                    authored.order,
                );
            } else {
                camera.set_if_neq(authored);
            }
        } else {
            hydrated.applied = source;
            hydrated.created_camera = true;
            commands.entity(entity).try_insert(authored);
        }
        if let Some(mut tracked) = tracked {
            tracked.set_if_neq(hydrated);
        } else {
            commands.entity(entity).try_insert(hydrated);
        }
    }
}

fn merge_source_field<T: Copy + PartialEq>(mut current: Mut<'_, T>, applied: &mut T, next: T) {
    if *current == *applied && current.set_if_neq(next) {
        *applied = next;
    }
}
