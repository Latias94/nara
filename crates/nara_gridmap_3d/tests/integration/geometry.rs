use super::*;
use nara_core::Ray3d;
#[test]
fn every_shape_has_ccw_faces_world_uvs_and_expected_volume() {
    for (id, volume, nav_count) in [
        (0, 1.0, 2),
        (1, 0.4, 2),
        (2, 0.5, 2),
        (3, 0.625, 8),
        (4, 0.125, 2),
        (5, 2.0 / 3.0, 2),
        (6, 1.0 / 3.0, 2),
    ] {
        for orientation in GridOrientation::all(GridTopology::Cube) {
            let mut map =
                GridMap3d::new(Vec3::new(2.0, 3.0, 4.0), GridTopology::Cube, palette()).unwrap();
            let mut patch = GridMap3dPatch::new();
            patch
                .set_cell(
                    &map,
                    P::default(),
                    V {
                        palette_id: pid(id + 1),
                        flags: CellFlags::default(),
                        orientation,
                        layer: 5,
                    },
                )
                .unwrap();
            patch.apply(&mut map).unwrap();
            let out = bake_chunk(&map.snapshot(C::default()).unwrap()).unwrap();
            if orientation.rotate_cube_face(PosY) == PosY {
                assert_eq!(out.walkable_surface.indices.len(), nav_count);
            }
            for tri in &out.walkable_surface.indices {
                let [a, b, c] = tri.map(|i| out.walkable_surface.vertices[i as usize]);
                assert!((b - a).cross(c - a).y > 0.);
            }
            assert_eq!(
                out.nav_source.indices.len(),
                out.collision.as_ref().unwrap().indices.len()
            );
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

fn oracle(out: &GridChunkBakeOutput, ray: Ray3d) -> Option<f64> {
    let mesh = &out.mesh.as_ref()?.mesh;
    let o = ray.origin().as_dvec3();
    let d = ray.direction().as_dvec3();
    mesh.draw_triangles()
        .filter_map(|tri| {
            let [a, b, c] = tri.map(|i| (mesh.positions()[i as usize] + out.origin).as_dvec3());
            let (e, f) = (b - a, c - a);
            let det = e.dot(d.cross(f));
            if det.abs() < 1e-12 {
                return None;
            }
            let s = o - a;
            let u = s.dot(d.cross(f)) / det;
            let v = d.dot(s.cross(e)) / det;
            let t = f.dot(s.cross(e)) / det;
            (u >= -1e-8 && v >= -1e-8 && u + v <= 1.00000001 && t >= 0.).then_some(t)
        })
        .min_by(f64::total_cmp)
}
#[test]
fn dda_matches_brute_force() {
    let size = Vec3::new(2., 3., 4.);
    for id in 1..=7 {
        for code in [0, 1, 5, 8, 14, 19, 32, 55] {
            let mut m = GridMap3d::new(size, GridTopology::Cube, palette()).unwrap();
            let mut v = value(id);
            v.orientation = GridOrientation::from_raw_cube(code).unwrap();
            let p = P::new(-17, 1, 0);
            GridMap3dPatch::new()
                .set_cell(&m, p, v)
                .unwrap()
                .apply(&mut m)
                .unwrap();
            let out = bake_all_chunks(&m).unwrap().pop().unwrap();
            let base = Vec3::new(-34., 3., 0.);
            for i in 0..40 {
                let u = (i as f32 + 0.31) / 40.;
                let q = base + size * Vec3::new(u, 1. - u, 0.32);
                for (o, d) in [
                    (q, Vec3::new(0.7, -0.2, 0.8)),
                    (q - Vec3::X * 100., Vec3::new(1., -0., 0.)),
                    (q + Vec3::Y * 80., Vec3::NEG_Y),
                    (q - Vec3::Z * 90., Vec3::Z),
                ] {
                    let ray = Ray3d::new(o, d).unwrap();
                    let expected = oracle(&out, ray);
                    let hit = raycast_grid(&m, ray, 200., None).unwrap();
                    assert_eq!(hit.is_some(), expected.is_some(), "{id} {code} {ray:?}");
                    if let (Some(t), Some(h)) = (expected, hit) {
                        assert_eq!(h.coord, p);
                        assert!(
                            (t - h.distance).abs() < 1e-5,
                            "{id} {code} {ray:?} {h:?} {t}"
                        );
                        assert!(h.normal.is_normalized());
                    }
                }
            }
        }
    }
}
#[test]
fn simultaneous_boundaries_slice_and_archway() {
    let mut m = grid();
    put(&mut m, &[P::new(16, 16, 16)], 1);
    for (o, d) in [
        (Vec3::ZERO, Vec3::ONE),
        (Vec3::splat(32.), -Vec3::ONE),
        (Vec3::new(0., 16.5, 0.), Vec3::new(1., -0., 1.)),
    ] {
        let hit = raycast_grid(&m, Ray3d::new(o, d).unwrap(), 100., None)
            .unwrap()
            .unwrap();
        assert_eq!(hit.coord, P::new(16, 16, 16));
    }
    let ray = Ray3d::new(Vec3::splat(16.5) + Vec3::Y * 10., -Vec3::Y).unwrap();
    let cast = |min_y, max_y| {
        raycast_grid(&m, ray, 100., Some(ActiveFloorSlice { min_y, max_y })).unwrap()
    };
    assert!(cast(1., 15.).is_none());
    assert_eq!(cast(16.5, 18.).unwrap().distance, 9.5);
    let mut m = grid();
    let a = P::new(-2, 0, 0);
    GridMap3dPatch::new()
        .place_piece(&m, a, value(8), Reject)
        .unwrap()
        .apply(&mut m)
        .unwrap();
    let shoot = |x| {
        raycast_grid(
            &m,
            Ray3d::new(Vec3::new(x, 0.5, -55.), Vec3::Z).unwrap(),
            100.,
            None,
        )
        .unwrap()
    };
    assert!(shoot(-0.5).is_none());
    assert_eq!(shoot(0.5).unwrap().anchor.coord, a);
}
#[test]
fn chunk_local_culling_welding_slots_and_budget() {
    let mut m = grid();
    GridMap3dPatch::new()
        .fill_box(&m, P::new(-1, -1, -1), P::default(), value(1))
        .unwrap()
        .apply(&mut m)
        .unwrap();
    let baked = bake_all_chunks(&m).unwrap();
    assert_eq!(baked.len(), 8);
    assert_eq!(
        baked
            .iter()
            .map(|o| o.mesh.as_ref().unwrap().mesh.draw_triangles().count())
            .sum::<usize>(),
        48
    );
    assert_eq!(
        baked
            .iter()
            .map(|o| o.walkable_surface.indices.len())
            .sum::<usize>(),
        8
    );
    let mut m = grid();
    let mut e = GridPaletteEntry::new(pid(10), "visual", Solid);
    e.solid_collider = false;
    e.walkable_nav = false;
    e.cast_shadow = false;
    m.insert_palette_entry(e).unwrap();
    put(&mut m, &[P::default()], 1);
    put(&mut m, &[P::new(1, 0, 0)], 10);
    let out = bake_all_chunks(&m).unwrap().pop().unwrap();
    let mesh = out.mesh.as_ref().unwrap();
    assert_eq!(mesh.slots.len(), 2);
    assert_ne!(mesh.slots[0].slot, mesh.slots[1].slot);
    assert_ne!(mesh.slots[0].cast_shadow, mesh.slots[1].cast_shadow);
    assert_eq!(out.assembly().unwrap().unwrap().parts().len(), 2);
    assert_eq!(mesh.mesh.indices().len(), 60);
    assert_eq!(out.collision.as_ref().unwrap().indices.len(), 12);
    assert_eq!(out.walkable_surface.indices.len(), 2);
    put(&mut m, &[P::new(1, 0, 0)], 1);
    assert_eq!(
        bake_all_chunks(&m).unwrap()[0]
            .walkable_surface
            .vertices
            .len(),
        6
    );
    m.insert_palette_entry(GridPaletteEntry::new(
        pid(11),
        "heavy",
        Stairs { steps: 255 },
    ))
    .unwrap();
    GridMap3dPatch::new()
        .fill_box(&m, P::default(), P::new(15, 15, 15), value(11))
        .unwrap()
        .apply(&mut m)
        .unwrap();
    assert!(matches!(bake_all_chunks(&m), Err(E::BakeBudgetExceeded(_))));
}
#[test]
fn inclusive_ray_limit_and_phase_across_signed_chunks() {
    let mut m = grid();
    let mut e = GridPaletteEntry::new(pid(10), "phased", Solid);
    if let VisualRepr::ProceduralBlock { uv_scale, .. } = &mut e.visual {
        *uv_scale = 0.37;
    }
    m.insert_palette_entry(e).unwrap();
    for x in [-16, 0, 16] {
        let p = P::new(x, 0, 0);
        put(&mut m, &[p], 10);
        let ray = Ray3d::new(Vec3::new(x as f32 - 2., 0.5, 0.5), Vec3::X).unwrap();
        assert!(raycast_grid(&m, ray, 1.999, None).unwrap().is_none());
        assert_eq!(
            raycast_grid(&m, ray, 2., None).unwrap().unwrap().distance,
            2.
        );
        let out = bake_chunk(&m.snapshot(p.chunk_coord()).unwrap()).unwrap();
        let mesh = out.mesh.unwrap().mesh;
        let attrs = mesh.attributes();
        for (i, &point) in mesh.positions().iter().enumerate() {
            let normal = attrs.normals.as_ref().unwrap()[i];
            let u = attrs.tangents.as_ref().unwrap()[i].truncate();
            let world = point + out.origin;
            let expected = nara_core::Vec2::new(world.dot(u), world.dot(normal.cross(u))) * 0.37;
            let d = attrs.tex_coords_0.as_ref().unwrap()[i] - expected;
            assert!((d - d.round()).length() < 1e-5);
        }
    }
}
#[test]
fn paired_masks_cull_only_aligned_contact_faces() {
    let mut m = grid();
    let a = P::new(15, 0, 0);
    let b = a.neighbor(PosX).unwrap();
    m.insert_palette_entry(GridPaletteEntry::new(pid(10), "half", Slab { height: 0.5 }))
        .unwrap();
    let triangles = |m: &GridMap3d| {
        bake_all_chunks(m)
            .unwrap()
            .iter()
            .map(|o| o.mesh.as_ref().unwrap().mesh.draw_triangles().count())
            .sum::<usize>()
    };
    put(&mut m, &[a, b], 2);
    assert_eq!(triangles(&m), 24);
    put(&mut m, &[a, b], 10);
    assert_eq!(triangles(&m), 20);
    let mut v = value(10);
    v.orientation = GridOrientation::from_raw_cube(36).unwrap();
    GridMap3dPatch::new()
        .set_cell(&m, b, v)
        .unwrap()
        .apply(&mut m)
        .unwrap();
    assert_eq!(triangles(&m), 24);
}

#[test]
fn long_rays_skip_empty_space_and_still_find_distant_chunks() {
    let mut m = grid();
    put(&mut m, &[P::default()], 1);
    let ray = Ray3d::new(Vec3::new(0., 1.5, 0.5), Vec3::X).unwrap();
    assert!(raycast_grid(&m, ray, 1e12, None).unwrap().is_none());
    let away = Ray3d::new(Vec3::new(0., 0.5, 0.5), Vec3::NEG_X).unwrap();
    assert!(raycast_grid(&m, away, 1e12, None).unwrap().is_none());
    let far = P::new(1_000_000_000, 1, 0);
    put(&mut m, &[far], 1);
    assert_eq!(
        raycast_grid(&m, ray, 1e12, None).unwrap().unwrap().coord,
        far
    );
}

#[test]
fn invalid_snapshot_metadata_is_rejected_before_iteration() {
    let mut s = grid().snapshot(C::default()).unwrap();
    for t in [GridTopology::Cube, GridTopology::HexPointyPrism] {
        s.topology = t;
        s.token.chunk = C::new(i32::MAX, 0, 0);
        s.cell_size = Vec3::ONE;
        assert_eq!(s.interior().count(), 0);
        assert!(matches!(bake_chunk(&s), Err(E::CoordinateOverflow)));
        s.token.chunk = C::default();
        s.cell_size = Vec3::NAN;
        assert!(matches!(bake_chunk(&s), Err(E::InvalidCellSize)));
    }
}

#[test]
fn checkerboard_stairs_exceed_combined_stream_budget() {
    for t in [
        GridTopology::Cube,
        GridTopology::HexPointyPrism,
        GridTopology::HexFlatPrism,
    ] {
        let mut m = GridMap3d::new(Vec3::splat(2.), t, GridCellPalette::new()).unwrap();
        m.insert_palette_entry(GridPaletteEntry::new(
            pid(1),
            "heavy",
            Stairs { steps: 255 },
        ))
        .unwrap();
        let cells: Vec<_> = (0..CHUNK_VOLUME)
            .map(|i| C::default().cell(i).unwrap())
            .filter(|p| (p.x + p.y + p.z) % 2 == 0)
            .take(700)
            .collect();
        put(&mut m, &cells, 1);
        let s = m.snapshot(C::default()).unwrap();
        assert!(matches!(bake_chunk(&s), Err(E::BakeBudgetExceeded(_))));
        if t.is_hex() {
            assert!(matches!(bake_hex_chunk(&s), Err(E::BakeBudgetExceeded(_))));
        }
    }
}

#[test]
fn unified_bake_honors_simulation_and_slot_ao_for_each_lattice() {
    for t in [
        GridTopology::Cube,
        GridTopology::HexPointyPrism,
        GridTopology::HexFlatPrism,
    ] {
        let mut m = GridMap3d::new(Vec3::ONE, t, GridCellPalette::new()).unwrap();
        for id in 1..=2 {
            m.insert_palette_entry(GridPaletteEntry::new(pid(id), "stone", Solid))
                .unwrap();
        }
        put(&mut m, &[P::new(1, 1, 1), P::new(2, 2, 1)], 1);
        put(&mut m, &[P::new(6, 1, 1), P::new(7, 2, 1)], 2);
        let s = m.snapshot(C::default()).unwrap();
        let all = bake_all_chunks(&m).unwrap();
        assert_eq!(all.len(), 1);
        let baked = &all[0];
        assert!(baked.collision.is_some());
        assert!(!baked.nav_source.indices.is_empty());
        assert!(!baked.walkable_surface.indices.is_empty());
        if t.is_hex() {
            assert_eq!(*baked, bake_hex_chunk(&s).unwrap());
        }
        let options = BakeOptions {
            simulation: false,
            slot_vertex_ao: Some([GridMaterialSlotId(1)].into()),
            ..Default::default()
        };
        let filtered = bake_chunk_with_options(&s, &options).unwrap();
        assert!(filtered.collision.is_none());
        assert_eq!(filtered.nav_source, NavBakeSourceGeometry::default());
        assert_eq!(filtered.walkable_surface, WalkableSurfaceProduct::default());
        for (product, gated) in [(baked, false), (&filtered, true)] {
            let draw = product.mesh.as_ref().unwrap();
            let colors = draw.mesh.attributes().colors.as_ref().unwrap();
            assert_eq!(draw.slots.len(), 2);
            for (slot, range) in draw.slots.iter().zip(draw.mesh.submeshes()) {
                let darkened = draw
                    .mesh
                    .indices()
                    .iter()
                    .skip(range.first_index as usize)
                    .take(range.index_count as usize)
                    .any(|i| colors[i as usize].w < 1.);
                assert_eq!(darkened, !gated || slot.slot == GridMaterialSlotId(1));
            }
        }
        let plain = bake_render_chunk(&s, TerrainMeshingMode::CulledOnly, false).unwrap();
        assert!(plain.mesh.unwrap().mesh.attributes().colors.is_none());
    }
}

#[test]
fn hollow_anchor_owns_one_instance_and_one_cooked_proxy() {
    for t in [
        GridTopology::Cube,
        GridTopology::HexPointyPrism,
        GridTopology::HexFlatPrism,
    ] {
        let mut m = GridMap3d::new(Vec3::ONE, t, GridCellPalette::new()).unwrap();
        let mut e = GridPaletteEntry::new(pid(1), "arch", Solid);
        e.footprint = [2, 1, 1];
        e.visual = VisualRepr::KitMesh {
            mesh: nara_asset::AssetProductRef::primary(
                "0193f100-9999-7000-8000-000000000088".parse().unwrap(),
            ),
            pivot_offset: Vec3::ZERO,
            visual_bounds_overshoot: Vec3::ZERO,
            double_sided: false,
        };
        e.occlusion.0.insert([0; 3], [FaceOcclusionMask::EMPTY; 8]);
        m.insert_palette_entry(e).unwrap();
        GridMap3dPatch::new()
            .place_piece(&m, P::default(), value(1), Reject)
            .unwrap()
            .apply(&mut m)
            .unwrap();
        let s = m.snapshot(C::default()).unwrap();
        let kits = bake_chunk(&s).unwrap().kit_instances;
        assert_eq!(kits.len(), 1);
        assert_eq!(kits[0].anchor, P::default());
        let proxy = GridTriMeshPart {
            vertices: vec![Vec3::ZERO, Vec3::X, Vec3::Y],
            indices: vec![[0, 1, 2]],
        };
        let proxies = GridKitCollisionProxies([(pid(1), proxy.clone())].into());
        let out = synthesize_chunk_collision_with_proxies(&s, &proxies).unwrap();
        assert_eq!(out.trimesh, proxy);
        // Squaring this triangle's f32 normal underflows despite a nonzero area.
        let mut tiny = s.clone();
        tiny.cell_size = Vec3::splat(1e-12);
        let small = synthesize_chunk_collision_with_proxies(&tiny, &proxies).unwrap();
        assert_eq!(small.trimesh.indices, proxy.indices);
        assert!(out.cuboids.is_empty());
        let fallback = synthesize_chunk_collision(&s).unwrap();
        if t.is_hex() {
            assert_eq!(fallback.trimesh.indices.len(), 20);
        } else {
            assert_eq!(fallback.cuboids[0].min_cell, [1, 0, 0]);
        }
    }
}

#[test]
fn fractional_span_centers_and_scaled_world_picking() {
    use nara_core::{Affine3A, Quat, Ray3d};
    let size = Vec3::new(2., 1.5, 3.);
    let span = TacticalSpanId {
        column: ColumnCoord { a: -2, b: 1 },
        floor_substeps: -4,
    };
    let k = 3f32.sqrt();
    for (t, x, z) in [
        (GridTopology::Cube, -3., 4.5),
        (GridTopology::HexPointyPrism, -3. * k, 4.5),
        (GridTopology::HexFlatPrism, -6., 0.),
    ] {
        let mut map = GridMap3d::new(size, t, GridCellPalette::new()).unwrap();
        map.insert_palette_entry(GridPaletteEntry::new(pid(1), "stone", Solid))
            .unwrap();
        let expected = Vec3::new(x, -0.75, z);
        assert!(
            map.span_local_center(span)
                .unwrap()
                .abs_diff_eq(expected, 1e-5)
        );
        assert!(t.span_local_center(span, Vec3::ZERO).is_none());
        let rotation = Quat::from_rotation_x(0.7);
        let pose = Affine3A::from_scale_rotation_translation(
            Vec3::new(0.5, 2., 3.),
            rotation,
            Vec3::new(2., 4., 6.),
        );
        assert!(
            map.span_world_center(pose, span)
                .unwrap()
                .abs_diff_eq(pose.transform_point3(expected), 1e-5)
        );
        assert!(
            map.span_world_center(Affine3A::from_translation(Vec3::NAN), span)
                .is_none()
        );
        let p = P::new(-2, 0, 1);
        let upper = P::new(-2, 1, 1);
        put(&mut map, &[p, upper], 1);
        let up = rotation * Vec3::Y;
        let ray = Ray3d::new(pose.transform_point3(Vec3::new(x, 5., z)), -up).unwrap();
        let slice = Some(FloorLayerSlice::single(0));
        assert_eq!(
            map.raycast_world_ray(pose, ray, 8., None).unwrap().coord,
            upper
        );
        assert!(map.raycast_world_ray(pose, ray, 6.9, slice).is_none());
        let hit = map.raycast_world_ray(pose, ray, 8., slice).unwrap();
        assert_eq!(hit.coord, p);
        assert!((hit.distance - 7.).abs() < 1e-5);
        assert!(hit.normal.abs_diff_eq(up, 1e-5));
        assert_eq!(map.raycast_world_ray_los(pose, ray, 8., slice), Some(hit));
        assert!(
            map.raycast_world_ray(Affine3A::ZERO, ray, 8., None)
                .is_none()
        );
        assert!(
            map.raycast_world_ray(Affine3A::from_scale(Vec3::splat(f32::MAX)), ray, 8., None)
                .is_none()
        );
    }
}

#[test]
fn cutaway_matches_an_open_top_even_across_the_chunk_halo() {
    for t in [
        GridTopology::Cube,
        GridTopology::HexPointyPrism,
        GridTopology::HexFlatPrism,
    ] {
        for y in [0, 15] {
            // Non-power-of-2 metric heights like 2.4m and 2.8m have zero float boundary cliff.
            let mut map =
                GridMap3d::new(Vec3::new(1.2, 2.4, 1.2), t, GridCellPalette::new()).unwrap();
            map.insert_palette_entry(GridPaletteEntry::new(pid(1), "stone", Solid))
                .unwrap();
            put(&mut map, &[P::new(0, y, 0)], 1);
            let open = bake_chunk(&map.snapshot(C::default()).unwrap()).unwrap();
            put(&mut map, &[P::new(0, y + 1, 0)], 1);
            let s = map.snapshot(C::default()).unwrap();
            let full = bake_chunk(&s).unwrap();
            let cut = bake_chunk_with_options(
                &s,
                BakeOptions {
                    floor_slice: Some(FloorLayerSlice::new(0, y)),
                    ..Default::default()
                },
            )
            .unwrap();
            assert_ne!(full.mesh, open.mesh);
            assert_eq!(cut.mesh, open.mesh);
            assert_eq!(cut.collision, full.collision);
            assert_eq!(cut.nav_source, full.nav_source);
            assert_eq!(cut.walkable_surface, full.walkable_surface);
        }
    }
}

#[test]
fn multistory_kit_visibility_stays_consistent_across_render_culling_and_picking() {
    use nara_core::{Affine3A, source::AssetProductRef};
    for t in [GridTopology::Cube, GridTopology::HexPointyPrism] {
        let mut palette = GridCellPalette::new();
        palette
            .insert(GridPaletteEntry::new(pid(1), "stone", Solid))
            .unwrap();
        let mut tall = GridPaletteEntry::new(pid(2), "pillar", Solid);
        tall.footprint = [1, 2, 1];
        tall.visual = VisualRepr::KitMesh {
            mesh: AssetProductRef::from_bytes([9; 32]).unwrap(),
            pivot_offset: Vec3::ZERO,
            visual_bounds_overshoot: Vec3::ZERO,
            double_sided: false,
        };
        palette.insert(tall).unwrap();
        let mut map = GridMap3d::new(Vec3::new(1.0, 2.8, 1.0), t, palette).unwrap();
        GridMap3dPatch::new()
            .place_piece(
                &map,
                P::new(0, 0, 0),
                GridCellValue::new(pid(2)),
                OverlapPolicy::Reject,
            )
            .unwrap()
            .apply(&mut map)
            .unwrap();
        let snap = map.snapshot(C::default()).unwrap();
        let [cx, _, cz] = t
            .local_origin(P::new(0, 0, 0), Vec3::new(1.0, 2.8, 1.0))
            .unwrap();
        let x = if t.is_hex() {
            cx as f32
        } else {
            cx as f32 + 0.5
        };
        let z = if t.is_hex() {
            cz as f32
        } else {
            cz as f32 + 0.5
        };
        // Ray targeting the upper follower cell at y = 1 (world y in [2.8, 5.6]).
        let upper_ray = Ray3d::new(Vec3::new(x, 8.0, z), Vec3::NEG_Y).unwrap();

        // Slice only y = 1: anchor is at y = 0, so the kit is NOT rendered and must NOT pick.
        let slice_y1 = FloorLayerSlice::single(1);
        let baked_y1 = bake_chunk_with_options(
            &snap,
            BakeOptions {
                floor_slice: Some(slice_y1),
                simulation: false,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(baked_y1.kit_instances.is_empty());
        assert!(
            map.raycast_world_ray(Affine3A::IDENTITY, upper_ray, 10.0, Some(slice_y1))
                .is_none()
        );

        // Slice only y = 0: anchor is at y = 0, so the full kit IS rendered and its upper cell picks.
        let slice_y0 = FloorLayerSlice::single(0);
        let baked_y0 = bake_chunk_with_options(
            &snap,
            BakeOptions {
                floor_slice: Some(slice_y0),
                simulation: false,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(baked_y0.kit_instances.len(), 1);
        let hit = map
            .raycast_world_ray(Affine3A::IDENTITY, upper_ray, 10.0, Some(slice_y0))
            .unwrap();
        assert_eq!(hit.coord, P::new(0, 1, 0));
        assert_eq!(hit.anchor.coord, P::new(0, 0, 0));
    }
}

#[test]
fn world_ray_preserves_normal_under_extreme_anisotropic_scale_and_skips_disjoint_chunks() {
    use nara_core::Affine3A;
    let mut palette = GridCellPalette::new();
    palette
        .insert(GridPaletteEntry::new(pid(1), "stone", Solid))
        .unwrap();
    let mut map = GridMap3d::new(Vec3::ONE, GridTopology::Cube, palette).unwrap();
    put(&mut map, &[P::new(0, 0, 0), P::new(0, 32, 0)], 1);

    let pose = Affine3A::from_scale(Vec3::new(1e-23, 1e23, 1.0));
    let ray = Ray3d::new(Vec3::new(0.5e-23, 2.0e23, 0.5), Vec3::NEG_Y).unwrap();
    let hit = map
        .raycast_world_ray(pose, ray, f32::MAX / 4.0, Some(FloorLayerSlice::single(0)))
        .unwrap();
    assert_eq!(hit.coord, P::new(0, 0, 0));
    assert!(
        hit.normal.abs_diff_eq(Vec3::Y, 1e-5),
        "normal = {:?}",
        hit.normal
    );
}

#[test]
fn tactical_line_of_sight_origin_distinguishes_direct_and_corner_peek() {
    let mut palette = GridCellPalette::new();
    palette
        .insert(GridPaletteEntry::new(pid(1), "floor", Solid))
        .unwrap();
    let mut wall = GridPaletteEntry::new(pid(2), "wall", Solid);
    wall.nav_cover = GridCoverClass::Full;
    wall.blocks_los = true;
    wall.walkable_nav = false;
    palette.insert(wall).unwrap();
    let mut map = GridMap3d::new(Vec3::ONE, GridTopology::Cube, palette).unwrap();
    put(
        &mut map,
        &[
            P::new(0, 0, 0),
            P::new(0, 0, -1),
            P::new(1, 0, 0),
            P::new(2, 0, 0),
            P::new(3, 0, 0),
        ],
        1,
    );
    put(&mut map, &[P::new(1, 1, 0), P::new(1, 2, 0)], 2);
    let graph = TacticalGridGraph::build_from_map(&map, &TacticalRules::default());
    let shooter = TacticalSpanId {
        column: ColumnCoord { a: 0, b: 0 },
        floor_substeps: 8,
    };
    let target = TacticalSpanId {
        column: ColumnCoord { a: 3, b: 0 },
        floor_substeps: 8,
    };
    // Direct LOS blocked by wall at (1, 1..=2, 0), but peeking around direction 0 (+X)
    // steps out to (0, -1) and returns that exact firing origin.
    assert_eq!(graph.line_of_sight_origin(shooter, target, 6, None), None);
    let peek_origin = graph
        .line_of_sight_origin(shooter, target, 6, Some(0))
        .unwrap();
    assert_eq!(peek_origin.column, ColumnCoord { a: 0, b: -1 });
    assert!(graph.line_of_sight(shooter, target, 6, Some(0)));
    // Direct shot from the open side span returns the shooter's own span.
    assert_eq!(
        graph.line_of_sight_origin(peek_origin, target, 6, Some(0)),
        Some(peek_origin)
    );
}

fn assert_walkable_bit_exact(actual: &WalkableSurfaceProduct, expected: &WalkableSurfaceProduct) {
    assert_eq!(actual.indices, expected.indices);
    assert_eq!(actual.vertices.len(), expected.vertices.len());
    for (a, b) in actual.vertices.iter().zip(&expected.vertices) {
        assert_eq!(
            a.to_array().map(f32::to_bits),
            b.to_array().map(f32::to_bits),
            "vertex bits differ: actual={a:?} expected={b:?}"
        );
    }
}

#[test]
fn walkable_surface_bake_matches_full_bake_bit_for_bit_cube_and_hex() {
    use nara_core::source::AssetProductRef;
    let mesh = AssetProductRef::from_bytes([42; 32]).unwrap();

    // 1. Cube: solid, slab, slope, stairs, bridge deck, corners, kits,
    //    multi-cell open gate, non-walkable blockers, halo ceiling occluders,
    //    and rotated / reflected / upside-down orientations.
    let mut cpal = palette();
    let mut kit_walk = GridPaletteEntry::new(pid(20), "kit_walk", Solid);
    kit_walk.footprint = [2, 1, 1];
    kit_walk.visual = VisualRepr::KitMesh {
        mesh,
        pivot_offset: Vec3::ZERO,
        visual_bounds_overshoot: Vec3::ZERO,
        double_sided: false,
    };
    cpal.insert(kit_walk).unwrap();
    let mut kit_nowalk = GridPaletteEntry::new(pid(21), "kit_nowalk", Solid);
    kit_nowalk.walkable_nav = false;
    kit_nowalk.visual = VisualRepr::KitMesh {
        mesh,
        pivot_offset: Vec3::ZERO,
        visual_bounds_overshoot: Vec3::ZERO,
        double_sided: false,
    };
    cpal.insert(kit_nowalk).unwrap();
    let mut nowalk = GridPaletteEntry::new(pid(22), "nowalk", Solid);
    nowalk.walkable_nav = false;
    cpal.insert(nowalk).unwrap();

    let mut cube = GridMap3d::new(Vec3::new(1.25, 0.75, 1.5), GridTopology::Cube, cpal).unwrap();
    let mut patch = GridMap3dPatch::new();
    let orientations = [
        GridOrientation::IDENTITY,
        GridOrientation::from_yaw4(Yaw4::Rot90),
        GridOrientation::from_yaw4(Yaw4::Rot180).with_mirror_x(true),
        GridOrientation::from_raw_cube(4).unwrap(), // inverted Y
        GridOrientation::from_raw_cube(8).unwrap(), // pitched
    ];
    for (i, shape_id) in (1u16..=7).enumerate() {
        for (j, &r) in orientations.iter().enumerate() {
            let mut v = value(shape_id);
            v.orientation = r;
            patch
                .set_cell(&cube, P::new((i * 2) as i32, 0, (j * 2) as i32), v)
                .unwrap();
        }
    }
    // Stacked solid cell + halo ceiling occluder at y = 16 (chunk (0, 1, 0)).
    patch.set_cell(&cube, P::new(0, 1, 0), value(22)).unwrap();
    patch.set_cell(&cube, P::new(15, 15, 15), value(1)).unwrap();
    patch.set_cell(&cube, P::new(15, 16, 15), value(1)).unwrap();
    patch.set_cell(&cube, P::new(14, 15, 15), value(5)).unwrap();
    // Multi-cell gate with open middle cell and walkable/non-walkable kits.
    patch
        .place_piece(&cube, P::new(1, 5, 1), value(8), Reject)
        .unwrap();
    patch
        .place_piece(&cube, P::new(6, 5, 6), value(20), Reject)
        .unwrap();
    patch.set_cell(&cube, P::new(9, 5, 6), value(21)).unwrap();
    patch.apply(&mut cube).unwrap();

    let snap = cube.snapshot(C::default()).unwrap();
    let full = bake_chunk(&snap).unwrap().walkable_surface;
    let fast = bake_walkable_surface(&snap).unwrap();
    assert!(!fast.indices.is_empty());
    assert_walkable_bit_exact(&fast, &full);

    // 2. HexPointyPrism & HexFlatPrism: solid, slab, stairs, bridge deck,
    //    rotated/flipped/reflected orientations, halo ceiling occluders, and kits.
    for t in [GridTopology::HexPointyPrism, GridTopology::HexFlatPrism] {
        let mut hpal = hex_palette(t);
        let mut hkit_walk = GridPaletteEntry::new(pid(20), "hex_kit_walk", Solid);
        hkit_walk.visual = VisualRepr::KitMesh {
            mesh,
            pivot_offset: Vec3::ZERO,
            visual_bounds_overshoot: Vec3::ZERO,
            double_sided: false,
        };
        hpal.insert(hkit_walk).unwrap();
        let mut hkit_nowalk = GridPaletteEntry::new(pid(21), "hex_kit_nowalk", Solid);
        hkit_nowalk.walkable_nav = false;
        hkit_nowalk.visual = VisualRepr::KitMesh {
            mesh,
            pivot_offset: Vec3::ZERO,
            visual_bounds_overshoot: Vec3::ZERO,
            double_sided: false,
        };
        hpal.insert(hkit_nowalk).unwrap();

        let mut hex = GridMap3d::new(Vec3::new(1.1, 0.9, 1.3), t, hpal).unwrap();
        let mut hpatch = GridMap3dPatch::new();
        let hex_orientations = [
            GridOrientation::from_raw_hex(0).unwrap(),
            GridOrientation::from_raw_hex(2).unwrap(),
            GridOrientation::from_raw_hex(5)
                .unwrap()
                .with_mirror_x(true),
            GridOrientation::from_raw_hex(7).unwrap(), // flipped upside down
            GridOrientation::from_raw_hex(9)
                .unwrap()
                .with_mirror_x(true),
        ];
        for (i, shape_id) in [1u16, 2, 4, 5, 20, 21].into_iter().enumerate() {
            for (j, &r) in hex_orientations.iter().enumerate() {
                let mut v = value(shape_id);
                v.orientation = r;
                hpatch
                    .set_cell(&hex, P::new((i * 2) as i32, 0, (j * 2) as i32), v)
                    .unwrap();
            }
        }
        // Halo ceiling occluder on chunk top edge + adjacent stacked solid.
        hpatch.set_cell(&hex, P::new(0, 1, 0), value(1)).unwrap();
        hpatch.set_cell(&hex, P::new(15, 15, 15), value(1)).unwrap();
        hpatch.set_cell(&hex, P::new(15, 16, 15), value(1)).unwrap();
        hpatch.apply(&mut hex).unwrap();

        let hsnap = hex.snapshot(C::default()).unwrap();
        let hfull = bake_hex_chunk(&hsnap).unwrap().walkable_surface;
        let hfast = bake_walkable_surface(&hsnap).unwrap();
        assert!(!hfast.indices.is_empty(), "{t:?}");
        assert_walkable_bit_exact(&hfast, &hfull);
    }
}

#[test]
fn walkable_surface_bake_ignores_render_only_budget_and_enforces_walkable_budget() {
    use nara_core::source::AssetProductRef;
    let mesh = AssetProductRef::from_bytes([99; 32]).unwrap();

    for t in [
        GridTopology::Cube,
        GridTopology::HexPointyPrism,
        GridTopology::HexFlatPrism,
    ] {
        let mut pal = GridCellPalette::for_topology(t);
        pal.insert(GridPaletteEntry::new(pid(1), "floor", Solid))
            .unwrap();
        let mut heavy_render = GridPaletteEntry::new(pid(2), "decor", Stairs { steps: 255 });
        heavy_render.walkable_nav = false;
        heavy_render.solid_collider = false;
        pal.insert(heavy_render).unwrap();
        let mut kit = GridPaletteEntry::new(pid(3), "prop", Solid);
        kit.walkable_nav = false;
        kit.solid_collider = false;
        kit.visual = VisualRepr::KitMesh {
            mesh,
            pivot_offset: Vec3::ZERO,
            visual_bounds_overshoot: Vec3::ZERO,
            double_sided: false,
        };
        pal.insert(kit).unwrap();

        let mut m = GridMap3d::new(Vec3::splat(2.), t, pal).unwrap();
        let decor: Vec<_> = (0..CHUNK_VOLUME)
            .map(|i| C::default().cell(i).unwrap())
            .filter(|p| (p.x + p.y + p.z) % 2 == 0)
            .take(1000)
            .collect();
        put(&mut m, &decor, 2);
        put(&mut m, &[P::new(1, 0, 0), P::new(3, 0, 0)], 3);
        put(&mut m, &[P::new(1, 0, 2)], 1);

        let snap = m.snapshot(C::default()).unwrap();
        // Full bake blows BAKE_BYTES due to render streams on non-walkable stairs.
        assert!(matches!(bake_chunk(&snap), Err(E::BakeBudgetExceeded(_))));
        // Walkable-only bake succeeds and matches an isolated map with just the floor cell.
        let extracted = bake_walkable_surface(&snap).unwrap();
        let mut solo =
            GridMap3d::new(Vec3::splat(2.), t, GridCellPalette::for_topology(t)).unwrap();
        solo.insert_palette_entry(GridPaletteEntry::new(pid(1), "floor", Solid))
            .unwrap();
        put(&mut solo, &[P::new(1, 0, 2)], 1);
        let expected = bake_chunk(&solo.snapshot(C::default()).unwrap())
            .unwrap()
            .walkable_surface;
        assert_walkable_bit_exact(&extracted, &expected);
    }

    // Walkable-only budget is still enforced when walkable surfaces alone exceed BAKE_BYTES.
    let mut hmap = GridMap3d::new(
        Vec3::splat(2.),
        GridTopology::HexPointyPrism,
        GridCellPalette::for_topology(GridTopology::HexPointyPrism),
    )
    .unwrap();
    hmap.insert_palette_entry(GridPaletteEntry::new(
        pid(1),
        "walk_stairs",
        Stairs { steps: 255 },
    ))
    .unwrap();
    let cells: Vec<_> = (0..2048).map(|i| C::default().cell(i).unwrap()).collect();
    put(&mut hmap, &cells, 1);
    let mut heavy_snap = hmap.snapshot(C::default()).unwrap();
    assert!(matches!(
        bake_walkable_surface(&heavy_snap),
        Err(E::BakeBudgetExceeded(_))
    ));

    // Invalid metadata is rejected before iteration.
    heavy_snap.token.chunk = C::new(i32::MAX, 0, 0);
    assert!(matches!(
        bake_walkable_surface(&heavy_snap),
        Err(E::CoordinateOverflow)
    ));
    heavy_snap.token.chunk = C::default();
    heavy_snap.cell_size = Vec3::NAN;
    assert!(matches!(
        bake_walkable_surface(&heavy_snap),
        Err(E::InvalidCellSize)
    ));
}

#[test]
fn cube_raycast_all_26_directions_corridor_and_chunk_boundary_ties() {
    // 1. Multi-chunk -X corridor regression: raycast must hit the nearest chunk first.
    let mut corridor = grid();
    for cx in -2..=3 {
        put(&mut corridor, &[P::new(cx * 16 + 8, 0, 0)], 1);
    }
    let ray_neg_x = Ray3d::new(Vec3::new(62.5, 0.5, 0.5), Vec3::NEG_X).unwrap();
    for expected_cx in (0..=3).rev() {
        let hit = raycast_grid(&corridor, ray_neg_x, 200., None)
            .unwrap()
            .unwrap();
        assert_eq!(hit.coord, P::new(expected_cx * 16 + 8, 0, 0));
        GridMap3dPatch::new()
            .clear_cell(&corridor, hit.coord)
            .unwrap()
            .apply(&mut corridor)
            .unwrap();
    }

    // 2. Differential test across all 26 Cube directions against single-chunk brute force.
    let mut m = grid();
    let mut patch = GridMap3dPatch::new();
    let placements = [
        (P::new(-17, -1, -17), 1),
        (P::new(-16, 0, 0), 2),
        (P::new(-1, 0, 0), 1),
        (P::new(0, 0, 0), 3),
        (P::new(15, 0, 0), 1),
        (P::new(16, 0, 0), 1),
        (P::new(15, 0, 15), 4),
        (P::new(16, 0, 16), 1),
        (P::new(15, 15, 15), 5),
        (P::new(16, 16, 16), 6),
        (P::new(-1, 16, 16), 7),
        (P::new(16, -1, 16), 1),
        (P::new(31, 0, 0), 1),
        (P::new(32, 0, 0), 2),
        (P::new(0, 16, 0), 1),
        (P::new(0, -16, 0), 1),
        (P::new(0, 0, 16), 1),
        (P::new(0, 0, -16), 1),
    ];
    for &(p, shape) in &placements {
        patch.set_cell(&m, p, value(shape)).unwrap();
    }
    patch.apply(&mut m).unwrap();

    // Build an order-independent per-chunk map set for the brute-force oracle.
    let mut by_chunk: std::collections::BTreeMap<C, Vec<(P, u16)>> = Default::default();
    for &(p, shape) in &placements {
        by_chunk
            .entry(p.chunk_coord())
            .or_default()
            .push((p, shape));
    }
    let chunk_maps: Vec<GridMap3d> = by_chunk
        .values()
        .map(|cells| {
            let mut solo = grid();
            let mut p = GridMap3dPatch::new();
            for &(coord, shape) in cells {
                p.set_cell(&solo, coord, value(shape)).unwrap();
            }
            p.apply(&mut solo).unwrap();
            solo
        })
        .collect();

    let origins = [
        Vec3::new(8.5, 0.5, 8.5),
        Vec3::new(16.0, 0.5, 16.0),
        Vec3::new(0.0, 0.0, 0.0),
        Vec3::new(20.25, 4.75, -3.5),
        Vec3::new(-4.0, 8.0, 8.0),
    ];
    let mut hit_count = 0usize;
    for origin in origins {
        for dx in -1..=1 {
            for dy in -1..=1 {
                for dz in -1..=1 {
                    if (dx, dy, dz) == (0, 0, 0) {
                        continue;
                    }
                    let dir = Vec3::new(dx as f32, dy as f32, dz as f32).normalize();
                    let ray = Ray3d::new(origin, dir).unwrap();
                    let actual = raycast_grid(&m, ray, 200., None).unwrap();
                    let mut expected: Option<GridRayHit> = None;
                    for solo in &chunk_maps {
                        if let Some(h) = raycast_grid(solo, ray, 200., None).unwrap()
                            && expected.is_none_or(|prev| {
                                h.distance < prev.distance
                                    || (h.distance == prev.distance && h.coord < prev.coord)
                            })
                        {
                            expected = Some(h);
                        }
                    }
                    assert_eq!(actual, expected, "origin={origin:?} dir=({dx},{dy},{dz})");
                    if actual.is_some() {
                        hit_count += 1;
                    }
                }
            }
        }
    }
    assert!(hit_count > 30);

    // 3. Exact-distance cross-chunk boundary tie: deterministic lowest coord wins.
    let mut tie_map = grid();
    // Slope at (15, 15, 0) in chunk (0,0,0) has its top edge along x=16, y=16;
    // Solid at (16, 16, 0) in chunk (1,1,0) shares that exact corner (16, 16, 0.5).
    put(&mut tie_map, &[P::new(15, 15, 0)], 3);
    put(&mut tie_map, &[P::new(16, 16, 0)], 1);
    let ray_to_edge = Ray3d::new(Vec3::new(15.0, 16.0, 0.5), Vec3::new(1.0, 0.0, 0.0)).unwrap();
    let hit = raycast_grid(&tie_map, ray_to_edge, 10., None)
        .unwrap()
        .unwrap();
    assert_eq!(hit.coord, P::new(16, 16, 0));

    // Symmetric grazing ray hitting (15, 0, 16) in chunk (0,0,1) and (16, 0, 15) in chunk (1,0,0)
    // when cast from (15.5, 0.5, 15.5) toward (+1, 0, +1)? No, cast from (16.5, 0.5, 16.5) toward (-1, 0, -1)
    // where both chunks have identical entry_t and hit distance at the corner (16, 0.5, 16).
    let mut corner_map = grid();
    put(&mut corner_map, &[P::new(15, 0, 16), P::new(16, 0, 15)], 1);
    let corner_ray = Ray3d::new(
        Vec3::new(16.5, 0.5, 16.5),
        Vec3::new(-1.0, 0.0, -1.0).normalize(),
    )
    .unwrap();
    let mut solo_a = grid();
    put(&mut solo_a, &[P::new(15, 0, 16)], 1);
    let mut solo_b = grid();
    put(&mut solo_b, &[P::new(16, 0, 15)], 1);
    let ha = raycast_grid(&solo_a, corner_ray, 10., None).unwrap();
    let hb = raycast_grid(&solo_b, corner_ray, 10., None).unwrap();
    let expected_corner = [ha, hb].into_iter().flatten().min_by(|x, y| {
        x.distance
            .total_cmp(&y.distance)
            .then_with(|| x.coord.cmp(&y.coord))
    });
    assert_eq!(
        raycast_grid(&corner_map, corner_ray, 10., None).unwrap(),
        expected_corner
    );
}

#[test]
fn hex_raycast_all_12_directions_corridor_and_chunk_boundary_ties() {
    for t in [GridTopology::HexPointyPrism, GridTopology::HexFlatPrism] {
        // 1. Multi-chunk -X corridor regression.
        let mut corridor = GridMap3d::new(Vec3::ONE, t, hex_palette(t)).unwrap();
        for cx in -1..=2 {
            put(&mut corridor, &[P::new(cx * 16 + 4, 0, 0)], 1);
        }
        let start = t.hex_center(P::new(40, 0, 0), Vec3::ONE).unwrap();
        let end = t.hex_center(P::new(-20, 0, 0), Vec3::ONE).unwrap();
        let origin = Vec3::from_array(start.map(|v| v as f32));
        let dir = (Vec3::from_array(end.map(|v| v as f32)) - origin).normalize();
        let ray = Ray3d::new(origin, dir).unwrap();
        for expected_cx in (-1..=2).rev() {
            let hit = raycast_hex_grid(&corridor, ray, 200., None)
                .unwrap()
                .unwrap();
            assert_eq!(hit.coord, P::new(expected_cx * 16 + 4, 0, 0), "{t:?}");
            GridMap3dPatch::new()
                .clear_cell(&corridor, hit.coord)
                .unwrap()
                .apply(&mut corridor)
                .unwrap();
        }

        // 2. Multi-chunk differential test across all 12 horizontal Hex directions
        //    (6 face normals + 6 corner directions) and tilted 3D directions.
        let mut m = GridMap3d::new(Vec3::ONE, t, hex_palette(t)).unwrap();
        let placements = [
            (P::new(15, 0, 0), 1),
            (P::new(16, 0, 0), 1),
            (P::new(15, 0, 15), 2),
            (P::new(16, 0, 16), 4),
            (P::new(15, 0, -1), 5),
            (P::new(-1, 0, 0), 1),
            (P::new(-1, 0, -1), 2),
            (P::new(0, 0, 16), 1),
            (P::new(0, 0, -16), 1),
            (P::new(16, 1, 0), 1),
            (P::new(-16, 0, 16), 1),
            (P::new(32, 0, 0), 1),
        ];
        let mut patch = GridMap3dPatch::new();
        for &(p, shape) in &placements {
            patch.set_cell(&m, p, value(shape)).unwrap();
        }
        patch.apply(&mut m).unwrap();

        let mut by_chunk: std::collections::BTreeMap<C, Vec<(P, u16)>> = Default::default();
        for &(p, shape) in &placements {
            by_chunk
                .entry(p.chunk_coord())
                .or_default()
                .push((p, shape));
        }
        let chunk_maps: Vec<GridMap3d> = by_chunk
            .values()
            .map(|cells| {
                let mut solo = GridMap3d::new(Vec3::ONE, t, hex_palette(t)).unwrap();
                let mut p = GridMap3dPatch::new();
                for &(coord, shape) in cells {
                    p.set_cell(&solo, coord, value(shape)).unwrap();
                }
                p.apply(&mut solo).unwrap();
                solo
            })
            .collect();

        let test_origins = [
            t.hex_center(P::new(8, 0, 4), Vec3::ONE).unwrap(),
            t.hex_center(P::new(15, 0, 1), Vec3::ONE).unwrap(),
            t.hex_center(P::new(16, 0, -1), Vec3::ONE).unwrap(),
        ];
        let mut hit_count = 0usize;
        for o in test_origins {
            let origin = Vec3::from_array(o.map(|v| v as f32));
            for step in 0..12 {
                let angle = (step as f32) * std::f32::consts::FRAC_PI_6;
                for dy in [-0.15_f32, 0.0, 0.15] {
                    let dir = Vec3::new(angle.cos(), dy, angle.sin()).normalize();
                    let ray = Ray3d::new(origin, dir).unwrap();
                    let actual = raycast_hex_grid(&m, ray, 200., None).unwrap();
                    let mut expected: Option<HexRayHit> = None;
                    for solo in &chunk_maps {
                        if let Some(h) = raycast_hex_grid(solo, ray, 200., None).unwrap() {
                            let better = match expected {
                                None => true,
                                Some(prev) => {
                                    let tol = 32. * f64::EPSILON * prev.distance.max(1.);
                                    h.distance < prev.distance - tol
                                        || ((h.distance - prev.distance).abs() <= tol
                                            && (h.coord, h.face as u8)
                                                < (prev.coord, prev.face as u8))
                                }
                            };
                            if better {
                                expected = Some(h);
                            }
                        }
                    }
                    assert_eq!(
                        actual, expected,
                        "{t:?} origin={origin:?} step={step} dy={dy}"
                    );
                    if actual.is_some() {
                        hit_count += 1;
                    }
                }
            }
        }
        assert!(hit_count > 20, "{t:?}");
    }
}

#[test]
fn hex_raycast_cross_chunk_tie_break_at_large_axial_coord() {
    let a = P::new(-80, 0, 160);
    let b = P::new(-79, 0, 159);
    assert_ne!(a.chunk_coord(), b.chunk_coord());

    // 45° cross-chunk tie-break at c = 10: A and B share the top corner at (0, 1, 239);
    // lowest (coord, face) tie-breaker must return A, not prematurely exit after B.
    let mut map = GridMap3d::new(
        Vec3::ONE,
        GridTopology::HexPointyPrism,
        hex_palette(GridTopology::HexPointyPrism),
    )
    .unwrap();
    put(&mut map, &[a, b], 1);
    let ray = Ray3d::new(
        Vec3::new(0.0, 2.0, 238.0),
        Vec3::new(0.0, -1.0, 1.0).normalize(),
    )
    .unwrap();
    let hit = raycast_hex_grid(&map, ray, 10.0, None).unwrap().unwrap();
    assert_eq!(hit.coord, a);
}

#[test]
fn hex_raycast_steep_ray_hits_closer_solid_over_farther_slab_across_chunks() {
    let a = P::new(-80, 0, 160);
    let b = P::new(-79, 0, 159);
    assert_ne!(a.chunk_coord(), b.chunk_coord());

    // Steep ray closer solid vs farther slab at c = 10: A (Solid, top y = 1.0) is strictly
    // closer than B (Slab { height: 0.99995 }, top y = 0.99995) and must not be skipped.
    let mut pal = GridCellPalette::for_topology(GridTopology::HexPointyPrism);
    pal.insert(GridPaletteEntry::new(pid(1), "solid", Solid))
        .unwrap();
    pal.insert(GridPaletteEntry::new(
        pid(2),
        "slab",
        Slab { height: 0.99995 },
    ))
    .unwrap();
    let mut map = GridMap3d::new(Vec3::ONE, GridTopology::HexPointyPrism, pal).unwrap();
    put(&mut map, &[a], 1);
    put(&mut map, &[b], 2);
    let ray = Ray3d::new(
        Vec3::new(0.0, 10001.0, 239.0 - 1.0 / 32768.0),
        Vec3::new(0.0, -10000.0, 1.0 / 32768.0).normalize(),
    )
    .unwrap();
    let hit = raycast_hex_grid(&map, ray, 20000.0, None).unwrap().unwrap();
    assert_eq!(hit.coord, a);
}
