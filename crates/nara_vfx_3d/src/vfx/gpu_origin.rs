use nara_app::{App, PluginError};
use nara_core::Vec3;
use nara_ecs::{
    Entity, IntoScheduleConfigs, Query, Res, ResMut, Resource, With, World,
    bevy_ecs::{entity::EntityHashMap, query::Or},
};
use nara_render_3d::Camera;
use nara_scene::spatial::{
    OriginRebaseHandlerSet, WorldOriginRebase, WorldOriginRebaseEvent, WorldOriginRebasePoses3d,
    is_origin_exempt,
};

use super::GpuParticleEmitter3d;

/// Subtracts each entity's accumulated local displacement from local positions so GPU
/// births and submitted camera poses can remain in the coordinates they were stored in.
#[derive(Default, Resource)]
struct ParticleOrigins(EntityHashMap<[f64; 3]>);

pub(super) fn install(app: &mut App) -> Result<(), PluginError> {
    app.init_resource::<ParticleOrigins>()?.add_systems(
        WorldOriginRebase,
        record_displacement.in_set(OriginRebaseHandlerSet::Vfx3d),
    )?;
    Ok(())
}

type Tracked = Or<(With<GpuParticleEmitter3d>, With<Camera>)>;

fn record_displacement(
    event: Res<WorldOriginRebaseEvent>,
    poses: Res<WorldOriginRebasePoses3d>,
    tracked: Query<(Entity, Option<&Camera>, nara_ecs::Has<GpuParticleEmitter3d>), Tracked>,
    mut origins: ResMut<ParticleOrigins>,
) {
    origins.0.retain(|entity, _| {
        tracked
            .get(*entity)
            .is_ok_and(|(_, c, emitter)| emitter || c.and_then(Camera::pbr).is_some())
    });
    for (entity, camera, emitter) in &tracked {
        if !emitter && camera.and_then(Camera::pbr).is_none() {
            continue;
        }
        let displacement = poses.translate_position(entity, Vec3::ZERO, -event.delta);
        let residual = poses.translate_position(entity, -displacement, -event.delta);
        if displacement != Vec3::ZERO || residual != Vec3::ZERO {
            let basis = origins.0.entry(entity).or_default();
            let delta = (displacement.as_dvec3() + residual.as_dvec3()).to_array();
            for (axis, movement) in basis.iter_mut().zip(delta) {
                *axis -= movement;
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct ParticleOrigin {
    pub(crate) exempt: bool,
    tracked_basis: Option<[f64; 3]>,
}

impl ParticleOrigin {
    pub(crate) fn capture(world: &World, entity: Entity) -> Self {
        Self {
            exempt: is_origin_exempt(world, entity),
            tracked_basis: world
                .get_resource::<ParticleOrigins>()
                .filter(|_| {
                    world.get::<GpuParticleEmitter3d>(entity).is_some()
                        || world.get::<Camera>(entity).and_then(Camera::pbr).is_some()
                })
                .map(|origins| origins.0.get(&entity).copied().unwrap_or_default()),
        }
    }

    pub(crate) fn basis(self, global_origin: [f64; 3]) -> [f64; 3] {
        self.tracked_basis
            .unwrap_or(if self.exempt { [0.0; 3] } else { global_origin })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use nara_ecs::Disabled;
    use nara_scene::spatial::{
        ChildOf, FloatingOrigin3d, GlobalTransform, OriginExempt, SpatialPlugin, Transform,
        WorldOriginOffset3d,
    };

    use super::*;

    #[test]
    fn particle_basis_accumulates_observed_rebases_and_survives_domain_changes() {
        let mut app = App::new();
        app.add_plugin(SpatialPlugin).unwrap();
        super::super::install(&mut app).unwrap();
        let world = app.world_mut().unwrap();
        let relay = world.spawn((OriginExempt, Disabled)).id();
        let emitter = world
            .spawn((
                GpuParticleEmitter3d::default(),
                Transform::from_translation(Vec3::X * 0.25),
                Disabled,
            ))
            .id();
        let anchor = world.spawn(FloatingOrigin3d).id();

        let coordinate = |world: &World| {
            let origin = world.resource::<WorldOriginOffset3d>();
            let captured = ParticleOrigin::capture(world, emitter);
            let local = world.get::<GlobalTransform>(emitter).unwrap().translation();
            (
                origin.generation,
                captured.exempt,
                f64::from(local.x) + captured.basis(origin.accumulated_offset)[0],
            )
        };
        for (generation, shift) in [16_777_216.0, -16_777_216.0].into_iter().enumerate() {
            app.world_mut()
                .unwrap()
                .get_mut::<Transform>(anchor)
                .unwrap()
                .translation = Vec3::X * shift;
            app.update_with_delta(Duration::from_millis(50)).unwrap();
            assert_eq!(
                coordinate(app.world()),
                ((generation + 1) as u64, false, 0.25)
            );
        }

        let world = app.world_mut().unwrap();
        world.entity_mut(emitter).insert(ChildOf(relay));
        world.get_mut::<Transform>(anchor).unwrap().translation = Vec3::X * 2048.0;
        app.update_with_delta(Duration::from_millis(50)).unwrap();
        assert_eq!(coordinate(app.world()), (3, true, 0.25));

        let world = app.world_mut().unwrap();
        world.entity_mut(emitter).remove::<ChildOf>();
        world.get_mut::<Transform>(anchor).unwrap().translation = -Vec3::X * 2048.0;
        app.update_with_delta(Duration::from_millis(50)).unwrap();
        assert_eq!(coordinate(app.world()), (4, false, 0.25));
    }
}
