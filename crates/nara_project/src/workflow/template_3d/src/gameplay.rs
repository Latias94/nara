use super::Turntable;
use nara::{prelude::*, scene::SpatialDiscontinuity};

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
    children: Query<&Children>,
    mut players: Query<(Entity, &Turntable, &mut Transform, Option<&StartPose>)>,
) {
    let direction = input.axis_2d("move").clamp_length_max(1.0);
    let step = Vec3::new(direction.x, 0.0, -direction.y) * 2.5 * time.delta_seconds();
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
            // Motion history belongs to each rendered mesh, including nested model nodes.
            for node in std::iter::once(entity).chain(children.iter_descendants(entity)) {
                commands
                    .entity(node)
                    .entry::<SpatialDiscontinuity>()
                    .or_default()
                    .and_modify(|mut history| history.bump());
            }
            continue;
        }
        let limit = Vec2::new(2.35, 2.35);
        if step != Vec3::ZERO {
            let center = initial.translation;
            let position = pose.translation + step;
            pose.translation.x = position.x.clamp(center.x - limit.x, center.x + limit.x);
            pose.translation.z = position.z.clamp(center.z - limit.y, center.z + limit.y);
        }
        pose.rotate_y(spin.radians_per_second * time.delta_seconds());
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
        (vec![KeyW], -Vec3::Z),
        (vec![KeyS], Vec3::Z),
        (vec![ArrowRight], Vec3::X),
        (vec![ArrowLeft], -Vec3::X),
        (vec![ArrowUp], -Vec3::Z),
        (vec![ArrowDown], Vec3::Z),
        (vec![KeyD, KeyW], (Vec3::X - Vec3::Z).normalize()),
        (vec![ArrowLeft, ArrowDown], -(Vec3::X - Vec3::Z).normalize()),
    ] {
        let mut app = App::new();
        app.add_plugin(InputPlugin)?;
        install(&mut app)?;
        let start = Transform::from_xyz(3.0, 0.9, 0.2);
        let player = app
            .world_mut()?
            .spawn((
                start,
                Turntable {
                    radians_per_second: 0.8,
                },
            ))
            .id();
        let node = app.world_mut()?.spawn(ChildOf(player)).id();
        let mesh = app.world_mut()?.spawn(ChildOf(node)).id();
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
        let step = direction * 2.5 * FixedTime::DEFAULT_TIMESTEP.as_secs_f32();
        let mut last = start;
        for i in 1..=5 {
            last = tick(&mut app, if i == 1 { &keys } else { &[] }, Pressed)?;
            let expected = start.translation + step * i as f32;
            assert!(
                last.translation.abs_diff_eq(expected, 1e-5),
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
        for entity in [player, node, mesh] {
            assert_eq!(
                app.world()
                    .get::<SpatialDiscontinuity>(entity)
                    .unwrap()
                    .generation(),
                1
            );
        }
    }
    Ok(())
}
