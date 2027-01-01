use std::sync::Arc;

use nara_app::{App, CoreStage, PluginError};
use nara_core::Vec3;
use nara_ecs::{
    Component,
    prelude::{Commands, Entity, Has, IntoScheduleConfigs, Or, Query, With},
    resource_exists,
};
use nara_physics3d::{Collider3d, PhysicsWorld3d, RigidBody3d};
use nara_scene::spatial::SpatialFixedSet;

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
            .in_set(SpatialFixedSet::SyncTerrainColliders)
            .run_if(resource_exists::<PhysicsWorld3d>),
    )?;
    Ok(())
}

fn sync_terrain_colliders(mut commands: Commands, terrains: Terrains<'_, '_>) {
    for (entity, terrain, enabled, collider, synced) in &terrains {
        let Some(terrain) = terrain.filter(|t| enabled && !t.settings.is_vista) else {
            if let Some(synced) = synced {
                let mut entity = commands.entity(entity);
                entity.remove::<SyncedTerrainCollider>();
                if collider.is_some_and(|shape| same_heightfield(shape, &synced.0)) {
                    entity.remove::<Collider3d>();
                }
            }
            continue;
        };
        let field = &terrain.heightfield;
        let holes = terrain
            .settings
            .canonical_holes(field.rows(), field.columns())
            .map(|mask| match synced.map(|s| &s.0) {
                Some(Collider3d::Heightfield {
                    holes: Some(old), ..
                }) if **old == *mask => old.clone(),
                _ => Arc::from(mask.as_ref()),
            });
        let expected = heightfield_collider(&terrain.heightfield, holes);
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
                holes,
                scale,
            },
            Collider3d::Heightfield {
                rows: other_rows,
                columns: other_columns,
                heights: other_heights,
                holes: other_holes,
                scale: other_scale,
            },
        ) => {
            rows == other_rows
                && columns == other_columns
                && scale == other_scale
                && holes == other_holes
                && Arc::ptr_eq(heights, other_heights)
        }
        _ => false,
    }
}

fn heightfield_collider(field: &Heightfield3dAsset, holes: Option<Arc<[u8]>>) -> Collider3d {
    Collider3d::Heightfield {
        rows: field.rows(),
        columns: field.columns(),
        heights: Arc::clone(field.heights()),
        holes,
        scale: Vec3::new(field.size().x, field.height_scale(), field.size().y),
    }
}

#[test]
fn switching_to_vista_retires_the_generated_collider() {
    use nara_ecs::bevy_ecs::schedule::Schedule;
    let mut world = nara_ecs::World::new();
    let mut schedule = Schedule::default();
    schedule.add_systems(sync_terrain_colliders);
    let terrain = Terrain3d::new(Heightfield3dAsset::flat(3, 3, nara_core::Vec2::ONE, 0.).unwrap());
    let entity = world.spawn((terrain, TerrainCollider3d)).id();
    for vista in [false, true, false] {
        world
            .get_mut::<Terrain3d>(entity)
            .unwrap()
            .settings
            .is_vista = vista;
        schedule.run(&mut world);
        assert_eq!(world.get::<Collider3d>(entity).is_some(), !vista);
        assert_eq!(world.get::<SyncedTerrainCollider>(entity).is_some(), !vista);
    }
}
