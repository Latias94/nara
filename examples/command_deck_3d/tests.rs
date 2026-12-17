use super::*;
#[derive(Resource, Default)]
struct Keys(Vec<(KeyCode, ButtonTransitionPhase)>);
fn inject(mut keys: ResMut<Keys>, mut edges: MessageWriter<InputEdge>) {
    for (key, phase) in keys.0.drain(..) {
        edges.write(InputEdge::primary(InputEdgeKind::Key { key, phase }));
    }
}
#[test]
fn switches_views_and_stencils_while_frozen() -> DemoResult {
    use ButtonTransitionPhase::{Pressed, Released};
    use KeyCode::*;
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::offscreen())?;
    configure(&mut app, RenderTarget::PrimaryWindow)?;
    app.init_resource::<Keys>()?
        .add_systems(First, inject.before(InputSet::ProjectInput))?;
    let step = FixedTime::DEFAULT_TIMESTEP;
    let tap = |app: &mut App, key| -> DemoResult {
        app.world_mut()?
            .resource_mut::<Keys>()
            .0
            .extend([(key, Pressed), (key, Released)]);
        app.update_with_delta(step)?;
        Ok(())
    };
    app.update_with_delta(step)?;
    tap(&mut app, Space)?;
    let frozen = app.world().resource::<VirtualTime>().elapsed_seconds();
    for (i, key) in [Digit1, Digit2, Digit3, Digit4].into_iter().enumerate() {
        tap(&mut app, key)?;
        let w = app.world();
        for (view, cam) in w.try_query::<(&View, &Camera3d)>().unwrap().iter(w) {
            assert_eq!(cam.enabled, view.0 == i || view.0 == 4);
            assert!(cam.normalized_viewport.is_none());
        }
        assert_eq!(w.resource::<Hud>().title, LABELS[i]);
    }
    for (key, visible) in [(Digit0, false), (KeyQ, true)] {
        tap(&mut app, key)?;
        tap(&mut app, KeyD)?;
        let w = app.world();
        assert!(w.resource::<Hud>().quad);
        assert_eq!(
            w.try_query::<&Camera3d>()
                .unwrap()
                .iter(w)
                .filter(|c| c.enabled && c.normalized_viewport.is_some())
                .count(),
            4
        );
        assert_eq!(
            w.try_query::<(&Decal3d, &InheritedVisibility)>()
                .unwrap()
                .iter(w)
                .filter(|(_, v)| v.get() == visible)
                .count(),
            DECAL_COUNT
        );
    }
    let pod_color = |world: &World| {
        let mesh = world
            .try_query::<&MultiMesh3d>()
            .unwrap()
            .single(world)
            .unwrap();
        mesh.instances.as_slice()[0].color
    };
    let frozen_color = pod_color(app.world());
    tap(&mut app, KeyT)?;
    assert!(app.world().resource::<Deck>().heatmap);
    assert_ne!(pod_color(app.world()), frozen_color);
    assert_eq!(
        app.world().resource::<VirtualTime>().elapsed_seconds(),
        frozen
    );
    tap(&mut app, Space)?;
    app.update_with_delta(step)?;
    assert!(app.world().resource::<VirtualTime>().elapsed_seconds() > frozen);
    Ok(())
}
