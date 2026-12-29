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
        if step != Vec3::ZERO {
            let center = initial.translation;
            let position = pose.translation + step;
            pose.translation.x = position.x.clamp(center.x - limit.x, center.x + limit.x);
            pose.translation.y = position.y.clamp(center.y - limit.y, center.y + limit.y);
        }
        pose.rotate_z(spin.radians_per_second * time.delta_seconds());
    }
}

#[cfg(test)]
#[test]
fn fixed_controls_repeat_and_reset() -> Result<(), Box<dyn std::error::Error>> {
    use ButtonTransitionPhase::{Pressed, Released};
    use KeyCode::*;
    for (keys, direction) in [
        (vec![KeyD], Vec3::X),
        (vec![KeyA], -Vec3::X),
        (vec![KeyW], Vec3::Y),
        (vec![KeyS], -Vec3::Y),
        (vec![ArrowRight], Vec3::X),
        (vec![ArrowLeft], -Vec3::X),
        (vec![ArrowUp], Vec3::Y),
        (vec![ArrowDown], -Vec3::Y),
        (vec![KeyD, KeyW], (Vec3::X + Vec3::Y).normalize()),
        (vec![ArrowLeft, ArrowDown], -(Vec3::X + Vec3::Y).normalize()),
    ] {
        let mut app = App::new();
        app.add_plugin(InputPlugin)?;
        install(&mut app)?;
        let start = Transform::from_xyz(500.0, -12.0, 0.0);
        let player = app
            .world_mut()?
            .spawn((
                start,
                Spin {
                    radians_per_second: 0.8,
                },
            ))
            .id();

        let tick = |app: &mut App,
                    keys: &[KeyCode],
                    phase|
         -> Result<Transform, Box<dyn std::error::Error>> {
            for &key in keys {
                app.world_mut()?
                    .write_message(InputEdge::primary(InputEdgeKind::Key { key, phase }));
            }
            app.update_with_delta(FixedTime::DEFAULT_TIMESTEP)?;
            Ok(*app.world().get::<Transform>(player).unwrap())
        };
        for _ in 0..2 {
            assert_eq!(tick(&mut app, &[], Pressed)?.translation, start.translation);
        }
        let step = direction * 220.0 * FixedTime::DEFAULT_TIMESTEP.as_secs_f32();
        let mut last = start;
        for i in 1..=5 {
            last = tick(&mut app, if i == 1 { &keys } else { &[] }, Pressed)?;
            let expected = start.translation + step * i as f32;
            assert!(
                last.translation.abs_diff_eq(expected, 1e-4),
                "{keys:?} tick {i}"
            );
            assert_ne!(last.rotation, start.rotation);
        }
        assert_eq!(
            tick(&mut app, &keys, Released)?.translation,
            last.translation
        );
        assert_eq!(tick(&mut app, &[], Released)?.translation, last.translation);
        tick(&mut app, &keys, Pressed)?;
        assert_eq!(tick(&mut app, &[KeyR], Pressed)?, start);
        let mut release = keys;
        release.push(KeyR);
        assert_eq!(
            tick(&mut app, &release, Released)?.translation,
            start.translation
        );
        assert_eq!(
            tick(&mut app, &[], Released)?.translation,
            start.translation
        );
    }
    Ok(())
}
