use std::sync::Arc;

use nara_app::{App, CoreStage, FixedUpdateSet, PluginError};
use nara_core::Vec3;
use nara_ecs::{
    Component,
    prelude::{Commands, Entity, Has, IntoScheduleConfigs, Or, Query, With},
    resource_exists,
};
use nara_physics3d::{Collider3d, Physics3dSet, PhysicsWorld3d, RigidBody3d};

use crate::{Heightfield3dAsset, Terrain3d};

/// Opts a terrain entity into a heightfield collider synchronized before each physics step.
/// Defaults to a static body. Collider dimensions use the field size and height scale
/// directly, following Rapier's convention for scene transforms with unit visual scale.
#[derive(Clone, Copy, Debug, Default, Component)]
#[require(RigidBody3d)]
pub struct TerrainCollider3d;

#[derive(Component)]
struct SyncedTerrainCollider(Collider3d);

type Terrains<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        Option<&'static Terrain3d>,
        Has<TerrainCollider3d>,
        Option<&'static Collider3d>,
        Option<&'static SyncedTerrainCollider>,
    ),
    Or<(With<TerrainCollider3d>, With<SyncedTerrainCollider>)>,
>;

pub(crate) fn install(app: &mut App) -> Result<(), PluginError> {
    app.add_systems(
        CoreStage::FixedUpdate,
        sync_terrain_colliders
            .in_set(FixedUpdateSet::Simulate)
            .before(Physics3dSet::Step)
            .run_if(resource_exists::<PhysicsWorld3d>),
    )?;
    Ok(())
}

fn sync_terrain_colliders(mut commands: Commands, terrains: Terrains<'_, '_>) {
    for (entity, terrain, enabled, collider, synced) in &terrains {
        let Some(terrain) = terrain.filter(|_| enabled) else {
            if let Some(synced) = synced {
                let mut entity = commands.entity(entity);
                entity.remove::<SyncedTerrainCollider>();
                if collider.is_some_and(|shape| same_heightfield(shape, &synced.0)) {
                    entity.remove::<Collider3d>();
                }
            }
            continue;
        };
        let expected = heightfield_collider(&terrain.heightfield);
        if collider.is_none_or(|shape| !same_heightfield(shape, &expected)) {
            commands
                .entity(entity)
                .insert((expected.clone(), SyncedTerrainCollider(expected)));
        } else if synced.is_none_or(|synced| !same_heightfield(&synced.0, &expected)) {
            commands
                .entity(entity)
                .insert(SyncedTerrainCollider(expected));
        }
    }
}

fn same_heightfield(first: &Collider3d, second: &Collider3d) -> bool {
    match (first, second) {
        (
            Collider3d::Heightfield {
                rows,
                columns,
                heights,
                scale,
            },
            Collider3d::Heightfield {
                rows: other_rows,
                columns: other_columns,
                heights: other_heights,
                scale: other_scale,
            },
        ) => {
            rows == other_rows
                && columns == other_columns
                && scale == other_scale
                && Arc::ptr_eq(heights, other_heights)
        }
        _ => false,
    }
}

fn heightfield_collider(field: &Heightfield3dAsset) -> Collider3d {
    Collider3d::Heightfield {
        rows: field.rows(),
        columns: field.columns(),
        heights: Arc::clone(field.heights()),
        scale: Vec3::new(field.size().x, field.height_scale(), field.size().y),
    }
}
