use nara_app::{App, FixedTime};
use nara_core::{Ray3d, Vec3};
use nara_ecs::{ChildOf, Disabled, Entity, With, World};
use nara_gridmap_3d::{GridCellCoord as P, GridChunkCoord as C, prelude::*};
use nara_gridmap_3d_bridge::{GridMap3dPlugins, nav::*, physics::*, render::GridMapRenderProxy};
use nara_nav::{TiledNavMesh3d, TiledNavMesh3dPlugin};
use nara_physics3d::{Physics3dPlugin, PhysicsBackend, PhysicsQueryFilter3d, PhysicsWorld3d};
use nara_render_data_3d::{Mesh3d, RenderData3dPlugin};
use nara_scene::{
    FloatingOrigin3d, FloatingOriginSettings3d, WorldOriginOffset3d,
    spatial::{SpatialPlugin, Transform},
};
use std::sync::Arc;

fn settle(app: &mut App) {
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    assert!(
        app.world()
            .resource::<GridColliderDiagnostics3d>()
            .rejected
            .is_none()
    );
}
fn chunks() -> [C; 2] {
    [C::default(), C::new(1, 0, 0)]
}
fn gate(backend: PhysicsBackend) -> (App, Entity) {
    let mut app = App::new();
    let config = GridMapNavBridgeConfig {
        tile_size: 16.,
        ..Default::default()
    };
    app.insert_resource(config.create_grid().unwrap()).unwrap();
    app.add_plugins((
        SpatialPlugin,
        RenderData3dPlugin,
        Physics3dPlugin::with_backend(backend),
        TiledNavMesh3dPlugin::default(),
    ))
    .unwrap();
    app.add_plugins(GridMap3dPlugins).unwrap();
    let mut map = GridMap3d::default();
    let id = PaletteId::new(1).unwrap();
    let mut entry = GridPaletteEntry::new(id, "gate", GridBlockShape::Solid);
    entry.footprint = [3, 4, 1];
    if let VisualRepr::ProceduralBlock { uv_scale, .. } = &mut entry.visual {
        *uv_scale = 0.37;
    }
    map.insert_palette_entry(entry).unwrap();
    GridMap3dPatch::new()
        .place_piece(
            &map,
            P::new(15, 0, 2),
            GridCellValue::new(id),
            OverlapPolicy::Reject,
        )
        .unwrap()
        .apply(&mut map)
        .unwrap();
    let owner = app.world_mut().unwrap().spawn((map, config)).id();
    settle(&mut app);
    (app, owner)
}
fn proxies(w: &mut World) -> Vec<Entity> {
    w.query_filtered::<Entity, With<GridMapRenderProxy>>()
        .iter(w)
        .collect()
}
fn check(app: &mut App, owner: Entity, present: bool) -> [Entity; 2] {
    let world = app.world_mut().unwrap();
    let renders = proxies(world);
    let active = world
        .query_filtered::<Entity, With<GridCollider3d>>()
        .iter(world)
        .collect::<Vec<_>>();
    let expected = if present { 2 } else { 0 };
    assert_eq!(renders.len(), expected);
    assert_eq!(active.len(), expected);
    for e in renders {
        assert_eq!(world.get::<ChildOf>(e).unwrap().parent(), owner);
        assert!(world.get::<Mesh3d>(e).is_some());
    }
    let nav = world.resource::<TiledNavMesh3d>();
    let state = world.get::<GridMapTacticalState>(owner).unwrap();
    assert!(state.last_error.is_none(), "{:?}", state.last_error);
    assert_eq!(nav.tile_count(), expected);
    let map = world.get::<GridMap3d>(owner).unwrap();
    assert_eq!(map.cells().count(), if present { 12 } else { 0 });
    let physics = world.resource::<PhysicsWorld3d>();
    let slots = world.get::<GridMapColliders3d>(owner).unwrap();
    let origin = *world.resource::<WorldOriginOffset3d>();
    let children = chunks().map(|chunk| {
        let child = slots
            .entity(GridColliderPartitionKey {
                chunk,
                class: GridColliderClass::ConvexCompound,
                ordinal: 0,
            })
            .unwrap();
        assert_eq!(world.get::<ChildOf>(child).unwrap().parent(), owner);
        assert_eq!(world.get::<Disabled>(child).is_none(), present);
        assert_eq!(world.get::<RetiredGridCollider3d>(child).is_none(), present);
        assert_eq!(physics.body_pose(child).is_some(), present);
        if present {
            let token = map.publication_token(chunk).unwrap();
            assert_eq!(state.token(chunk), Some(&token));
            assert_eq!(slots.committed(chunk), Some(&token));
        }
        child
    });
    for x in 15..=17 {
        let top = origin.world_f64_to_local([f64::from(x) + 0.5, 4., 2.5]);
        assert_eq!(
            state
                .graph
                .span(TacticalSpanId {
                    column: ColumnCoord { a: x, b: 2 },
                    floor_substeps: 32
                })
                .is_some(),
            present
        );
        assert_eq!(nav.find_nearest_point(top, 0.05).is_some(), present);
        let hit = physics
            .cast_ray(
                top + Vec3::Y,
                Vec3::NEG_Y,
                6.,
                PhysicsQueryFilter3d::default(),
            )
            .unwrap();
        assert_eq!(
            hit.map(|h| h.entity),
            present.then_some(children[(x / 16) as usize])
        );
    }
    children
}
#[test]
fn destruction_and_paired_rollback() {
    for backend in [PhysicsBackend::Rapier, PhysicsBackend::Baryx] {
        if matches!(
            PhysicsWorld3d::try_with_backend(backend),
            Err(nara_physics3d::PhysicsError3d::BackendUnavailable(_))
        ) {
            continue;
        }
        let (mut app, owner) = gate(backend);
        let children = check(&mut app, owner, true);
        let clock = app.capture_fixed_clock().unwrap();
        let (grid, solver) = GridMapColliderCheckpoint3d::capture_pair(app.world()).unwrap();
        let mut map = app
            .world_mut()
            .unwrap()
            .get_mut::<GridMap3d>(owner)
            .unwrap();
        let token = map.publication_token(C::default()).unwrap();
        let receipt = GridMap3dPatch::new()
            .clear_cell(&map, P::new(16, 1, 2))
            .unwrap()
            .apply(&mut map)
            .unwrap();
        assert_eq!(receipt.changed_cells, 12);
        settle(&mut app);
        assert_eq!(check(&mut app, owner, false), children);
        grid.restore_pair(app.world_mut().unwrap(), &solver)
            .unwrap();
        app.restore_fixed_clock(clock).unwrap();
        let mut map = app
            .world_mut()
            .unwrap()
            .get_mut::<GridMap3d>(owner)
            .unwrap();
        assert!(!map.acknowledge(&token, ChunkDirtyDomains::ALL));
        settle(&mut app);
        assert_eq!(check(&mut app, owner, true), children);
    }
}
#[test]
fn whole_piece_streaming() {
    let (mut app, owner) = gate(Physics3dPlugin::default_backend());
    let children = check(&mut app, owner, true);
    let mut map = app
        .world_mut()
        .unwrap()
        .get_mut::<GridMap3d>(owner)
        .unwrap();
    let tokens = chunks().map(|c| map.publication_token(c).unwrap());
    for c in chunks() {
        assert!(matches!(
            map.unload_chunk(c),
            Err(GridMap3dError::ChunkPinned(_))
        ));
    }
    assert!(tokens.iter().all(|t| map.is_token_current(t)));
    let batch = map.unload_chunks(&chunks()).unwrap();
    settle(&mut app);
    assert_eq!(check(&mut app, owner, false), children);
    let mut map = app
        .world_mut()
        .unwrap()
        .get_mut::<GridMap3d>(owner)
        .unwrap();
    map.reload_chunks(batch).unwrap();
    for t in tokens {
        assert!(map.publication_token(t.chunk).unwrap().residency_gen > t.residency_gen);
        assert!(!map.acknowledge(&t, ChunkDirtyDomains::ALL));
    }
    settle(&mut app);
    assert_eq!(check(&mut app, owner, true), children);
}
#[test]
fn floating_origin_preserves_tiles_meshes_and_local_dda() {
    let (mut app, owner) = gate(Physics3dPlugin::default_backend());
    let children = check(&mut app, owner, true);
    let tiles = |w: &World| {
        w.resource::<TiledNavMesh3d>()
            .tiles()
            .map(|(c, _)| c)
            .collect::<Vec<_>>()
    };
    let coords = tiles(app.world());
    let w = app.world_mut().unwrap();
    let meshes = proxies(w)
        .into_iter()
        .map(|e| {
            (
                e,
                w.get::<Mesh3d>(e)
                    .unwrap()
                    .0
                    .inline_asset()
                    .unwrap()
                    .clone(),
            )
        })
        .collect::<Vec<_>>();
    w.resource_mut::<FloatingOriginSettings3d>()
        .rebase_threshold = 256.;
    w.spawn((FloatingOrigin3d, Transform::from_xyz(512., 0., 512.)));
    settle(&mut app);
    settle(&mut app);
    assert_eq!(check(&mut app, owner, true), children);
    let w = app.world();
    assert_eq!(tiles(w), coords);
    let origin = *w.resource::<WorldOriginOffset3d>();
    let root = w.get::<Transform>(owner).unwrap().translation;
    assert_eq!(root, Vec3::new(-512., 0., -512.));
    for (e, mesh) in meshes {
        assert!(Arc::ptr_eq(
            &mesh,
            w.get::<Mesh3d>(e).unwrap().0.inline_asset().unwrap()
        ));
        let offset = w.get::<Transform>(e).unwrap().translation;
        assert_eq!(
            uv_phase(origin.local_to_world_f64(root + offset), Vec3::X, 0.37),
            uv_phase(offset.as_dvec3().to_array(), Vec3::X, 0.37)
        );
    }
    let ray = Ray3d::new(
        origin.world_f64_to_local([16.5, 2.5, -48.25]) - root,
        Vec3::Z,
    )
    .unwrap();
    let hit = raycast_grid(w.get::<GridMap3d>(owner).unwrap(), ray, 100., None)
        .unwrap()
        .unwrap();
    assert_eq!(hit.coord, P::new(16, 2, 2));
    assert!((hit.distance - 50.25).abs() < 1e-4);
}
