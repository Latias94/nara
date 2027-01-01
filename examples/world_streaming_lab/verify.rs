use super::*;
use nara::{
    render_wgpu::OffscreenRunner,
    scene::{ChunkEntityState, OwnershipTarget},
};
use showcase_capture::{capture_shot, prepare_output_dir};
use std::{
    path::Path,
    time::{Duration, Instant},
};

fn single(sim: &Session, slot: usize) -> Entity {
    let w = sim.world();
    let expected = uuid(HOME, slot);
    let mut matches = w
        .iter_entities()
        .filter(|e| e.get::<EntityIdentity>() == Some(&EntityIdentity(expected)));
    let e = matches.next().expect("missing live unit").id();
    assert!(matches.next().is_none(), "duplicate unit {slot}");
    assert_eq!(sim.actor(slot).unwrap().entity, e);
    e
}
fn check_owner(sim: &Session, i: usize) -> Entity {
    let e = single(sim, DRONE);
    let owner = sim.instance(i).unwrap();
    assert_eq!(
        sim.actor(DRONE).unwrap().owner,
        OwnershipTarget::Region(region(i))
    );
    assert_eq!(sim.world().get::<SceneMember>(e), Some(&SceneMember(owner)));
    assert_eq!(
        sim.manager().entities(owner).unwrap()[&uuid(HOME, DRONE)],
        e
    );
    assert!(sim.manager().is_persistent_world_entity(single(sim, ROVER)));
    assert_eq!(sim.position(DRONE), Some(sim.anchor() + WING));
    e
}
fn check_mutation(sim: &Session, i: usize) {
    assert!(sim.ledger().is_despawned(region(i), uuid(i, CACHE)));
    assert!(matches!(
        sim.ledger().entity_state(region(i), uuid(i, SIGNAL)),
        Some(ChunkEntityState::Mutated { state, .. }) if state["link"] == "up"
    ));
    assert!(sim.prop(i, CACHE).is_none());
    assert!(
        !sim.world()
            .iter_entities()
            .any(|e| e.get::<EntityIdentity>() == Some(&EntityIdentity(uuid(i, CACHE))))
    );
    assert!(sim.lit(i));
}
fn settle(sim: &mut Session, expected: &[usize]) -> DemoResult<bool> {
    let previous = sim.actor(DRONE).map(|a| a.entity);
    let mut partial = false;
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        sim.advance(Vec3::ZERO)?;
        if let Some(entity) = previous {
            assert_eq!(single(sim, DRONE), entity);
        }
        let (ready, loading, done, total) = sim.progress();
        partial |= done == 2 && total > done;
        if ready == expected.len()
            && loading == 0
            && expected.iter().all(|&i| sim.instance(i).is_some())
        {
            return Ok(partial);
        }
        if Instant::now() > deadline {
            return Err(format!(
                "timeout waiting for {expected:?}, ready={ready} loading={loading}"
            )
            .into());
        }
        std::thread::yield_now();
    }
}
fn travel(sim: &mut Session, x: f32, escort: Entity) -> DemoResult {
    for _ in 0..300 {
        let distance = x - sim.anchor().x;
        if distance == 0. {
            return Ok(());
        }
        sim.advance(Vec3::X * distance.clamp(-0.25, 0.25))?;
        assert_eq!(single(sim, DRONE), escort);
    }
    Err("rover stalled".into())
}
fn migrate(lab: &mut Lab) -> DemoResult {
    let sim = &mut lab.sim;
    let escort = check_owner(sim, HOME);
    let origin = sim.instance(HOME).unwrap();
    sim.collect()?;
    check_mutation(sim, HOME);
    travel(sim, 22., escort)?;
    settle(sim, &[2, EAST, 8])?;
    // The partition releases its index before budgeted retirement finishes.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !sim.manager().lifecycle_state(origin).is_unloaded() {
        assert!(Instant::now() < deadline, "origin never retired");
        sim.advance(Vec3::ZERO)?;
        assert_eq!(single(sim, DRONE), escort);
    }
    assert!(sim.ledger().active_instance(region(HOME)).is_none());
    assert_eq!(check_owner(sim, EAST), escort);
    sim.collect()?;
    check_mutation(sim, EAST);
    assert_eq!(sim.mutations(), (2, 2));
    println!(
        "origin=Unloaded escort=Region(1,0) live=1 rover=PersistentWorld collected=2 activated=2"
    );
    Ok(())
}
fn round_trip(lab: &mut Lab) -> DemoResult {
    let escort = check_owner(&lab.sim, EAST);
    travel(&mut lab.sim, 17., escort)?;
    settle(&mut lab.sim, &[2, HOME, EAST, 8])?;
    assert!(lab.sim.ledger().chunk_visit_count(region(HOME)) >= 2);
    assert_eq!(check_owner(&lab.sim, EAST), escort);
    check_mutation(&lab.sim, HOME);
    check_mutation(&lab.sim, EAST);
    let expected = lab.sim.snapshot()?;
    let world = lab.sim.world().id();
    lab.save()?;
    assert!(lab.bytes > 64);
    // Change the old world after saving. The restored pose must come from NSAV.
    travel(&mut lab.sim, 19., escort)?;
    lab.restore()?;
    assert_ne!(world, lab.sim.world().id());
    assert_eq!(lab.sim.ledger().snapshot(), expected);
    assert!(lab.sim.instance(EAST).is_none());
    assert_eq!(lab.sim.anchor(), Vec3::X * 17.);
    settle(&mut lab.sim, &[2, HOME, EAST, 8])?;
    check_owner(&lab.sim, EAST);
    for i in [HOME, EAST] {
        check_mutation(&lab.sim, i);
    }
    assert_eq!(lab.sim.mutations(), (2, 2));
    println!(
        "origin=Reloaded escort=Region(1,0) live=1 NSAV v1 restored={} bytes ledger=exact anchor=(17,0,0)",
        lab.bytes
    );
    Ok(())
}
#[cfg(feature = "world-3d")]
fn check_streaming(sim: &Session, detail: usize, edges: usize, cutouts: usize, retired: bool) {
    let d = sim.world().resource::<WorldStreamingDiagnostics>();
    assert_eq!(
        (d.mounted_chunks, d.pending_chunks, d.hlod_active_chunks),
        (9, 0, 9 - detail)
    );
    assert_eq!(
        (
            d.active_terrain_tiles,
            d.stitched_apron_edges,
            d.active_vista_cutouts
        ),
        (detail, edges, cutouts)
    );
    assert_eq!(d.approximated_vista_cutouts, 0);
    assert_eq!(d.retired_chunks > 0, retired);
}

pub fn run(dir: Option<&Path>) -> DemoResult {
    let dir = prepare_output_dir(dir)?;
    let (gpu, config) = showcase_verify::request_offscreen()?;
    println!("adapter={}", gpu.adapter().get_info().name);
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::offscreen())?;
    let mut builder = OffscreenRunner::builder(gpu, app, EXTENT, config)?;
    let target = RenderTarget::Image(builder.primary_image().image());
    configure(builder.app_mut(), target, true)?;
    let mut runner = builder.start()?;
    let mut images: Vec<Vec<u8>> = vec![];
    for (camera, name) in [
        "streaming_grid_overview.png",
        "streaming_region_migrate.png",
        "streaming_nsav_restored.png",
    ]
    .into_iter()
    .enumerate()
    {
        runner.runtime_mut().apply_command(move |w: &mut World| {
            w.resource_mut::<View>().camera = camera;
            let mut lab = w.non_send_mut::<Lab>();
            match camera {
                0 => {
                    let budget = lab.sim.world().resource::<SceneWorkBudget>();
                    assert_eq!(*budget, SceneWorkBudget::deterministic(1, 2, 3));
                    assert!(
                        settle(&mut lab.sim, &[1, 3, HOME, EAST, 7]).unwrap(),
                        "missing two-row preparation step"
                    );
                    check_owner(&lab.sim, HOME);
                    println!(
                        "budget=1 column/2 rows per tick partial_prepare=true loaded=5 unloaded=4"
                    );
                }
                1 => migrate(&mut lab).unwrap(),
                _ => round_trip(&mut lab).unwrap(),
            }
            #[cfg(feature = "world-3d")]
            match camera {
                0 => check_streaming(&lab.sim, 5, 4, 3, false),
                1 => check_streaming(&lab.sim, 3, 2, 1, true),
                _ => check_streaming(&lab.sim, 4, 3, 2, false),
            }
        })?;
        let rgba = capture_shot(&mut runner, EXTENT, 3, Duration::ZERO, dir.as_deref(), name)?;
        let repeat = capture_shot(&mut runner, EXTENT, 0, Duration::ZERO, None, name)?;
        #[cfg(feature = "world-3d")]
        for _ in 0..3 {
            let frame = runner.step(Duration::ZERO)?;
            let work = &frame.report.work;
            assert_eq!(
                (work.created_buffer_calls, work.created_texture_calls),
                (0, 0),
                "steady GPU allocations in {name}"
            );
        }
        assert!(rgba == repeat, "unstable pixels in {name}");
        let mut diffs = Vec::new();
        for prior in &images {
            let pixels = rgba
                .as_chunks::<4>()
                .0
                .iter()
                .zip(prior.as_chunks::<4>().0.iter())
                .filter(|(a, b)| (0..3).any(|c| a[c].abs_diff(b[c]) > 12))
                .count();
            assert!(pixels > 60000, "insufficient visual change");
            diffs.push(pixels);
        }
        println!("{name} 1280x720 repeat=identical changed_pixels={diffs:?}");
        images.push(rgba);
    }
    // Return the escort to its home placement and overwrite the same slot.
    // This path has no inbound record for the drone.
    runner.runtime_mut().apply_command(|w: &mut World| {
        let mut lab = w.non_send_mut::<Lab>();
        let escort = check_owner(&lab.sim, EAST);
        travel(&mut lab.sim, 4., escort).unwrap();
        assert_eq!(check_owner(&lab.sim, HOME), escort);
        lab.save().unwrap();
        lab.restore().unwrap();
        settle(&mut lab.sim, &[1, HOME, EAST, 7]).unwrap();
        assert_eq!(lab.sim.anchor(), Vec3::X * 4.);
        check_owner(&lab.sim, HOME);
        check_mutation(&lab.sim, HOME);
        println!("slot_overwrite=ok escort=Region(0,0) live=1 anchor=(4,0,0)");
    })?;
    runner.finish()?;
    Ok(())
}

#[cfg(all(test, feature = "world-3d"))]
#[test]
fn headless_streaming_trip_and_save_restore() {
    let mut lab = Lab::new().unwrap();
    assert!(settle(&mut lab.sim, &[1, 3, HOME, EAST, 7]).unwrap());
    check_streaming(&lab.sim, 5, 4, 3, false);
    migrate(&mut lab).unwrap();
    check_streaming(&lab.sim, 3, 2, 1, true);
    round_trip(&mut lab).unwrap();
    check_streaming(&lab.sim, 4, 3, 2, false);
}
