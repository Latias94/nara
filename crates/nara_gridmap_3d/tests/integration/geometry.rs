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
