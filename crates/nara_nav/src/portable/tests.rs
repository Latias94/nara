use super::*;
use glam::Vec3;
#[test]
fn interning_uses_first_encounter_and_preserves_aliases() {
    let encode = |reverse: bool| {
        let mut writer = Writer::new(&[], 3).unwrap();
        let mut tokens = (0..128).map(|_| Arc::new(())).collect::<Vec<_>>();
        let mut handles = (0..128)
            .map(|_| OffMeshLinkId::allocate().unwrap())
            .collect::<Vec<_>>();
        if reverse {
            tokens.reverse();
            handles.reverse();
        }
        for i in (0..128).chain((0..128).rev()) {
            writer.put(&tokens[i]).unwrap();
            writer.put(&handles[i]).unwrap();
            writer
                .publication(if reverse { 127 - i as u64 } else { i as u64 })
                .unwrap();
        }
        assert_eq!(writer.indices.tokens.len(), 128);
        assert_eq!(writer.indices.links.len(), 128);
        assert_eq!(writer.indices.publications.len(), 128);
        writer.finish().unwrap()
    };
    assert_eq!(encode(false), encode(true));
}
#[test]
fn writer_and_reader_share_row_entity_and_cumulative_limits() {
    let mut w = Writer::new(&[], 3).unwrap();
    assert!(matches!(w.put(&vec![0u8; MAX_ROWS + 1]), Err(Limit)));
    assert!(matches!(w.count::<(usize, u8)>(MAX_ROWS + 1), Err(Limit)));
    let mut budget = BinaryBudget::default();
    charge_rows(&mut budget, MAX_ROWS, 64).unwrap();
    assert!(matches!(
        charge_rows(&mut budget, MAX_ROWS + 1, 64),
        Err(Limit)
    ));
    let values = vec![3u8; MAX_ROWS];
    w.put(&values).unwrap();
    let bytes = w.finish().unwrap();
    let mut r = Reader::new(&bytes, &[], 3, Default::default()).unwrap();
    assert_eq!(r.get::<Vec<u8>>().unwrap(), values);
    let mut w = Writer::new(&[], 3).unwrap();
    w.budget
        .charge(BinaryLimits::default().max_total_bytes - 64)
        .unwrap();
    assert!(matches!(w.put(&vec![1u64; 2]), Err(Limit)));
    #[cfg(feature = "2d")]
    {
        let entities = vec![Entity::PLACEHOLDER; MAX_ROWS + 1];
        assert!(matches!(export_2d(&World::new(), &entities), Err(Limit)));
        assert!(matches!(
            Reader::new(&bytes, &entities, 3, Default::default()),
            Err(Limit)
        ));
    }
}
#[test]
fn shared_product_charges_every_reconstruction_on_both_sides() {
    let mesh = Arc::new(tiles(0.).next().unwrap().1.mesh().clone());
    let a = NavMesh3dQuery::new(mesh.clone()).unwrap();
    let b = NavMesh3dQuery::new(mesh).unwrap();
    let mut w = Writer::new(&[], 3).unwrap();
    a.write_host(&mut w).unwrap();
    let first = w.budget.used();
    b.write_host(&mut w).unwrap();
    let work = w.budget.used();
    assert!(work > first);
    let data = w.finish().unwrap();
    let total = work + data.len() as u64;
    for limit in [total - 1, total] {
        let limits = BinaryLimits {
            max_total_bytes: limit,
            ..Default::default()
        };
        let mut r = Reader::new(&data, &[], 3, limits).unwrap();
        NavMesh3dQuery::read_host(&mut r, &a).unwrap();
        let read = NavMesh3dQuery::read_host(&mut r, &b);
        assert_eq!(read.is_ok(), limit == total);
        let mut w = Writer::new(&[], 3).unwrap();
        w.budget = BinaryBudget::new(limits);
        a.write_host(&mut w).unwrap();
        b.write_host(&mut w).unwrap();
        assert_eq!(matches!(w.finish(), Err(Limit)), limit < total);
    }
}
#[test]
fn dynamic_area_and_old_recipe_use_their_own_products() {
    let make =
        |y| NavMesh3dQuery::new(Arc::new(tiles(y).next().unwrap().1.mesh().clone())).unwrap();
    let old = make(2.);
    let path = old
        .find_path(Vec3::new(1., 2., 1.), Vec3::new(6., 2., 6.), 0.)
        .unwrap();
    let mut q = make(0.);
    q.set_triangle_area(0, NavAreaId(1)).unwrap();
    let digest = q.world_digest();
    let mut source = World::new();
    source.insert_resource(q);
    let mut agent = NavAgent3d::default();
    agent.follow_path(path);
    let e = source.spawn(agent).id();
    let bytes = export_3d(&source, &[e]).unwrap();
    let mut target = World::new();
    target.insert_resource(make(0.));
    let t = target.spawn(NavAgent3d::default()).id();
    import_3d(&mut target, &[t], &bytes, Default::default()).unwrap();
    assert_eq!(target.resource::<NavMesh3dQuery>().world_digest(), digest);
    assert_eq!(bytes, export_3d(&target, &[t]).unwrap());
    target.insert_resource(make(1.));
    assert!(matches!(
        import_3d(&mut target, &[t], &bytes, Default::default()),
        Err(Bundle)
    ));
}
#[test]
fn partial_import_cannot_remove_plugin_resources_or_publish_earlier_rows() {
    for omit_origins in [false, true] {
        let mut target = World::new();
        target.insert_resource(ObstacleOrigins::default());
        target.insert_resource(NavTileBakeFocus(Some(Vec3::X)));
        let before = export_3d(&target, &[]).unwrap();
        let mut source = World::new();
        if omit_origins {
            source.insert_resource(NavTileBakeFocus(Some(Vec3::Y)));
        } else {
            source.insert_resource(ObstacleOrigins::default());
        }
        let bytes = export_3d(&source, &[]).unwrap();
        assert!(import_3d(&mut target, &[], &bytes, Default::default()).is_err());
        assert_eq!(export_3d(&target, &[]).unwrap(), before);
        assert!(import_3d(&mut source, &[], &before, Default::default()).is_err());
        assert_eq!(export_3d(&source, &[]).unwrap(), bytes);
    }
}

#[test]
fn import_rejects_nonportable_work_before_publication() {
    use crate::rollback::BakeCheckpointError;
    let mut w = Writer::new(&[], 3).unwrap();
    w.put(&crate::tiled::DirtyNavTiles::default()).unwrap();
    let n = w.out.len();
    w.out[n - 4..].copy_from_slice(&1u32.to_le_bytes());
    let bytes = w.finish().unwrap();
    let mut reader = Reader::new(&bytes, &[], 3, Default::default()).unwrap();
    assert!(matches!(
        reader.get::<crate::tiled::DirtyNavTiles>(),
        Err(Bake(BakeCheckpointError::Unsettled))
    ));

    let mut target = world();
    target.insert_resource(TiledNavMeshBakeSettings {
        deterministic: true,
        ..Default::default()
    });
    let mut w = Writer::new(&[], 3).unwrap();
    w.put(&Some(TiledNavMeshBakeSettings::default())).unwrap();
    let bytes = w.finish().unwrap();
    let mut reader = Reader::new(&bytes, &[], 3, Default::default()).unwrap();
    assert!(matches!(
        TiledNavMeshBakeSettings::prepare(&mut reader, &target),
        Err(Bake(BakeCheckpointError::Settings))
    ));
    assert!(target.resource::<TiledNavMeshBakeSettings>().deterministic);
}

#[test]
fn imported_connectivity_uses_the_new_decision_authority() {
    let mut world = World::new();
    let mesh = tiles(0.).next().unwrap().1.mesh().clone();
    let mut query = NavMesh3dQuery::new(Arc::new(mesh)).unwrap();
    let old = query.stage_connectivity(false).unwrap();
    world.insert_resource(query);
    let bytes = export_3d(&world, &[]).unwrap();
    import_3d(&mut world, &[], &bytes, Default::default()).unwrap();
    let mut query = world.resource_mut::<NavMesh3dQuery>();
    assert!(query.cancel_connectivity(&old).is_err());
    let active = query.connectivity_token().unwrap();
    query.finalize_connectivity(&active).unwrap();
    assert!(query.stage_connectivity(true).is_ok());
}
#[test]
fn portable_binding_checks_the_envelope_before_a_first_mount() {
    let mut target = World::new();
    let grid = |radius| {
        TiledNavMesh3d::new_with_profile(
            Default::default(),
            id::AgentProfile::new(radius, 2., 0.5, 1.).unwrap(),
        )
        .unwrap()
    };
    target.insert_resource(grid(0.4));
    let bytes = export_3d(&target, &[]).unwrap();
    target.insert_resource(grid(0.5));
    let previous = export_3d(&target, &[]).unwrap();
    assert!(import_3d(&mut target, &[], &bytes, Default::default()).is_err());
    assert_eq!(export_3d(&target, &[]).unwrap(), previous);
}
fn tiles(y: f32) -> impl Iterator<Item = (NavTileCoord, NavMeshTile3d)> {
    (0..2).map(move |x| {
        let p = Vec3::new(x as f32 * 8., y, 0.);
        let mesh = NavMesh3dAsset::new(
            vec![
                p,
                p + Vec3::X * 8.,
                p + Vec3::new(8., 0., 8.),
                p + Vec3::Z * 8.,
            ],
            vec![[0, 1, 2], [0, 2, 3]],
        )
        .unwrap();
        (NavTileCoord::new(x, 0), NavMeshTile3d::new(mesh))
    })
}
fn world() -> World {
    let mut w = World::new();
    let mut g = TiledNavMesh3d::new(NavTileConfig {
        tile_size: 8.,
        ..Default::default()
    })
    .unwrap();
    g.prepare_batch(tiles(0.), owner(1)).unwrap();
    g.decide_batch(true).unwrap();
    w.insert_resource(g);
    w
}
fn owner(generation: u64) -> hodox::TileOwner {
    hodox::TileOwner {
        region: 1,
        instance: generation,
        generation,
    }
}
#[test]
fn different_products_at_the_same_addresses_survive_cancel_and_finalize() {
    let mut source = world();
    source
        .resource_mut::<TiledNavMesh3d>()
        .prepare_batch(tiles(2.), owner(2))
        .unwrap();
    let bytes = export_3d(&source, &[]).unwrap();
    assert_eq!(&bytes[..9], b"NARNAV\x02\x00\x03");
    for accept in [false, true] {
        let mut target = world();
        import_3d(&mut target, &[], &bytes, Default::default()).unwrap();
        assert_eq!(export_3d(&target, &[]).unwrap(), bytes);
        let mut g = target.resource_mut::<TiledNavMesh3d>();
        let tile = id::TileCoord(0, 0);
        assert_eq!(g.view().tile_owner(tile), Some(owner(1)));
        assert_eq!(
            g.provisional_view().unwrap().tile_owner(tile),
            Some(owner(2))
        );
        g.decide_batch(accept).unwrap();
        let y = if accept { 2. } else { 0. };
        assert!(
            g.find_path(Vec3::new(1., y, 1.), Vec3::new(15., y, 1.), 0.)
                .is_some()
        );
        let bytes = export_3d(&target, &[]).unwrap();
        import_3d(&mut target, &[], &bytes, Default::default()).unwrap();
    }
}
#[test]
fn invalid_host_and_budget_rejection_leave_live_authority_intact() {
    let mut world = world();
    let q = NavMesh3dQuery::default();
    let edit = q.prepare_connectivity(false);
    world.insert_resource(q);
    let original = export_3d(&world, &[]).unwrap();
    let mut bad = original.clone();
    bad[13] = 2;
    let n = bad.len() - 32;
    let hash = blake3::hash(&bad[..n]);
    bad[n..].copy_from_slice(hash.as_bytes());
    assert!(import_3d(&mut world, &[], &bad, Default::default()).is_err());
    assert!(
        import_3d(
            &mut world,
            &[],
            &original,
            BinaryLimits {
                max_total_bytes: original.len() as u64,
                ..Default::default()
            }
        )
        .is_err()
    );
    assert_eq!(export_3d(&world, &[]).unwrap(), original);
    world
        .resource_mut::<NavMesh3dQuery>()
        .publish_connectivity(edit)
        .unwrap();
}

#[test]
fn split_cooked_surface_restores_its_shared_borders_and_bake_queue() {
    let mesh = NavMesh3dAsset::new(
        vec![
            Vec3::ZERO,
            Vec3::X * 16.,
            Vec3::new(16., 0., 8.),
            Vec3::Z * 8.,
        ],
        vec![[0, 1, 2], [0, 2, 3]],
    )
    .unwrap();
    let installed = || {
        let mut w = World::new();
        w.insert_resource(
            TiledNavMesh3d::from_mesh(
                NavTileConfig {
                    tile_size: 8.,
                    ..Default::default()
                },
                &mesh,
            )
            .unwrap(),
        );
        w
    };
    let mut source = installed();
    let mut target = installed();
    let coord = NavTileCoord::new(1, 0);
    let stale = source
        .resource_mut::<TiledNavMesh3d>()
        .mark_dirty(coord)
        .unwrap();
    let bytes = export_3d(&source, &[]).unwrap();
    import_3d(&mut target, &[], &bytes, Default::default()).unwrap();
    let mut g = target.resource_mut::<TiledNavMesh3d>();
    assert!(!g.publish_dirty_tile(coord, &stale, None).unwrap());
    assert_eq!(
        g.world_digest(),
        source.resource::<TiledNavMesh3d>().world_digest()
    );
    assert!(
        g.find_path(Vec3::new(1., 0., 1.), Vec3::new(15., 0., 1.), 0.)
            .is_some()
    );
    assert_eq!(
        g.dirty_tiles().pending_ticket(coord).unwrap().generation(),
        stale.generation()
    );
}
