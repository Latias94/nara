use super::*;
use nara_asset::AssetPlugin;
use nara_core::Vec3;
use nara_ecs::Entity;
use nara_nav::prelude::*;
use nara_scene::spatial::Transform;
use std::sync::Arc;

fn point(x: f32, z: f32) -> Vec3 {
    Vec3::new(x, 0., z)
}

fn churn(app: &mut App, agents: &mut [(Entity, f32)]) {
    let world = app.world_mut().unwrap();
    let link = world
        .resource_mut::<NavMesh3dQuery>()
        .add_off_mesh_link(
            OffMeshLink3d {
                start: point(80., 150.),
                end: point(120., 150.),
                area: NavAreaId(0),
                bidirectional: true,
                tag: 1,
                cost_multiplier: 1.,
            },
            0.,
        )
        .unwrap();
    let obstacle = world
        .spawn((
            Transform::from_xyz(80., 1., 160.),
            NavObstacle3d::cylinder(1., 2.),
        ))
        .id();
    for phase in 0..3 {
        let world = app.world_mut().unwrap();
        if phase == 1 {
            assert!(
                world
                    .resource_mut::<NavMesh3dQuery>()
                    .set_off_mesh_link_policy(link, OffMeshLinkPolicy::Closed)
            );
            world.get_mut::<NavObstacle3d>(obstacle).unwrap().carve = true;
        }
        if phase == 2 {
            assert!(
                world
                    .resource_mut::<NavMesh3dQuery>()
                    .remove_off_mesh_link(link)
            );
            assert!(world.despawn(obstacle));
        }
        step(app);
        let world = app.world();
        assert_eq!(
            world.resource::<NavStepMetrics3d>().active_agents,
            agents.len()
        );
        assert_eq!(world.resource::<NavStepMetrics3d>().searches_performed, 0);
        for (id, last) in agents.iter_mut() {
            let x = world.get::<Transform>(*id).unwrap().translation.x;
            assert!(x > *last, "{id:?} stalled at {x}");
            *last = x;
        }
    }
}

#[test]
fn navigation() {
    benchmark(workload);
}

fn workload(bench: &mut Bench) {
    let mut vertices = Vec::new();
    for (a, b) in [(-200., 0.), (10., 100.), (110., 200.)] {
        vertices.extend([
            point(a, -200.),
            point(b, -200.),
            point(b, 200.),
            point(a, 200.),
        ]);
    }
    let mesh = NavMesh3dAsset::new(
        vertices,
        vec![
            [0, 1, 2],
            [0, 2, 3],
            [4, 5, 6],
            [4, 6, 7],
            [8, 9, 10],
            [8, 10, 11],
        ],
    )
    .unwrap();
    let mut app = App::new();
    app.add_plugins((AssetPlugin, Nav3dPlugin)).unwrap();
    app.insert_resource(NavMesh3dQuery::new(Arc::new(mesh)).unwrap())
        .unwrap();
    app.insert_resource(NavRepathConfig::new(256)).unwrap();
    step(&mut app);
    // Saturate the documented 1,024-entry NavPublication history ring before
    // measuring steady-state retention, mirroring how bench.soak warms queues.
    let mut empty = Vec::new();
    while app
        .world()
        .resource::<NavMesh3dQuery>()
        .publications()
        .len()
        < 1024
    {
        churn(&mut app, &mut empty);
    }
    let baseline = app.world().entity_count();
    let run = |app: &mut App, measure: Option<&mut Bench>| {
        let world = app.world_mut().unwrap();
        let mut agents = (0..2048)
            .map(|i| {
                let z = (i % 64) as f32 * 3. - 96.;
                let x = -180. + 3. * (i / 64) as f32;
                let id = world
                    .spawn((
                        Transform::from_translation(point(x, z)),
                        NavAgent3d::autonomous(point(-10., z)),
                    ))
                    .id();
                (id, x)
            })
            .collect::<Vec<_>>();
        for _ in 0..10 {
            step(app);
        }
        for (id, last) in &mut agents {
            *last = app.world().get::<Transform>(*id).unwrap().translation.x;
        }
        for _ in 0..3 {
            churn(app, &mut agents);
        }
        if let Some(bench) = measure {
            // Pure 2,048-agent crowd stepping must stay strictly zero-allocation.
            bench.steady("nav_crowd", 8, 0, 0, || {
                step(app);
                let world = app.world();
                assert_eq!(
                    world.resource::<NavStepMetrics3d>().active_agents,
                    agents.len()
                );
                assert_eq!(world.resource::<NavStepMetrics3d>().searches_performed, 0);
                for (id, last) in agents.iter_mut() {
                    let x = world.get::<Transform>(*id).unwrap().translation.x;
                    assert!(x > *last, "{id:?} stalled at {x}");
                    *last = x;
                }
            });
            // Hodox transaction / link / carve lifecycle only, independent of 2,048-agent crowd size.
            bench.steady("nav", 8, 1450, 0, || churn(app, &mut agents));
        }
        let world = app.world_mut().unwrap();
        for (id, _) in agents {
            assert!(world.despawn(id));
        }
        step(app);
        let world = app.world();
        assert!(
            world
                .resource::<NavMesh3dQuery>()
                .off_mesh_link_ids()
                .is_empty()
        );
        assert_eq!(world.entity_count(), baseline);
        assert_eq!(world.resource::<NavStepMetrics3d>().active_agents, 0);
    };
    run(&mut app, Some(bench));
    bench.soak("nav", 3, || run(&mut app, None));
}
