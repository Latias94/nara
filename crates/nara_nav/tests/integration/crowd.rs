use nara_app::{App, FixedTime};
use nara_asset::AssetPlugin;
use nara_core::Vec3;
use nara_nav::prelude::*;
use nara_scene::spatial::Transform3d;
use std::{sync::Arc, time::Instant};

#[derive(nara_ecs::Component)]
struct CitizenId(u32);

fn point(x: f32, z: f32) -> Vec3 {
    Vec3::new(x, 0., z)
}

// Tideport Phase 0, probe 6. Keep the original removal event for comparisons across versions.
fn run(n: usize) -> (Vec<(u128, NavStepMetrics3d)>, u64) {
    let mut vertices = Vec::new();
    for (a, b) in [(-340., -14.), (14., 340.)] {
        vertices.extend([
            point(a, -256.),
            point(b, -256.),
            point(b, 256.),
            point(a, 256.),
        ]);
    }
    let mesh =
        NavMesh3dAsset::new(vertices, vec![[0, 1, 2], [0, 2, 3], [4, 5, 6], [4, 6, 7]]).unwrap();
    let mut query = NavMesh3dQuery::new(Arc::new(mesh)).unwrap();
    let link = |z, area| OffMeshLink3d {
        start: point(-14., z),
        end: point(14., z),
        bidirectional: false,
        area: NavAreaId(area),
        tag: u32::from(area),
        cost_multiplier: 1.,
    };
    query.add_off_mesh_link(link(160., 0), 0.).unwrap();
    let lift = query.add_off_mesh_link(link(0., 1), 0.).unwrap();
    let mut app = App::new();
    app.add_plugins((AssetPlugin, Nav3dPlugin)).unwrap();
    let world = app.world_mut().unwrap();
    world.insert_resource(query);
    world.insert_resource(NavRepathConfig::new(256));
    let mut agents = Vec::with_capacity(n);
    for i in 0..n {
        let z = (i % 64) as f32 * 1.5 - 47.25;
        let start = point(-100. - 1.5 * (i / 64) as f32, z);
        agents.push(
            world
                .spawn((
                    CitizenId(i as u32),
                    Transform3d::from_translation(start),
                    NavAgent3d::autonomous(point(130., z)),
                ))
                .id(),
        );
    }
    let dt = FixedTime::DEFAULT_TIMESTEP;
    let ticks = n.div_ceil(256);
    app.step_fixed_batch(dt, ((ticks + 16) as u32).try_into().unwrap())
        .unwrap();
    for &e in &agents {
        assert!(
            app.world()
                .get::<NavAgent3d>(e)
                .unwrap()
                .remaining()
                .contains(&point(-14., 0.))
        );
    }
    assert!(
        app.world_mut()
            .unwrap()
            .resource_mut::<NavMesh3dQuery>()
            .remove_off_mesh_link(lift)
    );
    let mut rows = Vec::new();
    for tick in 1..=ticks + 1 {
        let now = Instant::now();
        app.step_fixed(dt).unwrap();
        let us = now.elapsed().as_micros();
        let m = *app.world().resource::<NavStepMetrics3d>();
        let active = (tick * 256).min(n);
        assert_eq!(m.active_agents, active);
        assert_eq!(
            m.searches_performed,
            n.saturating_sub((tick - 1) * 256).min(256)
        );
        rows.push((us, m));
        let mut following = 0;
        for &e in &agents {
            let agent = app.world().get::<NavAgent3d>(e).unwrap();
            assert!(!agent.is_partial() && !agent.remaining().contains(&point(-14., 0.)));
            if agent.path_status() == NavPathStatus::Following {
                assert!(agent.remaining().contains(&point(-14., 160.)));
                following += 1;
            } else {
                assert_eq!(agent.path_status(), NavPathStatus::Pending);
                assert!(!agent.has_path());
            }
        }
        assert_eq!(following, active);
    }
    let mut hash = 0u64;
    for e in agents {
        let id = app.world().get::<CitizenId>(e).unwrap().0;
        let t = app.world().get::<Transform3d>(e).unwrap();
        let v = app.world().get::<NavAgent3d>(e).unwrap().velocity();
        for x in t
            .translation
            .to_array()
            .into_iter()
            .chain(v.to_array())
            .chain(t.orientation().to_array())
        {
            hash = hash.rotate_left(7).wrapping_mul(16777619) ^ u64::from(x.to_bits() ^ id);
        }
    }
    (rows, hash)
}

#[test]
#[ignore = "manual Release timing, run with --ignored --nocapture"]
fn tideport() {
    println!("n,tick,wall_us,queue,plan,index,avoid,commit,active,searches,tested,fingerprint");
    for n in [128, 512, 1024, 2048, 4096] {
        let runs: Vec<_> = (0..5).map(|_| run(n)).collect();
        let hash = runs[0].1;
        assert!(runs.iter().all(|r| r.1 == hash));
        for i in 0..runs[0].0.len() {
            let mut samples: Vec<_> = runs.iter().map(|r| r.0[i]).collect();
            samples.sort_unstable_by_key(|r| r.0);
            let (us, m) = samples[2];
            println!(
                "{n},{},{us},{},{},{},{},{},{},{},{},{hash:x}",
                i + 1,
                m.repath_queue_us,
                m.path_planning_us,
                m.spatial_index_us,
                m.avoidance_us,
                m.motion_commit_us,
                m.active_agents,
                m.searches_performed,
                m.avoidance_neighbors_tested
            );
        }
    }
}
