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
    tap(&mut app, &[Digit2, KeyZ])?;
    app.update_with_delta(step)?;
    assert!(app.world().resource::<Game>().surge);
    tap(&mut app, &[KeyZ])?;
    app.update_with_delta(step)?;
    assert!(!app.world().resource::<Game>().surge);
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

#[test]
fn barge_carves_only_the_rotated_deck() -> DemoResult {
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::offscreen())?;
    configure(
        &mut app,
        RenderTarget::PrimaryWindow,
        Preset::Tactical,
        false,
    )?;
    app.update_with_delta(FixedTime::DEFAULT_TIMESTEP)?;
    let world = app.world();
    let (obstacle, pose) = world
        .try_query::<(&NavObstacle2d, &Transform)>()
        .unwrap()
        .single(world)?;
    assert!(obstacle.carve);
    let nav = world.resource::<NavMesh2dQuery>();
    let center = pose.xy();
    let tip = (pose.rotation * Vec3::X * 39.).truncate();
    assert!(!nav.contains_point(center + tip, nav.filter()));
    assert!(nav.contains_point(center + Vec2::new(tip.x, -tip.y), nav.filter()));
    assert_eq!(nav.view().dirty_tile_count(), 0);
    let path = nav
        .find_path(
            Vec2::new(260., -160.),
            Vec2::new(-128., -140.),
            nav.filter(),
        )
        .unwrap();
    assert_eq!(path.links()[0].tag, 0);
    assert!(path.points().len() > 4, "{:?}", path.points());
    let mut flanker = world
        .try_query::<(&harbor::Flanker, &NavAgent2d)>()
        .unwrap()
        .iter(world)
        .next()
        .unwrap()
        .1
        .clone();
    let mut position = path.points()[0];
    let target = *path.points().last().unwrap();
    flanker.follow_path(path);
    for _ in 0..240 {
        position = flanker.advance_with_query(nav, position, 2.);
        let local = (pose.rotation.inverse() * (position - center).extend(0.)).truncate();
        assert!(!local.abs().cmplt(harbor::BARGE_SIZE * 0.5).all());
        if flanker.is_finished() {
            break;
        }
    }
    assert!(position.distance(target) < 0.01, "{position:?}");
    Ok(())
}

#[test]
fn surge_reprices_north_approach_without_rebuilding() -> DemoResult {
    let mut nav = harbor::navigation()?;
    let before = nav.view();
    let bridge = |nav: &NavMesh2dQuery| {
        nav.find_path(Vec2::new(384., 160.), START, nav.filter())
            .unwrap()
            .links()[0]
            .tag
    };
    assert_eq!(bridge(&nav), 1);
    for (active, tag, revision) in [(true, 0, 1), (false, 1, 2)] {
        assert!(harbor::set_surge(&mut nav, active)? > 0);
        assert_eq!(harbor::set_surge(&mut nav, active)?, 0);
        assert_eq!(bridge(&nav), tag);
        let view = nav.view();
        assert_eq!(
            view.admission_revision().0,
            before.admission_revision().0 + revision
        );
        assert_eq!(view.topology_revision(), before.topology_revision());
        for &tile in before.tiles().keys() {
            assert!(std::sync::Arc::ptr_eq(
                before.selected_product(tile).unwrap(),
                view.selected_product(tile).unwrap()
            ));
        }
    }
    Ok(())
}

#[test]
fn entire_barge_sweep_publishes_exact_cuts() -> DemoResult {
    let mut nav = harbor::navigation()?;
    let obstacle = NavObstacle2d::rectangle(harbor::BARGE_SIZE * 0.5).with_carve(true);
    let before = nav.view();
    assert!(before.tiles().len() > 1);
    for frame in 0..harbor::HEADINGS.len() {
        let pose = harbor::barge_pose(frame);
        let axes = pose.affine().matrix3;
        let dir = axes.x_axis.truncate();
        nav.update_obstacles([(
            &obstacle,
            nara::core::Affine2::from_cols(dir, axes.y_axis.truncate(), pose.xy()),
        )]);
        let view = nav.view();
        assert_eq!(view.dirty_tile_count(), 0, "frame {frame}");
        for (&key, tile) in before.tiles().iter() {
            let berth = key.1 == nara::nav::hodox::identity::TileCoord(2, 0);
            assert_eq!(
                std::sync::Arc::ptr_eq(tile, view.tiles().get(&key).unwrap()),
                !berth,
                "{key:?} at {frame}"
            );
        }
        assert!(!nav.contains_point(pose.xy() + dir * 40., nav.filter()));
        assert!(nav.contains_point(pose.xy() + dir.perp() * 16., nav.filter()));
    }
    Ok(())
}

#[test]
fn scripted_landings_survive_the_surge_at_capture_ticks() -> DemoResult {
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::offscreen())?;
    configure(
        &mut app,
        RenderTarget::PrimaryWindow,
        Preset::Tactical,
        true,
    )?;
    let mut last = None;
    for tick in 1..=180 {
        app.update_with_delta(FixedTime::DEFAULT_TIMESTEP)?;
        let world = app.world();
        let log = world.resource::<NavMesh2dQuery>().publications();
        for entry in log.iter().filter(|e| last.is_some_and(|s| e.1 > s)) {
            assert_eq!(entry.0, world.resource::<FixedTime>().tick());
        }
        last = log.back().map(|p| p.1);
        if ![120, 135, 162, 180].contains(&tick) {
            continue;
        }
        let world = app.world();
        runner::check_navigation(world)?;
        assert!(world.resource::<Game>().surge);
        let nav = world.resource::<NavMesh2dQuery>();
        let path = nav
            .find_path(Vec2::new(384., 160.), START, nav.filter())
            .unwrap();
        assert_eq!(path.links()[0].tag, 0, "tick {tick}");
        assert!(
            world
                .try_query::<(&NavAgent2d, &Transform)>()
                .unwrap()
                .iter(world)
                .any(|(a, t)| a.active_off_mesh_link().is_none() && t.xy().x <= 32.),
            "tick {tick}"
        );
    }
    Ok(())
}
