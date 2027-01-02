use super::*;
use nara_core::Vec2;

#[test]
fn authored_jumps_are_rekeyed_and_sampled_in_one_publication() {
    use crate::NavLinkAnchor::World;
    let declarations = [1, 2].map(|tag| OffMeshLink2d {
        start: Vec2::splat(0.1),
        end: Vec2::splat(0.4),
        bidirectional: false,
        cost_multiplier: 1.,
        max_snap_distance: 0.,
        area: crate::NavAreaId(0),
        tag,
    });
    let mesh = NavMesh2dAsset::new(vec![Vec2::ZERO, Vec2::X, Vec2::Y], vec![[0, 1, 2]])
        .unwrap()
        .with_navigation(vec![crate::NavAreaId(0)], [1.; 64], declarations.to_vec())
        .unwrap();
    let mut bundle = mesh.bundle().clone();
    for link in bundle.links.values_mut() {
        link.traversal = hodox::filter::OffMeshKind(1);
    }
    let asset = Arc::new(NavMesh2dAsset::from_bundle(bundle).unwrap());
    let old = NavMesh2dQuery::new(asset.clone()).unwrap();
    let mut nav = NavMesh2dQuery::new(asset).unwrap();
    nav.restore_links(&old);
    assert!(nav.motions.keys().eq(old.runtime.ids.keys()));
    for id in old.off_mesh_link_ids() {
        assert_eq!(
            nav.off_mesh_link_kind(id),
            Some(crate::NavTraversalKind::Jump)
        );
        assert!(nav.set_off_mesh_link_anchors(
            id,
            World(Vec2::splat(0.2)),
            World(Vec2::splat(0.3))
        ));
    }
    let before = (nav.runtime.history.seq, nav.topology_version());
    assert!(nav.update_link_anchors(|_, _| None));
    assert_eq!(
        (nav.runtime.history.seq, nav.topology_version()),
        (before.0 + 1, before.1 + 1)
    );
    assert!(nav.motions.values().all(|m| m.ready));
}

#[test]
fn retained_location_stops_at_a_zero_gap_wall_even_on_the_next_tick() {
    let vertices = [Vec2::ZERO, Vec2::X, Vec2::Y, Vec2::Y, Vec2::X, Vec2::ONE];
    let mesh = NavMesh2dAsset::new(vertices.to_vec(), vec![[0, 1, 2], [3, 4, 5]]).unwrap();
    let nav = NavMesh2dQuery::new(Arc::new(mesh)).unwrap();
    let filter = NavQueryFilter::default();
    let start = DVec2::splat(0.75);
    let goal = DVec2::splat(0.25);
    let mut key = Some(nav.location(start, &filter).unwrap().key);
    let departure = key;
    let (wall, blocked) = nav
        .constrain_step(start, goal, &filter, &mut key, |_, _, _| {})
        .unwrap();
    assert!(blocked);
    assert_eq!(wall, DVec2::splat(0.5));
    assert_eq!(key, departure);
    assert_eq!(
        nav.constrain_step(wall, goal, &filter, &mut key, |_, _, _| {}),
        Some((wall, true))
    );
    assert_eq!(key, departure);
}

#[test]
fn distant_shared_cuts_have_positive_area_and_reciprocal_portals() {
    let origin = Vec2::new(16_777_216., 0.);
    let floor = Arc::new(
        NavMesh2dAsset::new(
            vec![
                origin,
                origin + Vec2::X * 16.,
                origin + Vec2::new(16., 8.),
                origin + Vec2::Y * 8.,
            ],
            vec![[0, 1, 2], [0, 2, 3]],
        )
        .unwrap(),
    );
    // A width smaller than one published X step must survive clipping.
    let center = origin.as_dvec2() + DVec2::new(8., 4.);
    let ring = [(-0.25, -1.), (0.25, -1.), (0.25, 1.), (-0.25, 1.)]
        .map(|(x, y)| center + DVec2::new(x, y));
    let mesh = carve(&floor, &[ring.to_vec()]).unwrap();
    let mut area = 0.;
    for (face, triangle) in mesh.triangles().iter().enumerate() {
        let [a, b, c] = triangle.map(|i| mesh.vertex(i));
        let twice_area = orient(a, b, c);
        assert!(twice_area > 0.);
        area += twice_area * 0.5;
        for (side, other) in mesh.portals(face as u32).iter().enumerate() {
            let edge = 3 * face + side;
            let [from, to] = mesh.edge(edge);
            if let Some(other) = *other {
                assert_eq!(mesh.portals((other / 3) as u32)[other % 3], Some(edge));
                assert_eq!(mesh.edge(other), [to, from]);
            } else {
                let mid = ((from + to) * 0.5 - center).abs();
                assert!(mid.x == 8. || mid.y == 4. || mid.x == 0.25 || mid.y == 1.);
            }
        }
    }
    assert!((area - 127.).abs() < 1e-8);
}

#[test]
fn rebased_precise_mesh_preserves_double_precision_vertices_during_carve() {
    for (shift, base_quad, obstacle_half) in [
        // At 16_777_216.0, f32 ULP is 2.0 so [0.25..1.75] collapses in f32 while
        // `NavMesh2dAsset::precise` retains exact DVec2 geometry.
        (
            DVec2::new(16_777_216., 16_777_216.),
            [
                Vec2::new(0.25, 0.25),
                Vec2::new(1.75, 0.25),
                Vec2::new(1.75, 1.75),
                Vec2::new(0.25, 1.75),
            ],
            DVec2::splat(0.25),
        ),
        // At 1.5e6+, sub-ULP fractional vertices diverge between f32 and precise DVec2.
        (
            DVec2::new(1_500_000., -2_000_000.),
            [
                Vec2::new(0.01, 0.02),
                Vec2::new(4.01, 0.02),
                Vec2::new(4.01, 2.02),
                Vec2::new(0.01, 2.02),
            ],
            DVec2::new(0.5, 0.25),
        ),
    ] {
        let mut floor =
            NavMesh2dAsset::new(base_quad.to_vec(), vec![[0, 1, 2], [0, 2, 3]]).unwrap();
        floor.translate_origin(shift);
        // Confirm f32 vertices actually lost precision compared to `vertex(i)`.
        assert_ne!(floor.vertices()[0].as_dvec2(), floor.vertex(0));
        let floor = Arc::new(floor);

        let min = floor.vertex(0);
        let max = floor.vertex(2);
        let center = (min + max) * 0.5;
        let ring = [
            DVec2::new(-obstacle_half.x, -obstacle_half.y),
            DVec2::new(obstacle_half.x, -obstacle_half.y),
            DVec2::new(obstacle_half.x, obstacle_half.y),
            DVec2::new(-obstacle_half.x, obstacle_half.y),
        ]
        .map(|offset| center + offset);

        let carved = carve(&floor, &[ring.to_vec()]).expect("precise carve must succeed");
        for i in 0..4u32 {
            assert_eq!(carved.vertex(i), floor.vertex(i));
        }
        let mut area = 0.;
        for (face, triangle) in carved.triangles().iter().enumerate() {
            let [a, b, c] = triangle.map(|i| carved.vertex(i));
            let twice_area = orient(a, b, c);
            assert!(twice_area > 0., "degenerate or inverted face {face}");
            area += twice_area * 0.5;
            for (side, other) in carved.portals(face as u32).iter().enumerate() {
                let edge = 3 * face + side;
                let [from, to] = carved.edge(edge);
                if let Some(other) = *other {
                    assert_eq!(carved.portals((other / 3) as u32)[other % 3], Some(edge));
                    assert_eq!(carved.edge(other), [to, from]);
                }
            }
        }
        let floor_area = (max.x - min.x) * (max.y - min.y);
        let hole_area = (2. * obstacle_half.x) * (2. * obstacle_half.y);
        assert!(
            (area - (floor_area - hole_area)).abs() < 1e-8,
            "area={area}, expected={}",
            floor_area - hole_area
        );

        // Chaining a second carve onto an already-precise carved mesh preserves precision too.
        let corner_center = min + DVec2::splat(0.125);
        let corner_ring = [(-0.05, -0.05), (0.05, -0.05), (0.05, 0.05), (-0.05, 0.05)]
            .map(|(x, y)| corner_center + DVec2::new(x, y));
        let carved_twice = carve(&carved, &[corner_ring.to_vec()]).expect("chained precise carve");
        let second_area: f64 = carved_twice
            .triangles()
            .iter()
            .map(|tri| {
                let [a, b, c] = tri.map(|i| carved_twice.vertex(i));
                orient(a, b, c) * 0.5
            })
            .sum();
        assert!((second_area - (floor_area - hole_area - 0.01)).abs() < 1e-8);
    }
}
use crate::orient_2d as orient;

// Inspect the actual replacement's reciprocal edges and preserve the producer's
// original vertex numbering for the chained precision checks.
struct Cut {
    tile: Arc<hodox::NavTile2d>,
    base: Arc<hodox::NavTile2d>,
    blockers: Vec<hodox::CarvePolygon2d>,
    vertices: Vec<DVec2>,
    triangles: Vec<[u32; 3]>,
}
impl Cut {
    fn triangles(&self) -> &[[u32; 3]] {
        &self.triangles
    }
    fn vertex(&self, i: u32) -> DVec2 {
        self.vertices[i as usize]
    }
    fn edge(&self, e: usize) -> [DVec2; 2] {
        [e % 3, (e + 1) % 3].map(|i| self.vertex(self.triangles[e / 3][i]))
    }
    fn portals(&self, face: u32) -> [Option<usize>; 3] {
        self.tile.opposite()[face as usize].map(|p| p.map(|x| x as usize))
    }
}
trait Source {
    fn base(&self) -> Arc<hodox::NavTile2d>;
    fn blockers(&self) -> Vec<hodox::CarvePolygon2d> {
        Vec::new()
    }
}
impl Source for Arc<NavMesh2dAsset> {
    fn base(&self) -> Arc<hodox::NavTile2d> {
        let vertices = (0..self.vertices().len() as u32)
            .map(|i| to_h(self.vertex(i)))
            .collect::<Vec<_>>();
        let areas = vec![hodox::filter::NavAreaId::new(0).unwrap(); self.triangles().len()];
        Arc::new(
            hodox::NavTile2d::new(
                vertices,
                self.triangles().to_vec(),
                areas,
                self.agent_profile(),
                self.wall_clearance(),
            )
            .unwrap(),
        )
    }
}
impl Source for Cut {
    fn base(&self) -> Arc<hodox::NavTile2d> {
        self.base.clone()
    }
    fn blockers(&self) -> Vec<hodox::CarvePolygon2d> {
        self.blockers.clone()
    }
}
fn carve(input: &impl Source, rings: &[Vec<DVec2>]) -> Result<Cut, hodox::CarveError> {
    let base = input.base();
    let mut vertices = base
        .vertices()
        .iter()
        .copied()
        .map(from_h)
        .collect::<Vec<_>>();
    // Normalize the fixture's rectangular source frame so the common diagonal
    // has exactly representable intersections even for sub-ULP translated inputs.
    let origin = vertices[0];
    let size = vertices[2] - origin;
    let normalized = |p: DVec2| to_h((p - origin) / size);
    let local = Arc::new(
        hodox::NavTile2d::new(
            vertices.iter().copied().map(normalized).collect::<Vec<_>>(),
            base.triangles(),
            base.areas(),
            base.profile(),
            base.wall_convention(),
        )
        .unwrap(),
    );
    let mut polygons = input.blockers();
    for ring in rings {
        polygons.push(hodox::CarvePolygon2d::new(
            ring.iter().copied().map(normalized).collect::<Vec<_>>(),
        )?);
    }
    let hodox::TileReplacement::Surface { tile, .. } =
        hodox::carve_tile_with_polygons(&local, [], &polygons, Default::default())?
    else {
        panic!("expected cut surface")
    };
    let indices: Vec<_> = tile
        .vertices()
        .iter()
        .map(|&p| {
            let p = origin + from_h(p) * size;
            vertices.iter().position(|v| *v == p).unwrap_or_else(|| {
                vertices.push(p);
                vertices.len() - 1
            }) as u32
        })
        .collect();
    let triangles = tile
        .triangles()
        .iter()
        .map(|tri| tri.map(|v| indices[v as usize]))
        .collect();
    Ok(Cut {
        tile,
        vertices,
        triangles,
        base,
        blockers: polygons,
    })
}

#[cfg(feature = "rollback")]
#[test]
fn equal_geometry_rewinds_corridor_and_history_window() {
    use crate::{NavAgent2d, rollback::NavCheckpoint2d};
    use nara_input::replay::CanonicalDigest;
    let mesh = NavMesh2dAsset::new(vec![Vec2::ZERO, Vec2::X, Vec2::Y], vec![[0, 1, 2]]).unwrap();
    let nav = NavMesh2dQuery::new(Arc::new(mesh)).unwrap();
    let plan = |q: &NavMesh2dQuery| {
        q.find_path(Vec2::splat(0.1), Vec2::splat(0.3), &Default::default())
            .unwrap()
    };
    let saved = plan(&nav);
    let mut world = nara_ecs::World::new();
    world.insert_resource(nav);
    let cp = NavCheckpoint2d::capture(&world, |_| true);
    let digest = |w: &nara_ecs::World| {
        let mut d = CanonicalDigest::new("history");
        NavCheckpoint2d::write_digest(w, |_| None, &mut d).unwrap();
        d.finish()
    };
    let initial = digest(&world);
    let future = {
        let mut q = world.resource_mut::<NavMesh2dQuery>();
        let mut filter = NavQueryFilter::default();
        filter.set_area_cost(crate::NavAreaId(0), 2.).unwrap();
        for _ in 0..512 {
            q.set_filter(filter.clone());
            q.set_filter(Default::default());
        }
        assert!(q.pull_funnel(&saved).is_some());
        q.set_filter(filter);
        q.set_filter(Default::default());
        assert!(q.pull_funnel(&saved).is_none());
        plan(&q)
    };
    assert_ne!(digest(&world), initial);
    assert_eq!(future, saved);
    let agent = |path| {
        let mut a = NavAgent2d::default();
        a.follow_path(path);
        a
    };
    assert!(!agent(saved.clone()).checkpoint_eq(&agent(future.clone())));
    let bytes = crate::portable::export_2d(&world, &[]).unwrap();
    let rolled = digest(&world);
    crate::portable::import_2d(&mut world, &[], &bytes, Default::default()).unwrap();
    assert_eq!(digest(&world), rolled);
    cp.restore(&mut world);
    let q = world.resource::<NavMesh2dQuery>();
    assert_eq!(digest(&world), initial);
    assert!(q.pull_funnel(&saved).is_some());
    assert!(q.pull_funnel(&future).is_none());
}

fn crossing(y: f32) -> OffMeshLink2d {
    OffMeshLink2d {
        start: Vec2::new(0.1, y),
        end: Vec2::new(0.4, y),
        bidirectional: false,
        cost_multiplier: 1.,
        max_snap_distance: 0.,
        area: crate::NavAreaId(0),
        tag: 77,
    }
}
fn floor() -> NavMesh2dAsset {
    NavMesh2dAsset::new(vec![Vec2::ZERO, Vec2::X, Vec2::Y], vec![[0, 1, 2]]).unwrap()
}
#[cfg(feature = "rollback")]
#[test]
fn unsampled_rebind_retains_last_published_dock_after_restore() {
    use crate::NavLinkAnchor::World;
    let mut nav = NavMesh2dQuery::new(Arc::new(floor())).unwrap();
    let id = nav.add_off_mesh_link(crossing(0.1)).unwrap();
    let b = crossing(0.2);
    let c = crossing(0.3);
    assert!(nav.set_off_mesh_link_anchors(id, World(b.start), World(b.end)));
    assert!(nav.update_link_anchors(|_, _| None));
    assert!(nav.set_off_mesh_link_anchors(id, World(c.start), World(c.end)));
    let mut world = nara_ecs::World::new();
    world.insert_resource(nav.clone());
    let data = crate::portable::export_2d(&world, &[]).unwrap();
    crate::portable::import_2d(&mut world, &[], &data, Default::default()).unwrap();
    for mut q in [nav, world.remove_resource::<NavMesh2dQuery>().unwrap()] {
        let id = q.off_mesh_link_ids()[0];
        assert_eq!(
            q.view().policy(q.runtime.ids[&id]),
            Some(OffMeshLinkPolicy::Closed.into())
        );
        assert_eq!(q.add_off_mesh_link(b), Err(NavQueryError::DuplicateLink));
        q.add_off_mesh_link(crossing(0.1)).unwrap();
        assert!(q.update_link_anchors(|_, _| None));
        q.add_off_mesh_link(b).unwrap();
    }
}
#[test]
fn planar_reload_preserves_only_explicit_kind_overrides() {
    use crate::NavTraversalKind::*;
    let mesh = floor()
        .with_navigation(vec![crate::NavAreaId(0)], [1.; 64], vec![crossing(0.1)])
        .unwrap();
    let mut bundle = mesh.bundle().clone();
    bundle.links.values_mut().next().unwrap().traversal = hodox::filter::OffMeshKind(1);
    let mut old =
        NavMesh2dQuery::new(Arc::new(NavMesh2dAsset::from_bundle(bundle).unwrap())).unwrap();
    let id = old.off_mesh_link_ids()[0];
    for explicit in [false, true] {
        if explicit {
            assert!(old.set_off_mesh_link_kind(id, Jump));
        }
        let mut fresh = NavMesh2dQuery::new(Arc::new(mesh.clone())).unwrap();
        fresh.restore_links(&old);
        assert_eq!(
            fresh.off_mesh_link_kind(id),
            Some(if explicit { Jump } else { Linear })
        );
        assert_eq!(fresh.off_mesh_link_revision(id), Some(u64::from(!explicit)));
    }
}

#[cfg(feature = "rollback")]
#[test]
fn same_faces_with_different_unit_rates_have_distinct_checkpoint_digests() {
    let nav = NavMesh2dQuery::new(Arc::new(floor())).unwrap();
    let sample = |cost| {
        let mut filter = NavQueryFilter::default();
        filter.set_area_cost(crate::NavAreaId(0), cost).unwrap();
        let path = nav
            .find_path(Vec2::splat(0.1), Vec2::splat(0.3), &filter)
            .unwrap();
        let mut d = nara_input::replay::CanonicalDigest::new("corridor");
        path.write_digest(Some(&nav), &mut d).unwrap();
        (path.corridor.surfaces().collect::<Vec<_>>(), d.finish())
    };
    let (keys, a) = sample(2.);
    let (other, b) = sample(3.);
    assert_eq!(keys, other);
    assert_ne!(a, b);
}

#[test]
fn equal_obstacles_bind_once_each_across_motion_and_a_simultaneous_rebase() {
    use hodox::identity::{IslandId, TileCoord};
    let mut q = NavMesh2dQuery::new(Arc::new(floor())).unwrap();
    let id = IslandId(9);
    let coord = TileCoord(0, 0);
    let tile = q.view().tile(coord).unwrap().clone();
    let pose = |x| hodox::IslandPose2d::new(hodox::verim::DVec2::X * x, 0.).unwrap();
    q.mount_island(id, pose(2.)).unwrap();
    q.mount_tile_on_island(id, coord, tile).unwrap();
    let shape = crate::NavObstacle2d::rectangle(Vec2::splat(0.03125)).with_carve(true);
    let input = (
        &shape,
        nara_core::Affine2::from_translation(Vec2::new(2.375, 0.125)),
    );
    q.update_obstacles_on_island(id, [input]);
    let first = q.runtime.obstacles[0].clone();
    q.set_island_pose(id, pose(2.25)).unwrap();
    q.update_obstacles_on_island(id, [input, input]);
    assert_eq!(q.runtime.obstacles[0], first);
    assert_ne!(q.runtime.obstacles[1], first);
    let mut next = q.footprints.clone();
    next.truncate(1);
    next[0].center.x -= 10.;
    let scratch_capacity = next.capacity();
    q.sync_origin(-DVec2::X * 10.);
    q.set_ecs_carves(&mut next);
    assert!(
        next.capacity() >= scratch_capacity,
        "set_ecs_carves must preserve caller scratch capacity"
    );
    assert_eq!(q.runtime.obstacles, [first]);
    assert!(!q.contains_point(Vec2::new(-7.375, 0.125), q.filter()));
}

#[test]
fn avoidance_and_carving_bind_equal_entities_independently_and_drop_retired_decks() {
    use hodox::{
        IslandPose2d,
        identity::{IslandId, TileCoord},
        verim::DVec2 as H,
    };
    use nara_scene::spatial::Transform;
    let mut app = nara_app::App::new();
    app.add_plugins((nara_asset::AssetPlugin, crate::Nav2dPlugin))
        .unwrap();
    let mut nav = NavMesh2dQuery::new(Arc::new(
        NavMesh2dAsset::new(
            vec![Vec2::ZERO, Vec2::X * 8., Vec2::Y * 8.],
            vec![[0, 1, 2]],
        )
        .unwrap(),
    ))
    .unwrap();
    let id = IslandId(7);
    let coord = TileCoord(0, 0);
    let tile = nav.view().tile(coord).unwrap().clone();
    nav.mount_island(id, IslandPose2d::new(H::X * 12., 0.).unwrap())
        .unwrap();
    nav.mount_tile_on_island(id, coord, tile).unwrap();
    app.insert_resource(nav).unwrap();
    let spawn = |app: &mut nara_app::App| {
        app.world_mut()
            .unwrap()
            .spawn((
                Transform::from_xy(15., 1.),
                crate::NavObstacle2d::circle(0.03125)
                    .with_carve(true)
                    .on_island(id),
            ))
            .id()
    };
    let a = spawn(&mut app);
    let dt = std::time::Duration::from_millis(20);
    app.step_fixed(dt).unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<NavMesh2dQuery>()
        .set_island_pose(id, IslandPose2d::new(H::X * 13., 0.).unwrap())
        .unwrap();
    let b = spawn(&mut app);
    app.step_fixed(dt).unwrap();
    let history = app.world().resource::<crate::NavSteeringState2d>();
    let nav = app.world().resource::<NavMesh2dQuery>();
    for (e, x) in [(a, 16.), (b, 15.)] {
        let p = Vec2::new(x, 1.);
        assert_eq!(history.previous[&e], p);
        assert!(!nav.contains_point(p, nav.filter()));
    }
    app.world_mut().unwrap().despawn(a);
    app.step_fixed(dt).unwrap();
    let mut nav = app.world_mut().unwrap().resource_mut::<NavMesh2dQuery>();
    assert!(nav.contains_point(Vec2::new(16., 1.), nav.filter()));
    assert!(!nav.contains_point(Vec2::new(15., 1.), nav.filter()));
    nav.unmount_island(id).unwrap();
    app.step_fixed(dt).unwrap();
    let history = app.world().resource::<crate::NavSteeringState2d>();
    assert!(history.previous.is_empty() && history.attachments.is_empty());
}

#[test]
fn rejected_moves_preserve_every_dock_in_a_dependency_chain() {
    use crate::NavLinkAnchor::World;
    let mut nav = NavMesh2dQuery::new(Arc::new(floor())).unwrap();
    let [a, b, _] = [0.1, 0.2, 0.3].map(|y| nav.add_off_mesh_link(crossing(y)).unwrap());
    for (id, y) in [(a, 0.2), (b, 0.3)] {
        let link = crossing(y);
        assert!(nav.set_off_mesh_link_anchors(id, World(link.start), World(link.end)));
    }
    nav.update_link_anchors(|_, _| None);
    for (id, y) in [(a, 0.1), (b, 0.2)] {
        assert_eq!(nav.links[&id].start.position, crossing(y).start.as_dvec2());
        assert_eq!(
            nav.add_off_mesh_link(crossing(y)),
            Err(NavQueryError::DuplicateLink)
        );
    }
}

#[test]
fn planar_docks_swap_atomically_despite_a_competing_move() {
    use crate::NavLinkAnchor::World;
    let mut nav = NavMesh2dQuery::new(Arc::new(floor())).unwrap();
    let [spoiler, a, b] = [0.1, 0.2, 0.3].map(|y| nav.add_off_mesh_link(crossing(y)).unwrap());
    for (id, y) in [(spoiler, 0.2), (a, 0.3), (b, 0.2)] {
        let link = crossing(y);
        assert!(nav.set_off_mesh_link_anchors(id, World(link.start), World(link.end)));
    }
    assert!(nav.update_link_anchors(|_, _| None));
    for (id, y) in [(spoiler, 0.1), (a, 0.3), (b, 0.2)] {
        assert_eq!(nav.links[&id].start.position, crossing(y).start.as_dvec2());
        assert_eq!(nav.motions[&id].ready, id != spoiler);
    }
}

#[test]
fn manual_revalidation_applies_the_agents_area_mask_after_a_carve() {
    let mut nav = NavMesh2dQuery::new(Arc::new(floor())).unwrap();
    let start = Vec2::splat(0.1);
    let path = nav
        .find_path(start, Vec2::new(0.5, 0.1), nav.filter())
        .unwrap();
    let mut agent = crate::NavAgent2d::default();
    agent.follow_path(path);
    agent.area_mask = crate::NavAreaMask::NONE;
    nav.carve_revision = Arc::new(());
    assert_eq!(agent.advance_with_query(&nav, start, 0.2), start);
    agent.area_mask = crate::NavAreaMask::ALL;
    assert!(agent.advance_with_query(&nav, start, 0.2).x > start.x);
}

#[test]
fn only_bound_bidirectional_crossings_survive_rounded_coincident_endpoints() {
    let mesh = NavMesh2dAsset::new(vec![Vec2::ZERO, Vec2::X, Vec2::Y], vec![[0, 1, 2]]).unwrap();
    let mut nav = NavMesh2dQuery::new(Arc::new(mesh)).unwrap();
    let id = nav
        .add_off_mesh_link(OffMeshLink2d {
            start: Vec2::splat(0.125),
            end: Vec2::splat(0.375),
            bidirectional: true,
            cost_multiplier: 1.,
            max_snap_distance: 0.,
            area: crate::NavAreaId(0),
            tag: 1,
        })
        .unwrap();
    let shift = Vec2::splat(16_777_216.);
    nav.sync_origin(shift.as_dvec2());
    let saved = crate::ActiveOffMeshLink2d {
        id,
        start: shift,
        end: shift,
        progress: 0.5,
        tag: 1,
        area: crate::NavAreaId(0),
    };
    let bound = nav.resolve_crossing(&saved, true, nav.filter()).unwrap();
    assert_eq!(bound.anchors.map(DVec2::as_vec2), [shift; 2]);
    assert!(nav.resolve_crossing(&saved, false, nav.filter()).is_none());
}

#[test]
fn carving_charges_staged_tiles_and_defers_a_failed_group_once() {
    use hodox::verim::DVec2 as Point;
    let mesh = NavMesh2dAsset::new_tiled(
        vec![
            Vec2::ZERO,
            Vec2::new(8., 0.),
            Vec2::new(8., 4.),
            Vec2::new(0., 4.),
        ],
        vec![[0, 1, 2], [0, 2, 3]],
        Vec2::ZERO,
        4.,
    )
    .unwrap();
    let mut query = NavMesh2dQuery::new(Arc::new(mesh)).unwrap();
    query.begin_tick(7);
    let runtime = &mut query.runtime;
    let obstacle = hodox::DynamicObstacle::aabb(Point::new(3.5, 1.5), Point::new(4.5, 2.5));
    runtime
        .replace_obstacles(std::iter::once(obstacle))
        .unwrap();
    let before = runtime.history.seq;
    let empty = runtime.carve(0).unwrap();
    assert_eq!(empty.tick, 7);
    assert!(empty.publications.is_empty() && empty.deferred.is_empty());
    let limits = hodox::CarveBudget {
        max_output_faces: 0,
        ..Default::default()
    };
    let failed = runtime.carve_with_limits(32, limits).unwrap();
    assert_eq!(failed.deferred.len(), 1);
    assert!(failed.publications.is_empty());
    let staged = runtime.carve(1).unwrap();
    assert!(staged.publications.is_empty() && staged.deferred.is_empty());
    assert_eq!(runtime.history.seq, before);
    let published = runtime.carve(1).unwrap();
    assert_eq!(published.publications.len(), 1);
    assert_eq!(runtime.history.seq, before + 1);
    assert_eq!(query.view().dirty_tile_count(), 0);
}

#[test]
fn deferred_carve_group_never_starves_higher_deferral_group_in_same_tick() {
    use hodox::verim::DVec2 as Point;
    let mesh = NavMesh2dAsset::new_tiled(
        vec![
            Vec2::ZERO,
            Vec2::new(16., 0.),
            Vec2::new(16., 4.),
            Vec2::new(0., 4.),
        ],
        vec![[0, 1, 2], [0, 2, 3]],
        Vec2::ZERO,
        4.,
    )
    .unwrap();
    let mut query = NavMesh2dQuery::new(Arc::new(mesh)).unwrap();
    let runtime = &mut query.runtime;
    // Dirty tile (3, 0) (Group B) and defer it twice so its deferral_count = 2.
    let obs_b = hodox::DynamicObstacle::aabb(Point::new(13.5, 1.5), Point::new(14.5, 2.5));
    runtime
        .replace_obstacles(std::iter::once(obs_b.clone()))
        .unwrap();
    let zero_limits = hodox::CarveBudget {
        max_output_faces: 0,
        ..Default::default()
    };
    assert_eq!(
        runtime
            .carve_with_limits(1, zero_limits)
            .unwrap()
            .deferred
            .len(),
        1
    );
    assert_eq!(
        runtime
            .carve_with_limits(1, zero_limits)
            .unwrap()
            .deferred
            .len(),
        1
    );
    // Now dirty tile (0, 0) (Group A, deferral_count = 0) with 6 scattered boxes so Group A
    // exceeds `max_output_faces: 12` while Group B (1 box) fits cleanly.
    let mut all = vec![obs_b];
    for i in 0..6 {
        let x = 0.4 + i as f64 * 0.55;
        let y = if i % 2 == 0 { 0.8 } else { 2.4 };
        all.push(hodox::DynamicObstacle::aabb(
            Point::new(x, y),
            Point::new(x + 0.3, y + 0.3),
        ));
    }
    runtime.replace_obstacles(all.into_iter()).unwrap();
    let tight = hodox::CarveBudget {
        max_output_faces: 32,
        ..Default::default()
    };
    let report = runtime.carve_with_limits(8, tight).unwrap();
    assert_eq!(
        report.deferred.len(),
        1,
        "complex group A should defer under tight max_output_faces"
    );
    assert_eq!(
        report.publications.len(),
        1,
        "group B (deferral_count = 2) must publish in the same tick instead of starving behind group A"
    );
}
