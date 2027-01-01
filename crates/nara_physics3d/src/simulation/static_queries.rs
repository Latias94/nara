use super::*;
use nara_ecs::{
    Query, ResMut, World,
    bevy_ecs::system::{ParamBuilder, SystemParamBuilder, SystemState},
};

type StaticQueryInputs = SystemState<(
    Query<'static, 'static, BodyInput, BodyFilter>,
    SpatialAncestors<'static, 'static>,
    Option<ResMut<'static, PhysicsWorld3d>>,
)>;

impl PhysicsWorld3d {
    /// Publish explicit static collider edits for queries before character sweeps.
    /// Before the first body step, admit the scene's other explicit static colliders
    /// too. Disabled or removed entries in the batch withdraw their static bodies.
    /// Moving bodies, forces, event publication and the clock stay with the body step.
    /// Invalid body inputs are reported through [Self::body_error].
    ///
    /// Networked Baryx keeps character sweeps on the last committed world. Only the
    /// clock-validated body step admits ECS edits in network key order, including
    /// reentry from ECS retirement. This call returns any pending step failure.
    pub fn sync_static_queries(
        world: &mut World,
        entities: &[Entity],
    ) -> Result<(), PhysicsError3d> {
        #[cfg(feature = "reelback")]
        if let Some(physics) = world.get_resource::<Self>()
            && physics.is_networked_baryx()
        {
            return physics.networked_step_result();
        }
        if entities.is_empty() {
            return Ok(());
        }
        let mut params: StaticQueryInputs =
            (ParamBuilder, spatial_ancestors(), ParamBuilder).build_state(world);
        let Ok((bodies, ancestors, Some(mut physics))) = params.get_mut(world) else {
            return Ok(());
        };
        let mut ordered = entities.to_vec();
        if !physics.is_initialized() {
            ordered.extend(
                bodies
                    .iter()
                    .filter(|body| {
                        body.kind.copied().unwrap_or_default() == RigidBody3d::Static
                            && (body.collider.is_some() || body.compound.is_some())
                    })
                    .map(|body| body.entity),
            );
        }
        ordered.sort_by_cached_key(|&entity| {
            let identity = bodies.get(entity).ok().and_then(|body| body.identity);
            (
                registration_order(EntityOrderKey::new(entity, identity)),
                entity,
            )
        });
        ordered.dedup();
        ordered.retain(|&entity| {
            bodies
                .get(entity)
                .ok()
                .is_none_or(|body| body.kind.copied().unwrap_or_default() == RigidBody3d::Static)
        });
        match &mut physics.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(backend) => {
                backend.sync_static_queries(&ordered, &bodies, &ancestors);
                Ok(())
            }
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(backend) => {
                backend.sync_static_queries(&ordered, &bodies, &ancestors)
            }
        }
    }
}
