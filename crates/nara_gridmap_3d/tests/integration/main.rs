#![cfg(feature = "runtime")]
use GridBlockShape::*;
use GridCellCoord as P;
use GridCellValue as V;
use GridChunkCoord as C;
use GridFace::*;
use GridOrientation::*;
use nara_core::Vec3;
use nara_gridmap_3d::prelude::*;

fn palette() -> GridCellPalette {
    let mut palette = GridCellPalette::new();
    for (i, shape) in [
        Solid,
        Slab { height: 0.4 },
        Slope,
        Stairs { steps: 4 },
        BridgeDeck { thickness: 0.125 },
        CornerInner,
        CornerOuter,
    ]
    .into_iter()
    .enumerate()
    {
        palette
            .insert(GridPaletteEntry::new(i as u16, format!("tile {i}"), shape))
            .unwrap();
    }
    palette
}
fn grid(size: u32) -> GridMap3d {
    GridMap3d::new(Vec3::ONE, size, palette()).unwrap()
}
fn apply(map: &mut GridMap3d, coords: &[P], id: u16) {
    let mut patch = GridMap3dPatch::new();
    for &p in coords {
        patch.set_cell(map, p, V::new(id));
    }
    patch.apply(map).unwrap();
}

#[test]
fn euclidean_chunks_and_rotation() {
    for (v, c) in [(-9, -2), (-8, -1), (-1, -1), (0, 0), (7, 0), (8, 1)] {
        assert_eq!(P::new(v, v, v).chunk_coord(8), C::new(c, c, c));
    }
    assert_eq!(P::new(i32::MAX, 0, 0).neighbor(PosX), None);
    for (r, face) in GridOrientation::ALL
        .into_iter()
        .zip([PosZ, PosX, NegZ, NegX])
    {
        assert_eq!(r.rotate_face(PosZ), face);
        assert_eq!(r.rotate_face(PosY), PosY);
    }
}

#[test]
fn validated_dimensions_and_identity() {
    for bad in [0.0, -1.0, f32::INFINITY, f32::NAN] {
        assert!(GridMap3d::new(Vec3::new(1.0, bad, 1.0), 8, palette()).is_err());
        for shape in [Slab { height: bad }, BridgeDeck { thickness: bad }] {
            assert!(
                palette()
                    .insert(GridPaletteEntry::new(9, "bad", shape))
                    .is_err()
            );
        }
        let mut e = GridPaletteEntry::new(9, "uv", Solid);
        e.uv_scale = bad;
        assert!(palette().insert(e).is_err());
    }
    assert!(
        palette()
            .insert(GridPaletteEntry::new(9, "bad", Stairs { steps: 0 }))
            .is_err()
    );
    assert!(
        palette()
            .insert(GridPaletteEntry::new(0, "duplicate", Slope))
            .is_err()
    );
    for size in [0, 65] {
        assert!(GridMap3d::new(Vec3::ONE, size, palette()).is_err());
    }
    assert!(GridMap3d::new(Vec3::ONE, 64, palette()).is_ok());
}

#[test]
fn neighborhood_matches_patterns_and_rotations() {
    use GridAutoTileRule as R;
    let origin = P::default();
    let x = P::new(1, 0, 0);
    let z = P::new(0, 0, 1);
    let nx = P::new(-1, 0, 0);
    let nz = P::new(0, 0, -1);
    for (rule, neighbors, rotation) in [
        (R::cliff(1), vec![z, nx, nz], Rot90),
        (
            R::inner_corner(5),
            vec![x, z, nx, nz, P::new(1, 0, 1)],
            Rot90,
        ),
        (R::outer_corner(6), vec![nz, nx, P::new(-1, 0, -1)], Rot180),
        (R::slope(2), vec![P::new(0, 1, -1)], Rot180),
        (R::stairs(3), vec![P::new(-1, 1, 0)], Rot270),
        (R::bridge_deck(4), vec![x, nx], Rot90),
    ] {
        let mut map = grid(8);
        apply(&mut map, &neighbors, 0);
        apply(&mut map, &[origin], 0);
        let rules = GridAutoTileRuleSet::new([rule.from_palette(0)]);
        let value = resolve_autotile_cell(&map, origin, &rules).unwrap();
        assert_eq!(
            (value.palette_id, value.orientation),
            (rule.palette_id, rotation)
        );
        let patch = apply_autotile_region(&map, origin, origin, &rules);
        let receipt = patch.apply(&mut map).unwrap();
        assert_eq!(map.cell(origin), Some(value));
        receipt.inverse.apply(&mut map).unwrap();
        assert_eq!(map.cell(origin), Some(V::new(0)));
    }
}

#[test]
fn bridge_requires_air_and_accepts_another_deck() {
    let mut map = grid(8);
    let p = P::default();
    let rules = GridAutoTileRuleSet::new([GridAutoTileRule::bridge_deck(4)]);
    apply(&mut map, &[p, P::new(0, 0, 1)], 0);
    assert!(resolve_autotile_cell(&map, p, &rules).is_none());
    apply(&mut map, &[P::new(0, 0, -1)], 4);
    assert_eq!(resolve_autotile_cell(&map, p, &rules), Some(V::new(4)));
    apply(&mut map, &[P::new(0, -1, 0)], 0);
    assert!(resolve_autotile_cell(&map, p, &rules).is_none());
}

#[test]
fn overlapping_edits_are_atomic_and_reversible() {
    let mut map = grid(2);
    let p = P::default();
    let q = P::new(2, 1, 1);
    apply(&mut map, &[p], 2);
    let original = map.cells().clone();
    let chunks = [C::default(), C::new(1, 0, 0)];
    let hashes = chunks.map(|c| map.chunk_digest(c));
    let mut patch = GridMap3dPatch::new();
    patch
        .fill_box(&map, p, q, V::new(0))
        .clear_box(&map, p, P::new(0, 1, 1))
        .paint_layer(&map, p, q, 3)
        .set_cell(&map, p, V::new(1));
    let receipt = patch.apply(&mut map).unwrap();
    assert_eq!(receipt.changed_cells, 9);
    assert_eq!(receipt.dirty_chunks, chunks);
    assert_eq!(map.cell(q).unwrap().layer, 3);
    let edited = map.cells().clone();
    assert!(matches!(
        patch.apply(&mut map),
        Err(GridMap3dError::Conflict(_))
    ));
    let mut invalid = GridMap3dPatch::new();
    invalid.clear_cell(&map, p).set_cell(&map, q, V::new(99));
    assert!(matches!(
        invalid.apply(&mut map),
        Err(GridMap3dError::UnknownEntry(99))
    ));
    assert_eq!(map.cells(), &edited);
    let revision = map.chunk_revision(chunks[0]);
    let undo = receipt.inverse.apply(&mut map).unwrap();
    assert_eq!(map.cells(), &original);
    assert_eq!(chunks.map(|c| map.chunk_digest(c)), hashes);
    assert_eq!(map.chunk_revision(chunks[0]), revision + 1);
    undo.inverse.apply(&mut map).unwrap();
    assert_eq!(map.cells(), &edited);
}

#[test]
fn boundary_edit_invalidates_the_other_chunk() {
    let mut map = grid(8);
    let c = C::default();
    apply(&mut map, &[P::new(7, 0, 0)], 0);
    let before = map.chunk_digest(c);
    let mut patch = GridMap3dPatch::new();
    patch.set_cell(&map, P::new(8, 0, 0), V::new(0));
    let edit = patch.apply(&mut map).unwrap();
    assert_eq!(edit.dirty_chunks, [c, C::new(1, 0, 0)]);
    assert_ne!(map.chunk_digest(c), before);
    edit.inverse.apply(&mut map).unwrap();
    assert_eq!(map.chunk_digest(c), before);
}

#[test]
fn cube_has_exactly_twenty_four_exterior_quads() {
    for (size, start) in [(8, 0), (8, -1), (1, 0)] {
        let mut map = grid(size);
        let mut patch = GridMap3dPatch::new();
        let end = start + 1;
        patch.fill_box(
            &map,
            P::new(start, start, start),
            P::new(end, end, end),
            V::new(0),
        );
        patch.apply(&mut map).unwrap();
        let baked = bake_all_chunks(&map).unwrap();
        assert_eq!(baked.len(), if size == 8 && start == 0 { 1 } else { 8 });
        assert_eq!(
            baked
                .iter()
                .map(|out| out.mesh.as_ref().unwrap().mesh.draw_triangles().count())
                .sum::<usize>(),
            48
        );
        assert_eq!(
            baked
                .iter()
                .map(|out| out.collision.as_ref().unwrap().indices.len())
                .sum::<usize>(),
            48
        );
        assert_eq!(
            baked.iter().map(|out| out.nav.indices.len()).sum::<usize>(),
            8
        );
        for out in baked {
            let center = Vec3::splat(end as f32);
            let mesh = out.mesh.unwrap().mesh;
            assert_eq!(mesh.positions().len(), mesh.indices().len() / 6 * 4);
            for tri in mesh.draw_triangles() {
                let [a, b, c] = tri.map(|i| mesh.positions()[i as usize]);
                assert!((b - a).cross(c - a).dot(a - center) > 0.0);
            }
        }
    }
}

#[test]
fn every_shape_has_ccw_faces_world_uvs_and_expected_volume() {
    for (id, volume, nav_count) in [
        (0, 1.0, 2),
        (1, 0.4, 2),
        (2, 0.5, 2),
        (3, 0.625, 16),
        (4, 0.125, 2),
        (5, 2.0 / 3.0, 2),
        (6, 1.0 / 3.0, 2),
    ] {
        for orientation in GridOrientation::ALL {
            let mut map = GridMap3d::new(Vec3::new(2.0, 3.0, 4.0), 8, palette()).unwrap();
            let mut patch = GridMap3dPatch::new();
            patch.set_cell(
                &map,
                P::default(),
                V {
                    palette_id: id,
                    orientation,
                    layer: 5,
                },
            );
            patch.apply(&mut map).unwrap();
            let out = bake_chunk(&map, C::default()).unwrap();
            assert_eq!(out.nav.indices.len(), nav_count);
            let collision = out.collision.unwrap();
            let mesh = out.mesh.unwrap().mesh;
            assert_eq!(mesh.positions(), collision.vertices);
            assert_eq!(mesh.bounds(), collision.bounds);
            let attrs = mesh.attributes();
            let normals = attrs.normals.as_ref().unwrap();
            let tangents = attrs.tangents.as_ref().unwrap();
            let uvs = attrs.tex_coords_0.as_ref().unwrap();
            let mut actual = 0.0;
            for tri in mesh.draw_triangles() {
                let [a, b, c] = tri.map(|i| mesh.positions()[i as usize]);
                let n = (b - a).cross(c - a).normalize();
                let [uv_a, uv_b, uv_c] = tri.map(|i| uvs[i as usize]);
                let (ab, ac) = (uv_b - uv_a, uv_c - uv_a);
                let det = ab.perp_dot(ac);
                let tangent = (((b - a) * ac.y - (c - a) * ab.y) / det).normalize();
                let bitangent = (((c - a) * ab.x - (b - a) * ac.x) / det).normalize();
                actual += a.dot(b.cross(c)) / 6.0;
                for i in tri.map(|i| i as usize) {
                    assert!(normals[i].is_normalized() && n.dot(normals[i]) > 0.99999);
                    let t = tangents[i].truncate();
                    assert!(tangent.dot(t) > 0.5);
                    assert!((normals[i].cross(t) * tangents[i].w).dot(bitangent) > 0.5);
                    assert!(t.is_normalized() && n.dot(t).abs() < 1e-5);
                    assert!(uvs[i].is_finite());
                    let delta = uvs[i] - uvs[tri[0] as usize];
                    assert!((delta.length() - mesh.positions()[i].distance(a)).abs() < 1e-5);
                }
            }
            assert!(
                (actual - 24.0 * volume).abs() < 1e-4,
                "{id} {orientation:?}: {actual}"
            );
        }
    }
}

#[test]
fn distorted_cells_and_subcell_features_are_rejected() {
    for (coord, id) in [
        (P::new(16_777_218, 0, 0), 0),
        (P::new(0, 1_048_576, 0), 1),
        (P::new(0, 0, 4_194_304), 3),
        (P::new(0, 2_097_152, 0), 4),
    ] {
        let mut map = grid(8);
        apply(&mut map, &[coord], id);
        assert!(
            matches!(bake_all_chunks(&map), Err(GridMap3dError::InvalidGeometry(p)) if p == coord)
        );
    }
}

#[test]
fn dense_stairs_exceed_budget_before_emitting_geometry() {
    let mut map = grid(64);
    map.insert_palette_entry(GridPaletteEntry::new(7, "stairs", Stairs { steps: 255 }))
        .unwrap();
    let mut patch = GridMap3dPatch::new();
    patch.fill_box(&map, P::default(), P::new(31, 31, 0), V::new(7));
    patch.apply(&mut map).unwrap();
    assert!(matches!(
        bake_chunk(&map, C::default()),
        Err(GridMap3dError::BakeBudgetExceeded(_))
    ));
}

#[test]
fn independent_surface_filters_and_shadow_slots() {
    let mut map = grid(8);
    let mut visual = GridPaletteEntry::new(7, "visual", Solid);
    visual.solid_collider = false;
    visual.cast_shadow = false;
    visual.walkable_nav = false;
    map.insert_palette_entry(visual).unwrap();
    apply(&mut map, &[P::new(1, 0, 0)], 7);
    let out = bake_chunk(&map, C::default()).unwrap();
    assert!(out.collision.is_none() && out.nav.vertices.is_empty());
    apply(&mut map, &[P::default()], 0);
    let out = bake_chunk(&map, C::default()).unwrap();
    let render = out.mesh.unwrap();
    assert_eq!(render.mesh.submeshes().len(), 2);
    assert_ne!(render.slots[0].cast_shadow, render.slots[1].cast_shadow);
    assert_eq!(render.mesh.indices().len(), 60);
    assert_eq!(out.collision.unwrap().indices.len(), 12);
    assert_eq!(out.nav.indices.len(), 2);
}

#[test]
fn scene_registry_restores_authored_cells_and_native_codec() {
    use nara_reflect::{ComponentRegistryPlugin, Schema};
    use nara_scene::{ScenePlugin, SceneRegistry};
    let mut app = nara_app::App::new();
    app.add_plugins((
        ComponentRegistryPlugin,
        nara_asset::AssetPlugin,
        ScenePlugin,
        GridMap3dPlugin,
    ))
    .unwrap();
    let schema = GridMap3d::type_schema().unwrap();
    assert_eq!(schema.id().as_str(), "nara.GridMap3d");
    assert!(
        nara_reflect::component_registry(app.world())
            .unwrap()
            .get(GridMap3d::COMPONENT_ID)
            .is_some()
    );
    let ops = app
        .world()
        .resource::<SceneRegistry>()
        .schema_properties(schema.id())
        .unwrap();
    let mut map = grid(4);
    apply(&mut map, &[P::new(-1, 0, 1), P::new(3, 2, 0)], 3);
    let encoded = map.encode_component().unwrap();
    ops.validate_candidate(&encoded).unwrap();
    let decoded = GridMap3d::decode_postcard(&map.encode_postcard().unwrap()).unwrap();
    assert_eq!(decoded.cells(), map.cells());
    assert_eq!(decoded.palette(), map.palette());
    let entity = app.world_mut().unwrap().spawn(map).id();
    let restore = ops.capture_restore(app.world(), entity).unwrap();
    let world = app.world_mut().unwrap();
    world.entity_mut(entity).remove::<GridMap3d>();
    restore(world);
    let restored = world.get::<GridMap3d>(entity).unwrap();
    assert_eq!(restored.encode_component().unwrap(), encoded);
    assert_eq!(
        restored.chunk_digest(C::default()),
        decoded.chunk_digest(C::default())
    );
}

#[test]
fn sparse_region_edits_include_pending_cells_without_visiting_empty_space() {
    let mut map = grid(8);
    let min = P::new(i32::MIN, i32::MIN, i32::MIN);
    let max = P::new(i32::MAX, i32::MAX, i32::MAX);
    apply(&mut map, &[min, max], 0);
    let mut patch = GridMap3dPatch::new();
    patch
        .set_cell(&map, P::default(), V::new(1))
        .clear_cell(&map, min)
        .paint_layer(&map, min, max, 5);
    patch.apply(&mut map).unwrap();
    assert_eq!(map.cells().len(), 2);
    assert!(map.cells().values().all(|value| value.layer == 5));
    let mut erase = GridMap3dPatch::new();
    erase
        .set_cell(&map, min, V::new(0))
        .clear_box(&map, min, max);
    assert_eq!(erase.apply(&mut map).unwrap().changed_cells, 2);
    assert!(map.cells().is_empty());
    assert!(bake_all_chunks(&map).unwrap().is_empty());
}

#[test]
fn insertion_order_does_not_change_bakes_or_content_hashes() {
    let mut a = grid(8);
    let mut b = grid(8);
    let left = P::new(-1, 0, 0);
    let right = P::default();
    apply(&mut a, &[left, right], 0);
    apply(&mut b, &[right, left], 0);
    assert_eq!(bake_all_chunks(&a).unwrap(), bake_all_chunks(&b).unwrap());
    let mut noop = GridMap3dPatch::new();
    noop.clear_cell(&a, left).set_cell(&a, left, V::new(0));
    assert!(noop.apply(&mut a).unwrap().dirty_chunks.is_empty());
    assert_eq!(a.chunk_revision(C::new(-1, 0, 0)), 1);
}

#[test]
fn non_occluding_solids_keep_shared_faces_and_enclosed_chunks_have_no_mesh() {
    let mut map = grid(1);
    let mut entry = GridPaletteEntry::new(7, "glass", Solid);
    entry.occludes_neighbors = false;
    map.insert_palette_entry(entry).unwrap();
    apply(&mut map, &[P::default()], 0);
    let neighbors = GridFace::ALL.map(|f| P::default().neighbor(f).unwrap());
    apply(&mut map, &neighbors, 7);
    assert_eq!(
        bake_chunk(&map, C::default())
            .unwrap()
            .mesh
            .unwrap()
            .mesh
            .indices()
            .len(),
        36
    );
    apply(&mut map, &neighbors, 0);
    let enclosed = bake_chunk(&map, C::default()).unwrap();
    assert!(
        enclosed.mesh.is_none() && enclosed.collision.is_none() && enclosed.nav.indices.is_empty()
    );
    assert!(enclosed.assembly().is_none());
}

#[test]
fn grid_chunk_into_assembly_preserves_material_shadow_slots_and_keeps_collision_nav_intact() {
    let shared_material = nara_asset::AssetProductRef::primary(
        "0193f100-9999-7000-8000-000000000077".parse().unwrap(),
    );
    let mut map = grid(4);

    let mut caster = GridPaletteEntry::new(10, "stone_cast", Solid);
    caster.material = Some(shared_material);
    caster.cast_shadow = true;
    caster.solid_collider = true;
    caster.walkable_nav = true;
    map.insert_palette_entry(caster).unwrap();

    let mut non_caster = GridPaletteEntry::new(11, "stone_nocast", Solid);
    non_caster.material = Some(shared_material);
    non_caster.cast_shadow = false;
    non_caster.solid_collider = true;
    non_caster.walkable_nav = true;
    map.insert_palette_entry(non_caster).unwrap();

    let mut default_nocast = GridPaletteEntry::new(12, "default_nocast", Solid);
    default_nocast.material = None;
    default_nocast.cast_shadow = false;
    map.insert_palette_entry(default_nocast).unwrap();

    let mut patch = GridMap3dPatch::new();
    patch
        .set_cell(&map, P::new(0, 0, 0), V::new(10))
        .set_cell(&map, P::new(2, 0, 0), V::new(11))
        .set_cell(&map, P::new(0, 0, 2), V::new(12));
    patch.apply(&mut map).unwrap();

    let baked = bake_chunk(&map, C::default()).unwrap();
    let expected_collision = baked.collision.clone();
    let expected_nav = baked.nav.clone();
    assert!(expected_collision.is_some());
    assert!(!expected_nav.indices.is_empty());

    let chunk_mesh = baked.mesh.as_ref().expect("non-empty chunk mesh");
    assert_eq!(chunk_mesh.slots.len(), 3);

    let assembly = chunk_mesh
        .into_assembly()
        .expect("non-empty chunk converts to assembly");
    assert_eq!(baked.assembly(), Some(assembly.clone()));
    assert_eq!(assembly.parts().len(), 3);

    // Same material with different cast_shadow policy MUST remain two distinct slots!
    let cast_slot = GridMaterialSlot {
        material: Some(shared_material),
        cast_shadow: true,
    };
    let nocast_slot = GridMaterialSlot {
        material: Some(shared_material),
        cast_shadow: false,
    };
    let cast_part = assembly
        .part_by_name(&cast_slot.assembly_slot_name())
        .expect("cast shadow part");
    let nocast_part = assembly
        .part_by_name(&nocast_slot.assembly_slot_name())
        .expect("non-cast shadow part");
    assert_ne!(cast_part.slot_id, nocast_part.slot_id);
    assert!(cast_part.slot.cast_shadows);
    assert!(!nocast_part.slot.cast_shadows);
    assert!(cast_part.slot.receive_shadows);
    assert!(nocast_part.slot.receive_shadows);

    // Total triangle indices and union bounds match the baked chunk mesh.
    let part_indices: usize = assembly
        .parts()
        .iter()
        .map(|part| part.mesh.indices().len())
        .sum();
    assert_eq!(part_indices, chunk_mesh.mesh.indices().len());
    assert_eq!(assembly.bounds(), Some(chunk_mesh.mesh.bounds()));

    // Collision and nav outputs remain completely intact.
    assert_eq!(baked.collision, expected_collision);
    assert_eq!(baked.nav, expected_nav);

    // Empty chunk yields None.
    let empty = bake_chunk(&map, C::new(5, 5, 5)).unwrap();
    assert!(empty.mesh.is_none());
    assert!(empty.assembly().is_none());
}
