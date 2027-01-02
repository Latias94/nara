use nara_app::App;
use nara_core::{Vec3, source::AssetProductRef};
use nara_ecs::{ChildOf, Entity, With, World};
use nara_gridmap_3d::{GridCellCoord as P, GridChunkCoord as C, prelude::*};
use nara_gridmap_3d_bridge::{GridMap3dPlugins, render::*};
use nara_render_data_3d::{
    Mesh3d, MultiMesh3d, NotShadowCaster, RenderData3dPlugin, StandardMaterial,
};
use nara_scene::{
    FloatingOrigin3d, WorldOriginOffset3d,
    spatial::{GlobalTransform, SpatialPlugin, Transform},
};
use std::{sync::Arc, time::Duration};

fn frame(app: &mut App) -> &mut World {
    app.update_with_delta(Duration::ZERO).unwrap();
    app.world_mut().unwrap()
}
fn app() -> App {
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, RenderData3dPlugin))
        .unwrap();
    app.add_plugins(GridMap3dPlugins).unwrap();
    app
}
fn proxies(w: &mut World) -> Vec<Entity> {
    w.query_filtered::<Entity, With<GridMapRenderProxy>>()
        .iter(w)
        .collect()
}
fn id(i: u16) -> PaletteId {
    PaletteId::new(i).unwrap()
}
fn map() -> GridMap3d {
    let mut palette = GridCellPalette::new();
    for i in 1..=4 {
        let mut e = GridPaletteEntry::new(id(i), "piece", GridBlockShape::Solid);
        if i >= 3 {
            e.visual = VisualRepr::KitMesh {
                mesh: AssetProductRef::from_bytes([7; 32]).unwrap(),
                pivot_offset: Vec3::X * 0.25,
                visual_bounds_overshoot: Vec3::Y * 0.5,
                double_sided: false,
            };
            e.cast_shadow = false;
            if i == 4 {
                e.footprint = [2, 1, 1];
            }
        }
        palette.insert(e).unwrap();
    }
    GridMap3d::new(Vec3::splat(0.5), GridTopology::Cube, palette).unwrap()
}
fn put(map: &mut GridMap3d, x: i32, i: u16, mirror: bool) {
    let mut v = GridCellValue::new(id(i));
    v.orientation = GridOrientation::IDENTITY.with_mirror_x(mirror);
    GridMap3dPatch::new()
        .place_piece(map, P::new(x, 0, 0), v, OverlapPolicy::Reject)
        .unwrap()
        .apply(map)
        .unwrap();
}
fn clear(map: &mut GridMap3d, x: i32) {
    GridMap3dPatch::new()
        .clear_cell(map, P::new(x, 0, 0))
        .unwrap()
        .apply(map)
        .unwrap();
}

#[test]
fn terrain_budget_materials_dirty_halo_and_component_retirement() {
    let mut app = app();
    let mut grid = map();
    put(&mut grid, 15, 1, false);
    put(&mut grid, 16, 2, false);
    let product = AssetProductRef::from_bytes([8; 32]).unwrap();
    grid.bind_material(GridMaterialBinding {
        slot: GridMaterialSlotId(2),
        material: Some(product),
        cast_shadow: false,
        vertex_alpha_as_ao: true,
    })
    .unwrap();
    let mut palette = GridMaterialPalette::default();
    palette.0.insert(
        GridMaterialSlotId(1),
        StandardMaterial::default().roughness(0.42),
    );
    let owner = app
        .world_mut()
        .unwrap()
        .spawn((
            grid,
            palette,
            GridMapRenderConfig {
                max_chunks_per_frame: 1,
                ..Default::default()
            },
        ))
        .id();
    let w = frame(&mut app);
    let [first] = proxies(w)[..] else {
        panic!("one budgeted proxy")
    };
    assert_eq!(w.get::<ChildOf>(first).unwrap().parent(), owner);
    let desc = w
        .get::<StandardMaterial>(first)
        .unwrap()
        .0
        .inline_asset()
        .unwrap()
        .descriptor();
    assert!(desc.vertex_alpha_as_ao);
    assert_eq!(desc.roughness, 0.42);
    let mesh = w.get::<Mesh3d>(first).unwrap().0.inline_asset().unwrap();
    assert_eq!(mesh.draw_triangles().count(), 10);
    assert!(mesh.attributes().colors.is_some());
    let dirty = w
        .get::<GridMap3d>(owner)
        .unwrap()
        .chunk(C::default())
        .unwrap()
        .dirty;
    assert!(dirty.contains(ChunkDirtyDomains::PHYSICS_COLLIDER));
    assert!(!dirty.contains(ChunkDirtyDomains::RENDER_TERRAIN));
    let w = frame(&mut app);
    let ids = proxies(w);
    assert_eq!(ids.len(), 2);
    let second = ids.into_iter().find(|&e| e != first).unwrap();
    assert!(w.get::<NotShadowCaster>(second).is_some());
    assert_eq!(
        w.get::<StandardMaterial>(second).unwrap().0.product_ref(),
        Some(product)
    );
    clear(&mut w.get_mut::<GridMap3d>(owner).unwrap(), 16);
    let w = frame(&mut app);
    assert_eq!(proxies(w), [first]);
    assert_eq!(
        w.get::<Mesh3d>(first)
            .unwrap()
            .0
            .inline_asset()
            .unwrap()
            .draw_triangles()
            .count(),
        12
    );
    w.get_mut::<GridMapRenderConfig>(owner)
        .unwrap()
        .enable_vertex_ao = false;
    let w = frame(&mut app);
    assert!(
        w.get::<Mesh3d>(first)
            .unwrap()
            .0
            .inline_asset()
            .unwrap()
            .attributes()
            .colors
            .is_none()
    );
    assert!(
        !w.get::<StandardMaterial>(first)
            .unwrap()
            .0
            .inline_asset()
            .unwrap()
            .descriptor()
            .vertex_alpha_as_ao
    );
    w.entity_mut(owner).remove::<GridMap3d>();
    assert!(proxies(frame(&mut app)).is_empty());
}

#[test]
fn unload_reload_rejects_aba_and_rebase_keeps_the_mesh_allocation() {
    let mut app = app();
    let mut grid = map();
    put(&mut grid, -1, 1, false);
    let c = C::new(-1, 0, 0);
    let token = grid.snapshot(c).unwrap().token;
    let owner = app.world_mut().unwrap().spawn(grid).id();
    let w = frame(&mut app);
    let first = proxies(w)[0];
    let mesh = w
        .get::<Mesh3d>(first)
        .unwrap()
        .0
        .inline_asset()
        .unwrap()
        .clone();
    w.spawn((FloatingOrigin3d, Transform::from_xyz(8000., 0., 0.)));
    let w = frame(&mut app);
    assert_eq!(w.resource::<WorldOriginOffset3d>().generation, 1);
    assert_eq!(
        w.get::<GlobalTransform>(first).unwrap().translation().x,
        -8008.
    );
    assert_eq!(w.get::<Transform>(first).unwrap().translation.x, -8.);
    assert!(Arc::ptr_eq(
        &mesh,
        w.get::<Mesh3d>(first).unwrap().0.inline_asset().unwrap()
    ));
    let batch = w
        .get_mut::<GridMap3d>(owner)
        .unwrap()
        .unload_chunk(c)
        .unwrap();
    let w = frame(&mut app);
    assert!(proxies(w).is_empty());
    {
        let mut grid = w.get_mut::<GridMap3d>(owner).unwrap();
        grid.reload_chunks(batch).unwrap();
        assert!(!grid.acknowledge(&token, ChunkDirtyDomains::RENDER_TERRAIN));
        assert!(
            grid.chunk(c)
                .unwrap()
                .dirty
                .contains(ChunkDirtyDomains::RENDER_TERRAIN)
        );
    }
    let w = frame(&mut app);
    let next = proxies(w)[0];
    assert_ne!(first, next);
    w.despawn(owner);
    assert!(proxies(frame(&mut app)).is_empty());
}

#[test]
fn dense_kit_regions_reflection_and_revision_safe_compaction() {
    let mut app = app();
    let mut grid = map();
    for (x, i, mirror) in [
        (-1, 3, false),
        (15, 4, false),
        (33, 3, false),
        (63, 3, true),
        (64, 3, false),
    ] {
        put(&mut grid, x, i, mirror);
    }
    let owner = app
        .world_mut()
        .unwrap()
        .spawn((
            grid,
            Transform {
                scale: Vec3::new(-1., 1., 1.),
                ..Default::default()
            },
        ))
        .id();
    let w = frame(&mut app);
    let mut dense = None;
    let mut count = 0;
    assert_eq!(proxies(w).len(), 4);
    for (entity, multi, picks, t, global) in w
        .query::<(
            Entity,
            &MultiMesh3d,
            &GridKitPickMap,
            &Transform,
            &GlobalTransform,
        )>()
        .iter(w)
    {
        assert!(!multi.cast_shadows);
        assert_eq!(multi.displacement_margin, 0.5);
        assert!(
            multi
                .material
                .as_ref()
                .unwrap()
                .inline_asset()
                .unwrap()
                .descriptor()
                .instance_custom_x_as_ao
        );
        let revision = multi.instances.revision();
        for (index, record) in multi.instances.as_slice().iter().enumerate() {
            count += 1;
            let p = picks.resolve(entity, revision, index as u32).unwrap();
            assert_ne!(p.x, 16, "follower must not emit a draw");
            assert_eq!(t.translation.x, p.x.div_euclid(64) as f32 * 32.);
            assert!((0.35..=1.).contains(&record.custom.x));
            let world = global.affine() * record.transform;
            assert_eq!(world.matrix3.determinant() < 0., picks.effective_reflected);
            assert_eq!(picks.effective_reflected, p.x != 63);
            let pivot = if p.x == 63 { 0.75 } else { 0.25 };
            assert_eq!(world.translation.x, -(p.x as f32 + pivot) * 0.5);
            if p.x == 15 {
                assert_eq!(picks.resolve(entity, revision, 1), Some(P::new(33, 0, 0)));
                assert_eq!(picks.resolve(owner, revision, 0), None);
                dense = Some((entity, revision));
            }
        }
    }
    assert_eq!(count, 5);
    let (batch, stale) = dense.unwrap();
    clear(&mut w.get_mut::<GridMap3d>(owner).unwrap(), 16);
    let w = frame(&mut app);
    let picks = w.get::<GridKitPickMap>(batch).unwrap();
    assert_eq!(picks.resolve(batch, stale, 0), None);
    assert_eq!(
        picks.resolve(batch, picks.instances_revision, 0),
        Some(P::new(33, 0, 0))
    );
    assert_eq!(picks.resolve(batch, picks.instances_revision, 1), None);
    w.get_mut::<Transform>(owner).unwrap().scale.x = 1.;
    let w = frame(&mut app);
    for (multi, picks) in w.query::<(&MultiMesh3d, &GridKitPickMap)>().iter(w) {
        assert_eq!(
            multi.instances.as_slice()[0]
                .transform
                .matrix3
                .determinant()
                < 0.,
            picks.effective_reflected
        );
    }
    w.entity_mut(owner).remove::<GridMap3d>();
    assert!(proxies(frame(&mut app)).is_empty());
}

#[test]
fn kit_ao_tracks_terrain_edits_without_republishing_other_regions() {
    let mut app = app();
    let mut grid = map();
    put(&mut grid, 15, 3, false);
    put(&mut grid, 70, 3, false);
    let owner = app.world_mut().unwrap().spawn(grid).id();
    let w = frame(&mut app);
    let mut by_x = w
        .query::<(Entity, &GridKitPickMap)>()
        .iter(w)
        .map(|(e, p)| {
            (
                p.resolve(e, p.instances_revision, 0).unwrap().x,
                e,
                p.instances_revision,
            )
        })
        .collect::<Vec<_>>();
    by_x.sort();
    let [(_, near, revision), (_, far, stable)] = by_x[..] else {
        panic!("two regions")
    };
    let ao = |w: &World| {
        w.get::<MultiMesh3d>(near).unwrap().instances.as_slice()[0]
            .custom
            .x
    };
    let geometry = w
        .get::<MultiMesh3d>(near)
        .unwrap()
        .instances
        .geometry_revision();
    assert_eq!(ao(w), 1.);
    put(&mut w.get_mut::<GridMap3d>(owner).unwrap(), 16, 1, false);
    let w = frame(&mut app);
    assert!((ao(w) - 0.9).abs() < 1e-6);
    assert_eq!(
        geometry,
        w.get::<MultiMesh3d>(near)
            .unwrap()
            .instances
            .geometry_revision()
    );
    assert_ne!(
        w.get::<GridKitPickMap>(near).unwrap().instances_revision,
        revision
    );
    assert_eq!(
        w.get::<GridKitPickMap>(far).unwrap().instances_revision,
        stable
    );
    w.entity_mut(owner).insert(GridMapRenderConfig {
        region_chunks: 8,
        ..Default::default()
    });
    let w = frame(&mut app);
    assert_eq!(
        w.query::<&MultiMesh3d>()
            .single(w)
            .unwrap()
            .instances
            .as_slice()
            .len(),
        2
    );
    w.get_mut::<Transform>(owner).unwrap().scale.x = 0.;
    let w = frame(&mut app);
    assert_eq!(w.query::<&MultiMesh3d>().iter(w).count(), 0);
    w.get_mut::<Transform>(owner).unwrap().scale.x = 1.;
    let w = frame(&mut app);
    assert_eq!(w.query::<&MultiMesh3d>().iter(w).count(), 1);
}

#[test]
fn all_kit_orientations_match_unit_geometry_under_nonuniform_scale() {
    let template = map();
    let size = Vec3::new(2., 3., 5.);
    let mut grid = GridMap3d::new(size, GridTopology::Cube, template.palette().clone()).unwrap();
    let mut patch = GridMap3dPatch::new();
    for (i, orientation) in GridOrientation::all(GridTopology::Cube).enumerate() {
        let mut value = GridCellValue::new(id(3));
        value.orientation = orientation;
        patch
            .set_cell(&grid, P::new(i as i32 % 16 - 16, 2, i as i32 / 16), value)
            .unwrap();
    }
    patch.apply(&mut grid).unwrap();
    let output = bake_chunk(&grid.snapshot(C::new(-1, 0, 0)).unwrap()).unwrap();
    assert_eq!(output.kit_instances.len(), 48);
    for piece in output.kit_instances {
        let r = grid.cell(piece.anchor).unwrap().orientation;
        assert_eq!(piece.reflected, r.is_reflected());
        let local = Vec3::from_array(piece.anchor.local().map(|v| v as f32));
        for point in [Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::Z] {
            assert_eq!(
                piece.local_transform.transform_point3(point),
                (local + r.transform_unit_point(point + Vec3::X * 0.25)) * size
            );
        }
    }
}

#[test]
fn hex_terrain_proxy_uses_axial_chunk_origin() {
    for topology in [GridTopology::HexPointyPrism, GridTopology::HexFlatPrism] {
        let mut app = app();
        let mut grid =
            GridMap3d::new(Vec3::ONE, topology, GridCellPalette::for_topology(topology)).unwrap();
        grid.insert_palette_entry(GridPaletteEntry::new(id(1), "prism", GridBlockShape::Solid))
            .unwrap();
        put(&mut grid, -17, 1, false);
        app.world_mut().unwrap().spawn(grid);
        let world = frame(&mut app);
        let proxy = proxies(world)[0];
        let expected = topology.local_origin(P::new(-32, 0, 0), Vec3::ONE).unwrap();
        assert_eq!(
            world.get::<Transform>(proxy).unwrap().translation,
            Vec3::from_array(expected.map(|v| v as f32))
        );
    }
}

#[test]
fn changed_halo_token_requeues_even_when_dirty_bits_are_clean() {
    let mut app = app();
    let mut grid = map();
    let mut rule = GridPaletteEntry::new(id(5), "edge", GridBlockShape::Solid);
    rule.visual = VisualRepr::AutoTileLogical {
        ruleset_id: 1,
        fallback_shape: GridBlockShape::Solid,
        faces: FaceMaterialSlots::all(GridMaterialSlotId(1)),
        uv_scale: 1.,
    };
    grid.insert_palette_entry(rule).unwrap();
    grid.insert_palette_entry(GridPaletteEntry::new(
        id(6),
        "half",
        GridBlockShape::Slab { height: 0.5 },
    ))
    .unwrap();
    grid.set_rules(RuleTileResolver {
        rules: vec![RuleTile {
            ruleset_id: 1,
            required: 1 << CubeFace::PosX as u8,
            forbidden: 0,
            target: id(6),
            yaw: Yaw4::Rot0,
        }],
    })
    .unwrap();
    put(&mut grid, 15, 1, false);
    put(&mut grid, 16, 5, false);
    let owner = app.world_mut().unwrap().spawn(grid).id();
    let w = frame(&mut app);
    let first = proxies(w)
        .into_iter()
        .find(|&e| w.get::<Transform>(e).unwrap().translation == Vec3::ZERO)
        .unwrap();
    let triangles = |w: &World| {
        w.get::<Mesh3d>(first)
            .unwrap()
            .0
            .inline_asset()
            .unwrap()
            .draw_triangles()
            .count()
    };
    assert_eq!(triangles(w), 10);
    let mut grid = w.get_mut::<GridMap3d>(owner).unwrap();
    put(&mut grid, 17, 1, false);
    let token = grid.publication_token(C::default()).unwrap();
    assert!(grid.acknowledge(
        &token,
        ChunkDirtyDomains::RENDER_TERRAIN | ChunkDirtyDomains::RENDER_INSTANCES
    ));
    assert_eq!(triangles(frame(&mut app)), 12);
}

#[test]
fn changing_only_the_floor_slice_republishes_terrain_and_kits() {
    let mut app = app();
    let mut grid = map();
    // Place terrain + kit on floor 0, terrain + kit on floor 1, and a second chunk at x=16.
    put(&mut grid, 0, 1, false);
    put(&mut grid, 2, 3, false);
    GridMap3dPatch::new()
        .place_piece(
            &grid,
            P::new(0, 1, 0),
            GridCellValue::new(id(1)),
            OverlapPolicy::Reject,
        )
        .unwrap()
        .place_piece(
            &grid,
            P::new(3, 1, 0),
            GridCellValue::new(id(3)),
            OverlapPolicy::Reject,
        )
        .unwrap()
        .place_piece(
            &grid,
            P::new(16, 1, 0),
            GridCellValue::new(id(1)),
            OverlapPolicy::Reject,
        )
        .unwrap()
        .apply(&mut grid)
        .unwrap();
    let owner = app
        .world_mut()
        .unwrap()
        .spawn((
            grid,
            GridMapRenderConfig {
                max_chunks_per_frame: 1,
                ..Default::default()
            },
        ))
        .id();
    let resolve_kit_anchors = |w: &mut World| -> Vec<P> {
        let mut anchors = Vec::new();
        for (entity, multi, pick) in w.query::<(Entity, &MultiMesh3d, &GridKitPickMap)>().iter(w) {
            let count = multi.instances.as_slice().len() as u32;
            for ordinal in 0..count {
                anchors.push(
                    pick.resolve(entity, pick.instances_revision, ordinal)
                        .expect("published kit ordinal must resolve"),
                );
            }
            assert!(
                pick.resolve(entity, pick.instances_revision, count)
                    .is_none()
            );
        }
        anchors.sort();
        anchors
    };

    // Budgeted 1 chunk/frame: 2 frames publish both chunk (0,0,0) and chunk (1,0,0).
    for (slice, expected_proxies, expected_kit_anchors) in [
        (None, 3, vec![P::new(2, 0, 0), P::new(3, 1, 0)]),
        (Some(FloorLayerSlice::single(0)), 2, vec![P::new(2, 0, 0)]),
        (Some(FloorLayerSlice::single(1)), 3, vec![P::new(3, 1, 0)]),
        (Some(FloorLayerSlice::single(5)), 0, vec![]),
        (None, 3, vec![P::new(2, 0, 0), P::new(3, 1, 0)]),
    ] {
        app.world_mut()
            .unwrap()
            .get_mut::<GridMapRenderConfig>(owner)
            .unwrap()
            .floor_slice = slice;
        frame(&mut app);
        let w = frame(&mut app);
        assert_eq!(proxies(w).len(), expected_proxies, "slice = {slice:?}");
        assert_eq!(
            resolve_kit_anchors(w),
            expected_kit_anchors,
            "slice = {slice:?}"
        );
    }
}

#[test]
fn oversized_kit_region_preserves_negative_pivot() {
    for edge in [0, u32::MAX] {
        let mut app = app();
        let mut grid = map();
        put(&mut grid, -1, 3, false);
        app.world_mut().unwrap().spawn((
            grid,
            GridMapRenderConfig {
                region_chunks: edge,
                ..Default::default()
            },
        ));
        let w = frame(&mut app);
        let (multi, global) = w
            .query::<(&MultiMesh3d, &GlobalTransform)>()
            .single(w)
            .unwrap();
        assert_eq!(
            (global.affine() * multi.instances.as_slice()[0].transform)
                .translation
                .x,
            -0.375
        );
    }
}

#[test]
fn failed_chunk_does_not_starve_frame_budget() {
    let mut app = app();
    let mut grid = map();
    grid.insert_palette_entry(GridPaletteEntry::new(
        id(5),
        "stairs",
        GridBlockShape::Stairs { steps: 255 },
    ))
    .unwrap();
    GridMap3dPatch::new()
        .fill_box(
            &grid,
            P::default(),
            P::new(15, 2, 15),
            GridCellValue::new(id(5)),
        )
        .unwrap()
        .apply(&mut grid)
        .unwrap();
    put(&mut grid, 48, 1, false);
    let owner = app
        .world_mut()
        .unwrap()
        .spawn((
            grid,
            GridMapRenderConfig {
                max_chunks_per_frame: 1,
                ..Default::default()
            },
        ))
        .id();
    let w = frame(&mut app);
    assert!(matches!(
        w.resource::<GridMapRenderHydrator>()
            .error(owner, C::default()),
        Some(GridMap3dError::BakeBudgetExceeded(_))
    ));
    assert!(proxies(w).is_empty());
    // An unrelated edit refreshes the queue without changing the failed token.
    put(&mut w.get_mut::<GridMap3d>(owner).unwrap(), 96, 1, false);
    let w = frame(&mut app);
    assert_eq!(proxies(w).len(), 1);
    assert!(
        w.resource::<GridMapRenderHydrator>()
            .error(owner, C::default())
            .is_some()
    );
    GridMap3dPatch::new()
        .clear_box(
            w.get::<GridMap3d>(owner).unwrap(),
            P::default(),
            P::new(15, 2, 15),
        )
        .unwrap()
        .apply(&mut w.get_mut::<GridMap3d>(owner).unwrap())
        .unwrap();
    put(&mut w.get_mut::<GridMap3d>(owner).unwrap(), 0, 1, false);
    let w = frame(&mut app);
    assert!(
        w.resource::<GridMapRenderHydrator>()
            .error(owner, C::default())
            .is_none()
    );
    assert_eq!(proxies(w).len(), 2);
}

#[test]
fn replacing_hex_topology_repositions_the_kit_region_in_one_frame() {
    let mut app = app();
    let owner = app.world_mut().unwrap().spawn_empty().id();
    let anchor = P::new(64, 0, 0);
    for topology in [GridTopology::HexPointyPrism, GridTopology::HexFlatPrism] {
        let mut palette = GridCellPalette::for_topology(topology);
        palette
            .insert(map().palette().get(id(3)).unwrap().clone())
            .unwrap();
        let mut grid = GridMap3d::new(Vec3::ONE, topology, palette).unwrap();
        put(&mut grid, anchor.x, 3, false);
        app.world_mut().unwrap().entity_mut(owner).insert(grid);
        let world = frame(&mut app);
        let transform = world
            .query_filtered::<&Transform, With<GridKitPickMap>>()
            .single(world)
            .unwrap();
        let origin = topology.local_origin(anchor, Vec3::ONE).unwrap();
        assert_eq!(
            transform.translation,
            Vec3::from_array(origin.map(|v| v as f32))
        );
    }
}

#[test]
fn hex_kit_non_power_of_two_region_at_negative_coordinate_limit() {
    for topology in [GridTopology::HexPointyPrism, GridTopology::HexFlatPrism] {
        for edge in [3, 5, 1023] {
            let mut app = app();
            let mut palette = GridCellPalette::for_topology(topology);
            let mut entry = map().palette().get(id(3)).unwrap().clone();
            if let VisualRepr::KitMesh { pivot_offset, .. } = &mut entry.visual {
                *pivot_offset = Vec3::ZERO;
            }
            palette.insert(entry).unwrap();
            let mut grid = GridMap3d::new(Vec3::ONE, topology, palette).unwrap();
            let anchor = P::new(i32::MIN + 8, 0, 0);
            put(&mut grid, anchor.x, 3, false);
            app.world_mut().unwrap().spawn((
                grid,
                GridMapRenderConfig {
                    region_chunks: edge,
                    ..Default::default()
                },
            ));
            let w = frame(&mut app);
            let (proxy, multi, picks, origin) = w
                .query::<(Entity, &MultiMesh3d, &GridKitPickMap, &Transform)>()
                .single(w)
                .unwrap();
            assert!(origin.translation.is_finite());
            let local = multi.instances.as_slice()[0].transform;
            assert!(local.is_finite());
            let relative = anchor.x.rem_euclid(edge as i32 * 16);
            let [x, _, z] = topology
                .local_origin(P::new(relative, 0, 0), Vec3::ONE)
                .unwrap();
            let absolute = i64::from(anchor.x) - i64::from(relative);
            let expected = match topology {
                GridTopology::HexPointyPrism => {
                    Vec3::new((3f64.sqrt() * absolute as f64) as f32, 0., 0.)
                }
                GridTopology::HexFlatPrism => Vec3::new(
                    (1.5 * absolute as f64) as f32,
                    0.,
                    (3f64.sqrt() * 0.5 * absolute as f64) as f32,
                ),
                GridTopology::Cube => unreachable!(),
            };
            assert_eq!(origin.translation, expected);
            assert!((local.translation.x - x as f32).abs() < 0.002);
            assert!((local.translation.z - z as f32).abs() < 0.002);
            assert_eq!(
                picks.resolve(proxy, picks.instances_revision, 0),
                Some(anchor)
            );
        }
    }
}

#[test]
fn cube_region_origin_rounds_only_after_scaling_the_lattice() {
    let mut app = app();
    let mut grid = GridMap3d::new(
        Vec3::splat(0.1),
        GridTopology::Cube,
        map().palette().clone(),
    )
    .unwrap();
    let x = 16_777_217 * 16;
    put(&mut grid, x, 3, false);
    app.world_mut().unwrap().spawn((
        grid,
        GridMapRenderConfig {
            region_chunks: 1,
            ..Default::default()
        },
    ));
    let world = frame(&mut app);
    let proxy = proxies(world)[0];
    assert_eq!(
        world.get::<Transform>(proxy).unwrap().translation.x,
        (f64::from(x) * f64::from(0.1_f32)) as f32
    );
}

#[test]
fn invalid_instance_batches_keep_previous_proxy_and_first_error_until_repair() {
    use nara_render_data_3d::MultiMesh3dInstancesError;
    let mut app = app();
    // Chunk origins and local transforms fit separately. Only the combined
    // translation in the region overflows, during instance validation.
    let mut grid = GridMap3d::new(
        Vec3::new(1e37, 1., 1.),
        GridTopology::Cube,
        map().palette().clone(),
    )
    .unwrap();
    put(&mut grid, 0, 3, false);
    let owner = app.world_mut().unwrap().spawn(grid).id();
    let world = frame(&mut app);
    let proxy = proxies(world)[0];
    let revision = world
        .get::<MultiMesh3d>(proxy)
        .unwrap()
        .instances
        .revision();
    for (x, mirror) in [(36, false), (37, true)] {
        put(
            &mut world.get_mut::<GridMap3d>(owner).unwrap(),
            x,
            3,
            mirror,
        );
    }
    let world = frame(&mut app);
    assert_eq!(
        world
            .resource::<GridMapRenderHydrator>()
            .kit_error(owner, C::default()),
        Some(MultiMesh3dInstancesError::InvalidInstance(1))
    );
    assert_eq!(proxies(world), [proxy]);
    assert_eq!(
        world
            .get::<MultiMesh3d>(proxy)
            .unwrap()
            .instances
            .revision(),
        revision
    );
    assert_eq!(
        world
            .get::<GridKitPickMap>(proxy)
            .unwrap()
            .resolve(proxy, revision, 0),
        Some(P::default())
    );
    for x in [36, 37] {
        clear(&mut world.get_mut::<GridMap3d>(owner).unwrap(), x);
    }
    let world = frame(&mut app);
    assert!(
        world
            .resource::<GridMapRenderHydrator>()
            .kit_error(owner, C::default())
            .is_none()
    );
    assert_eq!(proxies(world), [proxy]);
}

#[test]
fn active_kits_inherit_reflection_through_custom_disabled_ancestors() {
    #[derive(nara_ecs::Component)]
    struct Hidden;
    let mut app = app();
    let world = app.world_mut().unwrap();
    world.register_disabling_component::<Hidden>();
    let mut reflection = Transform::IDENTITY;
    reflection.scale.x = -1.;
    let ancestor = world.spawn((Hidden, reflection)).id();
    let mut grid = map();
    put(&mut grid, 0, 3, false);
    let owner = world.spawn((grid, ChildOf(ancestor))).id();
    let world = frame(&mut app);
    let [proxy] = proxies(world)[..] else {
        panic!("one reflected kit")
    };
    assert_eq!(world.get::<ChildOf>(proxy).unwrap().parent(), owner);
    assert!(
        world
            .get::<GridKitPickMap>(proxy)
            .unwrap()
            .effective_reflected
    );
    assert_eq!(
        world
            .resource::<GridMapRenderHydrator>()
            .kit_error(owner, C::default()),
        None
    );
}

#[test]
fn kit_region_flush_skips_unchanged_ao_revision_bump_and_updates_changed_instances() {
    let mut app = app();
    let mut grid = map();
    let mesh_b = AssetProductRef::from_bytes([19; 32]).unwrap();
    let mut kit_b = GridPaletteEntry::new(id(5), "kit_b", GridBlockShape::Solid);
    kit_b.visual = VisualRepr::KitMesh {
        mesh: mesh_b,
        pivot_offset: Vec3::ZERO,
        visual_bounds_overshoot: Vec3::ZERO,
        double_sided: false,
    };
    kit_b.cast_shadow = false;
    grid.insert_palette_entry(kit_b).unwrap();

    // Two kits of mesh A in chunk (0,0,0) and one kit of mesh B in chunk (1,0,0),
    // all sharing the same 4x4x4 region [0,0,0].
    let place = |m: &mut GridMap3d, p: P, pal: u16| {
        GridMap3dPatch::new()
            .set_cell(m, p, GridCellValue::new(id(pal)))
            .unwrap()
            .apply(m)
            .unwrap();
    };
    place(&mut grid, P::new(2, 0, 2), 3);
    place(&mut grid, P::new(10, 0, 2), 3);
    place(&mut grid, P::new(20, 0, 2), 5);

    let owner = app
        .world_mut()
        .unwrap()
        .spawn((
            grid,
            GridMapRenderConfig {
                region_chunks: 4,
                ..Default::default()
            },
        ))
        .id();
    let w = frame(&mut app);

    let find_mesh_entity = |w: &mut World, target: AssetProductRef| -> Entity {
        w.query::<(Entity, &MultiMesh3d)>()
            .iter(w)
            .find(|(_, m)| m.mesh.product_ref() == Some(target))
            .map(|(e, _)| e)
            .unwrap()
    };
    let mesh_a = AssetProductRef::from_bytes([7; 32]).unwrap();
    let proxy_a = find_mesh_entity(w, mesh_a);
    let proxy_b = find_mesh_entity(w, mesh_b);
    let rev_a0 = w.get::<MultiMesh3d>(proxy_a).unwrap().instances.revision();
    let rev_b0 = w.get::<MultiMesh3d>(proxy_b).unwrap().instances.revision();
    assert_eq!(
        w.get::<GridKitPickMap>(proxy_a).unwrap().instances_revision,
        rev_a0
    );
    assert_eq!(
        w.get::<GridKitPickMap>(proxy_b).unwrap().instances_revision,
        rev_b0
    );

    // Edit 1: block in chunk (0,0,0) NOT adjacent to any kit. Neither kit revision increments.
    place(
        &mut w.get_mut::<GridMap3d>(owner).unwrap(),
        P::new(6, 0, 8),
        1,
    );
    let w = frame(&mut app);
    assert_eq!(
        w.get::<MultiMesh3d>(proxy_a).unwrap().instances.revision(),
        rev_a0
    );
    assert_eq!(
        w.get::<MultiMesh3d>(proxy_b).unwrap().instances.revision(),
        rev_b0
    );

    // Edit 2: block adjacent to kit B in chunk (1,0,0) forces region [0,0,0] flush.
    // Kit B's AO changes and bumps its revision, while Kit A (same region, AO unchanged)
    // must NOT bump its instances revision or invalidate its pick map revision.
    place(
        &mut w.get_mut::<GridMap3d>(owner).unwrap(),
        P::new(21, 0, 2),
        1,
    );
    let w = frame(&mut app);
    let rev_a1 = w.get::<MultiMesh3d>(proxy_a).unwrap().instances.revision();
    let rev_b1 = w.get::<MultiMesh3d>(proxy_b).unwrap().instances.revision();
    assert_eq!(rev_a1, rev_a0);
    assert_eq!(
        w.get::<GridKitPickMap>(proxy_a).unwrap().instances_revision,
        rev_a0
    );
    assert_ne!(rev_b1, rev_b0);
    assert_eq!(
        w.get::<GridKitPickMap>(proxy_b).unwrap().instances_revision,
        rev_b1
    );
    let ao_b = w.get::<MultiMesh3d>(proxy_b).unwrap().instances.as_slice()[0]
        .custom
        .x;
    assert!((ao_b - 0.9).abs() < 1e-6, "ao_b={ao_b}");

    // Edit 3: block adjacent to the first kit A instance at (2, 0, 2).
    // Kit A revision increments, that instance's AO updates to 0.9, and the distant
    // second kit A instance at (10, 0, 2) keeps AO = 1.0.
    place(
        &mut w.get_mut::<GridMap3d>(owner).unwrap(),
        P::new(3, 0, 2),
        1,
    );
    let w = frame(&mut app);
    let rev_a2 = w.get::<MultiMesh3d>(proxy_a).unwrap().instances.revision();
    assert_ne!(rev_a2, rev_a1);
    let picks_a = w.get::<GridKitPickMap>(proxy_a).unwrap();
    assert_eq!(picks_a.instances_revision, rev_a2);
    let records_a = w.get::<MultiMesh3d>(proxy_a).unwrap().instances.as_slice();
    assert_eq!(records_a.len(), 2);
    for (idx, record) in records_a.iter().enumerate() {
        let anchor = picks_a.resolve(proxy_a, rev_a2, idx as u32).unwrap();
        if anchor == P::new(2, 0, 2) {
            assert!((record.custom.x - 0.9).abs() < 1e-6);
        } else {
            assert_eq!(anchor, P::new(10, 0, 2));
            assert_eq!(record.custom.x, 1.0);
        }
    }
}

#[test]
fn hoisted_slot_vertex_ao_gates_multiple_dirty_chunks_in_one_frame() {
    let mut app = app();
    let mut grid = map();
    let cooked_no_ao = AssetProductRef::from_bytes([12; 32]).unwrap();
    let cooked_with_ao = AssetProductRef::from_bytes([13; 32]).unwrap();
    grid.bind_material(GridMaterialBinding {
        slot: GridMaterialSlotId(1),
        material: Some(cooked_no_ao),
        cast_shadow: true,
        vertex_alpha_as_ao: false,
    })
    .unwrap();
    grid.bind_material(GridMaterialBinding {
        slot: GridMaterialSlotId(2),
        material: Some(cooked_with_ao),
        cast_shadow: true,
        vertex_alpha_as_ao: true,
    })
    .unwrap();
    // Place shadowed corners in three separate chunks baked in one frame.
    let mut patch = GridMap3dPatch::new();
    for cx in 0..3 {
        let bx = cx * 16;
        patch
            .set_cell(&grid, P::new(bx + 1, 0, 1), GridCellValue::new(id(1)))
            .unwrap();
        patch
            .set_cell(&grid, P::new(bx + 2, 1, 1), GridCellValue::new(id(1)))
            .unwrap();
        patch
            .set_cell(&grid, P::new(bx + 6, 0, 1), GridCellValue::new(id(2)))
            .unwrap();
        patch
            .set_cell(&grid, P::new(bx + 7, 1, 1), GridCellValue::new(id(2)))
            .unwrap();
    }
    patch.apply(&mut grid).unwrap();
    app.world_mut().unwrap().spawn((
        grid,
        GridMapRenderConfig {
            max_chunks_per_frame: 8,
            enable_vertex_ao: true,
            ..Default::default()
        },
    ));
    let w = frame(&mut app);
    let mut no_ao_chunks = 0usize;
    let mut with_ao_chunks = 0usize;
    for (mesh, mat) in w.query::<(&Mesh3d, &StandardMaterial)>().iter(w) {
        let asset = mesh.0.inline_asset().unwrap();
        let colors = asset.attributes().colors.as_ref().unwrap();
        let darkened = colors.iter().any(|c| c.w < 1.0);
        if mat.0.product_ref() == Some(cooked_no_ao) {
            assert!(
                !darkened,
                "cooked slot without vertex_alpha_as_ao must stay unity alpha"
            );
            no_ao_chunks += 1;
        } else if mat.0.product_ref() == Some(cooked_with_ao) {
            assert!(
                darkened,
                "cooked slot with vertex_alpha_as_ao must darken occluded vertices"
            );
            with_ao_chunks += 1;
        }
    }
    assert_eq!(no_ao_chunks, 3);
    assert_eq!(with_ao_chunks, 3);
}
