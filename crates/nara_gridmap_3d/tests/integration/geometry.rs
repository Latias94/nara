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
