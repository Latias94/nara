use super::*;

#[derive(Resource, Default)]
struct Keys(Vec<(KeyCode, ButtonTransitionPhase)>);

fn inject(mut keys: ResMut<Keys>, mut edges: MessageWriter<InputEdge>) {
    for (key, phase) in keys.0.drain(..) {
        edges.write(InputEdge::primary(InputEdgeKind::Key { key, phase }));
    }
}

#[test]
fn controls_and_swept_motion() -> DemoResult {
    use ButtonTransitionPhase::{Pressed, Released};
    use KeyCode::*;
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::offscreen())?;
    configure(&mut app, RenderTarget::PrimaryWindow, Preset::Swarm, false)?;
    app.init_resource::<Keys>()?
        .add_systems(First, inject.before(InputSet::ProjectInput))?;
    let step = FixedTime::DEFAULT_TIMESTEP;
    app.update_with_delta(step)?;
    let tap = |app: &mut App, buttons: &[KeyCode]| -> DemoResult {
        for &key in buttons {
            app.world_mut()?
                .resource_mut::<Keys>()
                .0
                .extend([(key, Pressed), (key, Released)]);
        }
        app.update_with_delta(step)?;
        Ok(())
    };
    runner::check_spatial_storage(app.world())?;
    let initial_total = app.world().resource::<Hud>().total.clone();
    tap(&mut app, &[Digit1, Space, KeyL, F3])?;
    let game = app.world().resource::<Game>();
    assert!(!game.lit && game.preset == Preset::Tactical);
    let tick = game.tick;
    let world = app.world();
    assert!(
        !world
            .try_query::<&UiOverlay>()
            .unwrap()
            .single(world)?
            .visible
    );
    tap(&mut app, &[Digit3])?;
    assert_eq!(app.world().resource::<Game>().tick, tick);
    let world = app.world();
    runner::check_spatial_storage(world)?;
    assert_eq!(world.resource::<Hud>().total, initial_total);
    assert_eq!(
        world
            .try_query::<&MultiMesh2d>()
            .unwrap()
            .iter(world)
            .map(|mesh| mesh.visible_instances().len())
            .sum::<usize>(),
        Preset::Extreme.count()
    );
    tap(&mut app, &[F3])?;
    assert_eq!(app.world().resource::<Hud>().total, "25,000");
    tap(&mut app, &[Digit4, Space, KeyL])?;
    let world = app.world();
    assert!(
        world.resource::<Game>().lit
            && matches!(world.try_query::<&Camera>().unwrap().single(world)?.projection, CameraProjection::Orthographic {zoom,..} if zoom > 1.)
    );
    tap(&mut app, &[Digit2])?;
    app.world_mut()?
        .resource_mut::<Keys>()
        .0
        .push((KeyD, Pressed));
    for _ in 0..110 {
        app.update_with_delta(step)?;
    }
    // The eastern pier starts at x=212 and the craft has a radius of 16.
    let game = app.world().resource::<Game>();
    assert!((195.0..196.1).contains(&game.player.x), "{:?}", game.player);
    assert!(game.saw_bridge && game.preset == Preset::Swarm);
    Ok(())
}
