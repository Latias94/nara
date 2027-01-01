use super::{App, BladeTrail3d, ParticleEmitter3d, PluginError, Trail3d, blade::BladeHistory};
use nara_core::Vec3;
use nara_ecs::{Entity, IntoScheduleConfigs, Query, Res, bevy_ecs::query::AnyOf};
use nara_scene::spatial::{
    OriginRebaseHandlerSet, WorldOriginRebase, WorldOriginRebaseEvent, WorldOriginRebasePoses3d,
};

pub(super) fn install(app: &mut App) -> Result<(), PluginError> {
    app.add_systems(
        WorldOriginRebase,
        (rebase_vfx, rebase_blades, rebase_interactions).in_set(OriginRebaseHandlerSet::Vfx3d),
    )?;
    #[cfg(feature = "wgpu")]
    gpu::install(app)?;
    Ok(())
}
// Recover the residual lost when the published displacement is rounded to f32.
fn displacement(poses: &WorldOriginRebasePoses3d, entity: Entity, fallback: Vec3) -> [f64; 3] {
    let high = poses.translate_position(entity, Vec3::ZERO, fallback);
    let low = poses.translate_position(entity, -high, fallback);
    (high.as_dvec3() + low.as_dvec3()).to_array()
}
fn rebase_vfx(
    event: Res<WorldOriginRebaseEvent>,
    poses: Res<WorldOriginRebasePoses3d>,
    mut effects: Query<(Entity, AnyOf<(&mut ParticleEmitter3d, &mut Trail3d)>)>,
) {
    let fallback = -event.delta;
    for (entity, (emitter, trail)) in &mut effects {
        let shift = displacement(&poses, entity, fallback);
        if shift == [0.; 3] {
            continue;
        }
        if let Some(mut emitter) = emitter {
            emitter.translate_origin(shift);
        }
        if let Some(mut trail) = trail {
            trail.rebase_positions(|position| poses.translate_position(entity, position, fallback));
        }
    }
}

fn rebase_blades(
    event: Res<WorldOriginRebaseEvent>,
    poses: Res<WorldOriginRebasePoses3d>,
    mut trails: Query<(Entity, &BladeTrail3d, &mut BladeHistory)>,
) {
    for (owner, blade, mut history) in &mut trails {
        for p in &mut history.points {
            p.center = poses.translate_position(
                blade.root_socket.unwrap_or(owner),
                p.center,
                -event.delta,
            );
        }
    }
}

fn rebase_interactions(
    event: Res<WorldOriginRebaseEvent>,
    poses: Res<WorldOriginRebasePoses3d>,
    mut query: Query<(Entity, &mut crate::ParticleInteractions3d)>,
) {
    use crate::{ParticleAttractor3d as Attractor, ParticleCollider3d as Collider};
    for (entity, mut interactions) in &mut query {
        let translate = |point| poses.translate_position(entity, point, -event.delta);
        let shift = displacement(&poses, entity, -event.delta);
        if shift == [0.; 3] {
            continue;
        }
        for collider in &mut interactions.colliders {
            match collider {
                Collider::Sphere { center, .. } | Collider::Box { center, .. } => {
                    *center = translate(*center)
                }
                Collider::Capsule { start, end, .. } => {
                    *start = translate(*start);
                    *end = translate(*end);
                }
                Collider::Plane { normal, distance } => {
                    *distance = (f64::from(*distance) + normal.as_dvec3().dot(shift.into())) as f32
                }
            }
        }
        for attractor in &mut interactions.attractors {
            match attractor {
                Attractor::Point { position, .. } => *position = translate(*position),
                Attractor::Vortex { center, .. } => *center = translate(*center),
                Attractor::Directional { .. } => {}
            }
        }
    }
}
#[cfg(feature = "wgpu")]
pub(crate) use gpu::{ParticleOrigin, SdfBasis};
#[cfg(feature = "wgpu")]
mod gpu {
    use nara_app::{App, PluginError};
    #[cfg(test)]
    use nara_core::Vec3;
    use nara_ecs::{
        Entity, IntoScheduleConfigs, Query, Res, ResMut, Resource, With, World,
        bevy_ecs::{entity::EntityHashMap, query::Or},
    };
    use nara_render_3d::Camera;
    use nara_scene::spatial::{
        OriginRebaseHandlerSet, WorldOriginRebase, WorldOriginRebaseEvent,
        WorldOriginRebasePoses3d, is_origin_exempt,
    };

    use crate::vfx::GpuParticleEmitter3d;

    /// Subtracts each entity's accumulated local displacement from local positions so GPU
    /// births and submitted camera poses can remain in the coordinates they were stored in.
    #[derive(Default, Resource)]
    struct ParticleOrigins(EntityHashMap<[f64; 3]>);

    pub(super) fn install(app: &mut App) -> Result<(), PluginError> {
        app.init_resource::<ParticleOrigins>()?
            .init_resource::<SdfRebase>()?
            .add_systems(
                nara_app::CoreStage::PostUpdate,
                prune_removed
                    .in_set(crate::vfx::VfxSimulationSet)
                    .in_set(nara_scene::spatial::SpatialConsumerSet::Vfx),
            )?
            .add_systems(
                WorldOriginRebase,
                (record_displacement, rebase_sdf).in_set(OriginRebaseHandlerSet::Vfx3d),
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
            let delta = super::displacement(&poses, entity, -event.delta);
            if delta != [0.; 3] {
                let basis = origins.0.entry(entity).or_default();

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

    fn prune_removed(
        mut emitters: nara_ecs::bevy_ecs::lifecycle::RemovedComponents<GpuParticleEmitter3d>,
        mut cameras: nara_ecs::bevy_ecs::lifecycle::RemovedComponents<Camera>,
        mut origins: ResMut<ParticleOrigins>,
        entities: &nara_ecs::bevy_ecs::entity::Entities,
    ) {
        for entity in emitters.read().chain(cameras.read()) {
            if !entities.contains(entity) {
                origins.0.remove(&entity);
            }
        }
    }
    // Keep the public matrix in the current local frame, but never feed its rounded
    // translation back into a subsequent rebase or a relative GPU transform.
    #[derive(Clone, Copy, Default)]
    pub(crate) struct SdfBasis {
        original: nara_core::Mat4,
        offset: [f64; 3],
    }
    impl SdfBasis {
        pub(crate) fn capture(world: &World, volume: &crate::StaticSdfVolume3d) -> Self {
            world
                .get_resource::<SdfRebase>()
                .map_or_else(|| Self::new(volume), |state| state.basis_for(volume))
        }
        fn new(volume: &crate::StaticSdfVolume3d) -> Self {
            Self {
                original: volume.world_to_uv,
                offset: [0.; 3],
            }
        }
        pub(crate) fn relative(self, origin: nara_core::Vec3) -> nara_core::Mat4 {
            let mut translation = origin.as_dvec3();
            for i in 0..3 {
                translation[i] += self.offset[i];
            }
            let mut matrix = self.original.as_dmat4();
            matrix.w_axis = matrix * translation.extend(1.);
            matrix.as_mat4()
        }
    }

    #[derive(Resource, Default)]
    struct SdfRebase {
        basis: SdfBasis,
        published: Option<(std::sync::Weak<[u16]>, nara_core::Mat4)>,
    }
    impl SdfRebase {
        fn basis_for(&self, volume: &crate::StaticSdfVolume3d) -> SdfBasis {
            if self.published.as_ref().is_some_and(|(samples, matrix)| {
                *matrix == volume.world_to_uv
                    && samples.ptr_eq(&std::sync::Arc::downgrade(&volume.samples))
            }) {
                self.basis
            } else {
                SdfBasis::new(volume)
            }
        }
    }
    fn rebase_sdf(
        event: Res<WorldOriginRebaseEvent>,
        sdf: Option<ResMut<crate::StaticSdfVolume3d>>,
        mut state: ResMut<SdfRebase>,
    ) {
        let Some(mut volume) = sdf else {
            state.published = None;
            return;
        };
        let mut basis = state.basis_for(&volume);
        for (axis, delta) in basis.offset.iter_mut().zip(event.delta.to_array()) {
            *axis += f64::from(delta);
        }
        volume.world_to_uv = basis.relative(nara_core::Vec3::ZERO);
        state.basis = basis;
        state.published = Some((
            std::sync::Arc::downgrade(&volume.samples),
            volume.world_to_uv,
        ));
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
        fn sdf_survives_twenty_large_origin_round_trips() {
            let mut app = App::new();
            app.add_plugin(SpatialPlugin).unwrap();
            crate::vfx::install(&mut app).unwrap();
            let world = app.world_mut().unwrap();
            let anchor = world.spawn(FloatingOrigin3d).id();
            let uv = Vec3::new(0.375, 0.25, 0.5);
            world.insert_resource(crate::StaticSdfVolume3d {
                dimensions: [1; 3],
                samples: vec![0].into(),
                world_to_uv: nara_core::Mat4::from_translation(uv),
            });
            for _ in 0..20 {
                for shift in [16_777_216., -16_777_216.] {
                    app.world_mut()
                        .unwrap()
                        .get_mut::<Transform>(anchor)
                        .unwrap()
                        .translation = Vec3::X * shift;
                    app.update_with_delta(Duration::from_millis(50)).unwrap();
                    let volume = app.world().resource::<crate::StaticSdfVolume3d>();
                    let local = if shift > 0. { -shift } else { 0. };
                    let relative = SdfBasis::capture(app.world(), volume).relative(Vec3::X * local);
                    assert!(relative.transform_point3(Vec3::ZERO).distance(uv) < 1e-6);
                }
                let actual = app
                    .world()
                    .resource::<crate::StaticSdfVolume3d>()
                    .world_to_uv
                    .transform_point3(Vec3::ZERO);
                assert!(actual.distance(uv) < 1e-6);
            }
        }

        #[test]
        fn particle_basis_accumulates_observed_rebases_and_survives_domain_changes() {
            let mut app = App::new();
            app.add_plugin(SpatialPlugin).unwrap();
            crate::vfx::install(&mut app).unwrap();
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
            app.world_mut().unwrap().despawn(emitter);
            app.update_with_delta(Duration::ZERO).unwrap();
            assert!(
                !app.world()
                    .resource::<ParticleOrigins>()
                    .0
                    .contains_key(&emitter)
            );
        }
    }
}
