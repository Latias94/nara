use super::Spin;
use nara::prelude::*;

// Remember each instance's authored pose before its first fixed step.
#[derive(Component)]
pub(super) struct StartPose(pub Transform);

pub(super) fn install(app: &mut App) -> Result<(), Box<dyn std::error::Error>> {
    let mut bindings = ActionMapBuilder::gameplay();
    bindings
        .wasd("move")?
        .arrow_keys("move")?
        .bind_key("reset", KeyCode::KeyR)?;
    app.insert_resource(ActionMaps::new(bindings.build()?))?
        .add_systems(FixedUpdate, play.in_set(FixedSimSet::GameplayIntent))?;
    Ok(())
}

fn play(
    mut commands: Commands,
    input: Res<FixedActionState>,
    time: Res<FixedTime>,
    mut players: Query<(Entity, &Spin, &mut Transform, Option<&StartPose>)>,
) {
    let direction = input.axis_2d("move").clamp_length_max(1.0);
    let step = direction.extend(0.0) * 220.0 * time.delta_seconds();
    for (entity, spin, mut pose, start) in &mut players {
        let initial = start.map_or_else(
            || {
                commands.entity(entity).insert(StartPose(*pose));
                *pose
            },
            |start| start.0,
        );
        if input.just_pressed("reset") {
            *pose = initial;
            continue;
        }
        let limit = Vec2::new(360.0, 240.0);
        let position = pose.translation + step;
        pose.translation.x = position.x.clamp(-limit.x, limit.x);
        pose.translation.y = position.y.clamp(-limit.y, limit.y);
        pose.rotate_z(spin.radians_per_second * time.delta_seconds());
    }
}

#[cfg(test)]
#[test]
fn fixed_controls_repeat_and_reset() -> Result<(), Box<dyn std::error::Error>> {
    let run = || -> Result<_, Box<dyn std::error::Error>> {
        let mut app = App::new();
        app.add_plugin(InputPlugin)?;
        install(&mut app)?;
        let start = Transform::IDENTITY;
        let player = app
            .world_mut()?
            .spawn((
                start,
                Spin {
                    radians_per_second: 0.8,
                },
            ))
            .id();
        let press = |key| {
            InputEdge::primary(InputEdgeKind::Key {
                key,
                phase: ButtonTransitionPhase::Pressed,
            })
        };
        app.world_mut()?.write_message(press(KeyCode::KeyD));
        app.world_mut()?.write_message(press(KeyCode::KeyW));
        let mut path = Vec::new();
        for _ in 0..4 {
            app.update_with_delta(FixedTime::DEFAULT_TIMESTEP)?;
            let pose = *app.world().get::<Transform>(player).unwrap();
            assert!(
                pose.translation.x > start.translation.x
                    && pose.translation.y > start.translation.y
            );
            assert_ne!(pose.rotation, start.rotation);
            path.push(pose);
        }
        // Reset wins even while both movement keys are held.
        app.world_mut()?.write_message(press(KeyCode::KeyR));
        app.update_with_delta(FixedTime::DEFAULT_TIMESTEP)?;
        assert_eq!(app.world().get::<Transform>(player), Some(&start));
        Ok(path)
    };
    assert_eq!(run()?, run()?);
    Ok(())
}
