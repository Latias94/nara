use super::*;

/// Publish static edits before motors run. A separate change cursor leaves the
/// body step responsible for consuming inputs, reporting errors and events.
pub(crate) fn sync_static_queries(
    time: Res<nara_app::FixedTime>,
    mut physics: ResMut<PhysicsWorld2d>,
    mut edits: dirty::BodyEdits,
    bodies: Query<BodyInput, BodyFilter>,
    disabled: DisabledBodies,
    motors: Query<(), With<CharacterMotor2d>>,
    mut active: Local<bool>,
) -> Result<(), nara_ecs::BevyError> {
    // Mirror `step_physics`'s tick-admission guard so invalid/zero-dt ticks do not mutate
    // the live physics world outside the step transaction boundary.
    let dt = time.delta().as_secs_f32();
    if !positive_finite(dt) {
        return Ok(());
    }
    #[cfg(feature = "baryx")]
    if matches!(&physics.inner, WorldInner2d::Baryx(world) if world.is_standalone())
        && !(1.0e-8..=1.0e3).contains(&dt)
    {
        return Ok(());
    }
    // Networked Baryx admits edits only inside the clock-validated transaction.
    #[cfg(feature = "reelback")]
    if physics.is_networked_baryx() {
        return Ok(());
    }
    if motors.is_empty() {
        *active = false;
        return Ok(());
    }
    let full = !std::mem::replace(&mut *active, true);
    let changes = edits
        .collect(&physics, &disabled.membership, &bodies, full)
        .filter(|&(present, entity)| {
            !present
                || bodies.get(entity).is_ok_and(|body| {
                    body.kind.copied().unwrap_or_default().mode == RigidBodyMode::Static
                })
        });
    match &mut physics.inner {
        #[cfg(feature = "rapier")]
        WorldInner2d::Rapier(world) => world.sync_static_queries(changes, &bodies, &disabled),
        #[cfg(feature = "baryx")]
        WorldInner2d::Baryx(world) => world
            .sync_static_queries(changes, &bodies, &disabled)
            .map_err(nara_ecs::BevyError::error)?,
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Physics2dPlugin, TileCollision2d, TilemapColliderGrid2d};
    use nara_app::App;
    use std::time::Duration;

    #[test]
    fn sweeps_see_new_moved_invalid_and_removed_static_geometry_immediately() {
        for &backend in TEST_BACKENDS {
            let mut app = App::new();
            app.add_plugin(Physics2dPlugin::with_backend(backend))
                .unwrap();
            let world = app.world_mut().unwrap();
            let actor = world
                .spawn((
                    CharacterMotor2d {
                        velocity: Vec2::X * 40.,
                        ..Default::default()
                    },
                    Collider2d::circle(0.25),
                    Transform::IDENTITY,
                ))
                .id();
            let wall = world
                .spawn((Collider2d::rect(Vec2::ONE), Transform::from_xy(2., 0.)))
                .id();
            let sweep = |app: &mut App, blocked: bool| {
                app.world_mut()
                    .unwrap()
                    .entity_mut(actor)
                    .insert(Transform::IDENTITY);
                app.step_fixed(Duration::from_millis(100)).unwrap();
                let x = app.world().get::<Transform>(actor).unwrap().xy().x;
                assert!(
                    if blocked {
                        (0.5..2.).contains(&x)
                    } else {
                        x > 3.9
                    },
                    "{backend:?} {blocked} {x}"
                );
            };
            sweep(&mut app, true);
            app.world_mut()
                .unwrap()
                .entity_mut(wall)
                .insert(Transform::from_xy(12., 0.));
            sweep(&mut app, false);
            app.world_mut()
                .unwrap()
                .entity_mut(wall)
                .insert(Transform::from_xy(2., 0.));
            sweep(&mut app, true);
            app.world_mut()
                .unwrap()
                .entity_mut(wall)
                .insert(Collider2d::Circle { radius: -1. });
            sweep(&mut app, false);
            assert!(
                app.world()
                    .resource::<PhysicsWorld2d>()
                    .body_error(wall)
                    .is_some()
            );
            let map = app
                .world_mut()
                .unwrap()
                .spawn((
                    TilemapColliderGrid2d::new(Vec2::ONE, [(0, 0, TileCollision2d::SOLID)]),
                    Transform::from_xy(2., -0.5),
                ))
                .id();
            sweep(&mut app, true);
            app.world_mut()
                .unwrap()
                .entity_mut(map)
                .insert(TilemapColliderGrid2d::new(Vec2::ONE, []));
            sweep(&mut app, false);
        }
    }
}
