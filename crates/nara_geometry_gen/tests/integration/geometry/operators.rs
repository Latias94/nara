use super::*;

#[test]
fn concave_triangles_preserve_area() {
    let points: Vec<_> = (0..10)
        .map(|i| Vec2::from_angle(PI * i as f32 / 5.) * if i % 2 == 0 { 2. } else { 0.7 })
        .collect();
    let star = Profile2d::from_points(points, true).unwrap();
    for (mut p, expected) in [(elbow(), 5.), (star, 7. * (PI / 5.).sin())] {
        for _ in 0..2 {
            let triangles = p.triangles().unwrap();
            assert_eq!(triangles, p.triangles().unwrap());
            assert_eq!(triangles.len(), p.points().len() - 2);
            let area = triangles
                .iter()
                .map(|tri| {
                    let [a, b, c] = [0, 1, 2].map(|i| p.points()[tri[i] as usize]);
                    let a = (b - a).perp_dot(c - a) / 2.;
                    assert!(a > 0.);
                    a
                })
                .sum::<f32>();
            assert!((area - p.signed_area().abs()).abs() < 1e-5 && (area - expected).abs() < 1e-5);
            p.ensure_ccw();
            assert!(p.is_ccw());
        }
    }
}
#[test]
fn paths_preserve_closure() {
    use nara_core::geom2d::{Path2d, PathCommand2d};
    let p = Profile2d::from_points([Vec2::ZERO, Vec2::X, Vec2::ONE], false).unwrap();
    assert!(p.triangles().is_err());
    for p in [p, elbow()] {
        let path = Path2d::from_polygon(p.points(), p.is_closed()).unwrap();
        assert_eq!(
            path.commands().last() == Some(&PathCommand2d::Close),
            p.is_closed()
        );
    }
}
#[test]
fn contour_constructors_and_validation() {
    for p in [
        Profile2d::rounded_rect(Vec2::new(3., 2.), 1., 6).unwrap(),
        Profile2d::arch(2., 1., 1., 8).unwrap(),
        Profile2d::regular_polygon(1., 5).unwrap(),
    ] {
        assert!(p.is_ccw());
        solid(&extrude_profile(&p, 1., true, true).unwrap());
    }
    assert!(Profile2d::from_points([Vec2::ZERO, Vec2::ONE, Vec2::Y, Vec2::X], true).is_err());
    assert!(Profile2d::from_points([Vec2::X, Vec2::X], false).is_err());
    assert!(Profile2d::arch(1., 1., 1., u32::MAX).is_err());
}
#[test]
fn colored_builder_grid_and_recompute() {
    let mut m = MeshBuilder3d::new();
    assert_eq!(m.bounds(), None);
    m.push_grid(2, 1, |x, y| {
        let uv = Vec2::new(x as f32, y as f32);
        Vertex3d {
            position: uv.extend(0.),
            normal: Vec3::Z,
            uv,
            color: (x == 0).then_some(Vec4::X),
        }
    })
    .unwrap();
    assert_eq!(m.bounds(), Some((Vec3::ZERO, Vec3::new(2., 1., 0.))));
    assert_eq!(m.vertices().len(), 6);
    m.recompute_smooth_normals().unwrap();
    m.recompute_tangents().unwrap();
    m.flip_winding();
    m.recompute_flat_normals().unwrap();
    assert_eq!(m.vertices().len(), 12);
    let asset = m.build().unwrap();
    let a = asset.attributes();
    assert!(
        a.normals
            .as_ref()
            .unwrap()
            .iter()
            .all(|&v| v == Vec3::NEG_Z)
    );
    assert!(
        a.tangents
            .as_ref()
            .unwrap()
            .iter()
            .all(|&v| v == Vec3::X.extend(-1.))
    );
    let c = a.colors.as_ref().unwrap();
    assert!(c.contains(&Vec4::X) && c.contains(&Vec4::ONE));
}
#[test]
fn mirrored_nonuniform_transform_preserves_outside() {
    let m = beam_between(Vec3::ZERO, Vec3::new(1., 2., 3.), 2., 1., Vec3::Y).unwrap();
    let mut combined = MeshBuilder3d::new();
    let scale = Vec3::new(-3., 2., 0.5);
    combined.append_mesh(&m, Mat4::from_scale(scale)).unwrap();
    assert!((solid(&combined).1 - 3. * solid(&m).1).abs() < 1e-4);
    for (src, dst) in m.vertices().iter().zip(combined.vertices()) {
        assert!((src.normal / scale).normalize().distance(dst.normal) < 1e-5);
    }
    combined
        .append_mesh(&m, Mat4::from_translation(Vec3::splat(20.)))
        .unwrap();
    solid(&combined);
}
#[test]
fn projections_and_deformation_are_transactional() {
    let mut m = beam_between(Vec3::ZERO, Vec3::Z, 2., 2., Vec3::Y).unwrap();
    uv_project(
        &mut m,
        UvProjection::Planar {
            origin: Vec3::X,
            axis_u: Vec3::X,
            axis_v: Vec3::Y,
            scale: 2.,
        },
    )
    .unwrap();
    for v in m.vertices() {
        assert_eq!(v.uv, (v.position - Vec3::X).truncate() * 2.);
    }
    uv_project(&mut m, UvProjection::BoxTriplanar { scale: 0.5 }).unwrap();
    for tri in m.indices().as_chunks::<3>().0 {
        let [a, b, c] = corners(&m, tri);
        assert!((b.uv - a.uv).perp_dot(c.uv - a.uv).abs() >= 0.5);
    }
    let original = m.clone().build().unwrap();
    assert!(
        deform_positions(
            &mut m,
            |p, _, _| if p.z > 0. { Vec3::NAN } else { p * 2. },
            true
        )
        .is_err()
    );
    assert!(m.transform(Mat4::ZERO).is_err());
    assert_eq!(m.clone().build().unwrap(), original);
    deform_positions(&mut m, |p, _, _| p + Vec3::Z * p.x, true).unwrap();
    solid(&m);
}
#[test]
fn cylinder_projection_unwraps_seam() {
    let mut m = cylinder_between(Vec3::ZERO, Vec3::Y, 1., 1., 16, false).unwrap();
    uv_project(
        &mut m,
        UvProjection::Cylindrical {
            center: Vec3::ZERO,
            axis: Vec3::Y,
            radius_scale: 1.,
            height_scale: 2.,
        },
    )
    .unwrap();
    for tri in m.indices().as_chunks::<3>().0 {
        let [a, b, c] = corners(&m, tri);
        assert_eq!(a.uv.y, 2. * a.position.y);
        assert!((a.uv.x - b.uv.x).abs() < 0.07 && (a.uv.x - c.uv.x).abs() < 0.07);
    }
    m.recompute_smooth_normals().unwrap();
    m.build().unwrap();
}
#[test]
fn scatter_lies_in_source_triangles_and_repeats_bitwise() {
    let mesh = beam_between(Vec3::ZERO, Vec3::Y, 6., 6., Vec3::Y).unwrap();
    let run = |seed| {
        scatter_on_surface(
            &mesh,
            100,
            0.25,
            seed,
            ScatterFilter {
                min_normal_y: 0.95,
                max_normal_y: 1.,
            },
        )
        .unwrap()
    };
    let samples = run(12);
    assert_eq!(samples.len(), 100);
    assert_ne!(samples, run(13));
    let bits = |s: SurfaceSample| {
        s.position
            .to_array()
            .into_iter()
            .chain(s.normal.to_array())
            .chain(s.tangent.to_array())
            .chain(s.uv.to_array())
            .map(f32::to_bits)
            .collect::<Vec<_>>()
    };
    for (i, (&s, other)) in samples.iter().zip(run(12)).enumerate() {
        assert_eq!(bits(s), bits(other));
        assert_eq!(s.triangle_index, other.triangle_index);
        assert!(
            s.normal.y >= 0.95 && s.tangent.is_normalized() && s.normal.dot(s.tangent).abs() < 1e-5
        );
        assert!(
            samples[..i]
                .iter()
                .all(|prev| prev.position.distance(s.position) >= 0.25)
        );
        let [a, b, c] = corners(&mesh, &mesh.indices()[3 * s.triangle_index..]).map(|v| v.position);
        let n = (b - a).cross(c - a).normalize();
        assert!((s.position - a).dot(n).abs() < 1e-4);
        for (x, y) in [(a, b), (b, c), (c, a)] {
            assert!((y - x).cross(s.position - x).dot(n) >= -1e-5);
        }
    }
}
#[test]
fn scatter_weights_by_area_and_bounds_rejection() {
    let mut m = MeshBuilder3d::new();
    for size in [1., 3.] {
        let base = m.vertices().len() as u32;
        for uv in [Vec2::ZERO, Vec2::X, Vec2::Y] {
            m.push_vertex(uv.extend(0.) * size, Vec3::Z, uv, None)
                .unwrap();
        }
        m.push_triangle(base, base + 1, base + 2).unwrap();
    }
    let samples = scatter_on_surface(&m, 10000, 0., 42, ScatterFilter::default()).unwrap();
    assert!((850..1150).contains(&samples.iter().filter(|s| s.triangle_index == 0).count()));
    assert_eq!(
        scatter_on_surface(&m, 10, 100., 42, ScatterFilter::default())
            .unwrap()
            .len(),
        1
    );
}
#[test]
fn invalid_inputs_are_errors_before_allocation_or_mutation() {
    let mut m = MeshBuilder3d::new();
    assert!(matches!(
        m.push_grid(u32::MAX, 2, |_, _| (Vec3::ZERO, Vec3::Y, Vec2::ZERO)),
        Err(GeometryGenError::InvalidParameter(_))
    ));
    assert!(m.push_vertex(Vec3::NAN, Vec3::Z, Vec2::ZERO, None).is_err());
    assert!(m.push_triangle(0, 1, 2).is_err());
    assert!(m.build().is_err());
    assert!(beam_between(Vec3::ZERO, Vec3::ZERO, 1., 1., Vec3::Y).is_err());
    assert!(cylinder_between(Vec3::ZERO, Vec3::X, 1., 1., u32::MAX, true).is_err());
    assert!(parametric_grid(3, 3, true, true, |_, _| Vec3::ZERO).is_err());
    assert!(sweep_profile(&elbow(), &bend(), u32::MAX, true).is_err());
}

fn triangle(points: [Vec3; 3]) -> MeshBuilder3d {
    let mut m = MeshBuilder3d::new();
    for (p, uv) in points.into_iter().zip([Vec2::ZERO, Vec2::X, Vec2::Y]) {
        m.push_vertex(p, Vec3::Z, uv, None).unwrap();
    }
    m
}

#[test]
fn exact_collinearity_is_rejected_before_and_after_deformation() {
    let points = [-1., 2_f32.powi(-24), 2_f32.powi(-23)].map(|x| Vec3::new(x, 3. * x, 0.));
    assert!(triangle(points).push_triangle(0, 1, 2).is_err());
    let mut m = triangle([Vec3::ZERO, Vec3::X, Vec3::Y]);
    m.push_triangle(0, 1, 2).unwrap();
    assert!(
        deform_positions(
            &mut m,
            |_, _, uv| points[(uv.x + 2. * uv.y) as usize],
            false
        )
        .is_err()
    );
    assert_eq!(m.vertices()[0].position, Vec3::ZERO);
}

#[test]
fn scatter_bounds_local_cell_coordinates_before_hashing() {
    let origin = Vec3::splat(1e9);
    let mut m = triangle([origin, origin + Vec3::X * 4096., origin + Vec3::Y * 4096.]);
    m.push_triangle(0, 1, 2).unwrap();
    let run = |spacing| scatter_on_surface(&m, 128, spacing, 7, ScatterFilter::default());
    assert_eq!(run(1e-11).unwrap().len(), 128);
    assert!(matches!(
        run(1e-14),
        Err(GeometryGenError::InvalidParameter(_))
    ));
}

#[test]
fn mirrored_uvs_split_shared_corners_once() {
    let mut m = triangle([Vec3::ZERO, Vec3::X, Vec3::X + Vec3::Y]);
    m.push_vertex(Vec3::Y, Vec3::Z, Vec2::X, None).unwrap();
    m.push_quad(0, 1, 2, 3).unwrap();
    for _ in 0..2 {
        m.recompute_tangents().unwrap();
        assert_eq!(m.vertices().len(), 6);
    }
    let asset = m.clone().build().unwrap();
    let ts = asset.attributes().tangents.as_ref().unwrap();
    for (tri, sign) in m.indices().as_chunks::<3>().0.iter().zip([1., -1.]) {
        assert!(tri.iter().all(|&i| ts[i as usize].w == sign));
    }
}

#[test]
fn cylindrical_poles_use_each_unwrapped_sector_midpoint() {
    let mode = UvProjection::Cylindrical {
        center: Vec3::ZERO,
        axis: Vec3::Y,
        radius_scale: 2.,
        height_scale: 1.,
    };
    let profile = Profile2d::from_points([Vec2::X, Vec2::Y], false).unwrap();
    let mut cone = lathe_profile(&profile, 8).unwrap();
    uv_project(&mut cone, mode).unwrap();
    for tri in cone.indices().as_chunks::<3>().0 {
        let [a, b, p] = corners(&cone, tri);
        assert_eq!(p.position, Vec3::Y);
        assert!((a.uv.x - b.uv.x).abs() < 0.26);
        assert_eq!(p.uv.x, 0.5 * (a.uv.x + b.uv.x));
    }
    // A shared source pole must split even when both sectors are on one chart.
    let mut fan = triangle([Vec3::Z, Vec3::X, Vec3::Y]);
    fan.push_vertex(Vec3::NEG_Z, Vec3::Z, Vec2::ZERO, None)
        .unwrap();
    fan.push_triangle(0, 1, 2).unwrap();
    fan.push_triangle(1, 3, 2).unwrap();
    uv_project(&mut fan, mode).unwrap();
    assert_ne!(fan.indices()[2], fan.indices()[5]);
    for tri in fan.indices().as_chunks::<3>().0 {
        let [a, b, p] = corners(&fan, tri);
        assert_eq!(p.uv.x, 0.5 * (a.uv.x + b.uv.x));
    }
    let mut m = triangle([Vec3::ZERO, Vec3::Y, Vec3::X]);
    m.push_triangle(0, 1, 2).unwrap();
    let before = m.vertices().to_vec();
    assert!(uv_project(&mut m, mode).is_err());
    assert_eq!(m.vertices(), before);
}

#[test]
fn cylindrical_split_stitches_tangent_frames() {
    let mut m = MeshBuilder3d::new();
    // Use a shared ring and oblique normals so opposing chord derivatives
    // remain distinct after projection onto the tangent plane.
    for i in 0..8 {
        let (s, c) = ((i as f32 + 0.25) * TAU / 8.).sin_cos();
        for h in [0., 1.] {
            m.push_vertex(Vec3::new(c, h, s), Vec3::new(c, 0.4, s), Vec2::ZERO, None)
                .unwrap();
        }
    }
    for i in (0..16).step_by(2) {
        let next = (i + 2) % 16;
        m.push_quad(i, i + 1, next + 1, next).unwrap();
    }
    uv_project(
        &mut m,
        UvProjection::Cylindrical {
            center: Vec3::ZERO,
            axis: Vec3::Y,
            radius_scale: 1.,
            height_scale: 1.,
        },
    )
    .unwrap();
    m.recompute_tangents().unwrap();
    let mesh = m.build().unwrap();
    let t = mesh.attributes().tangents.as_ref().unwrap();
    let uv = mesh.attributes().tex_coords_0.as_ref().unwrap();
    let mut matches = 0;
    for (i, p) in mesh.positions().iter().enumerate() {
        for (j, q) in mesh.positions()[..i].iter().enumerate() {
            if p == q {
                matches += 1;
                assert!(((uv[i].x - uv[j].x).abs() - 1.).abs() < 1e-6);
                assert_eq!(t[i], t[j]);
            }
        }
    }
    assert_eq!(matches, 2);
}

#[test]
fn planar_origin_and_segment_differences_use_wide_arithmetic() {
    let mut m = MeshBuilder3d::new();
    for p in [Vec3::X, Vec3::Y, Vec3::ZERO] {
        m.push_vertex(p, Vec3::Z, Vec2::ZERO, None).unwrap();
    }
    m.push_triangle(0, 1, 2).unwrap();
    uv_project(
        &mut m,
        UvProjection::Planar {
            origin: Vec3::splat(33554432.),
            axis_u: Vec3::X - Vec3::Y,
            axis_v: Vec3::Z,
            scale: 1.,
        },
    )
    .unwrap();
    assert!((m.vertices()[0].uv.x - std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-6);
    for length in [1e-25, 1e-19, 2e38] {
        let p = Vec3::Z * length;
        let beam = beam_between(-p, p, 1., 1., Vec3::Y).unwrap();
        let ribbon = ribbon_along_points(&[-p, p], 0.5, None).unwrap();
        for m in [beam, ribbon] {
            assert!(m.vertices().iter().all(|v| v.normal.is_normalized()));
        }
    }
}

#[test]
fn profiles_keep_tiny_edges_and_a_finite_hairpin_bisector() {
    let line = Spline3d::try_catmull_rom(
        [Vec3::ZERO, Vec3::Z, Vec3::Z * 2.],
        Default::default(),
        false,
    )
    .unwrap();
    let hairpin = Profile2d::from_points([Vec2::ZERO, Vec2::X, Vec2::Y * 1e-19], false).unwrap();
    let mesh = sweep_profile(&hairpin, &line, 3, false).unwrap();
    assert_eq!(mesh.vertices()[1].normal, mesh.vertices()[0].normal);
    let tiny = Profile2d::from_points([Vec2::X, Vec2::new(1., 1e-25), Vec2::ONE], false).unwrap();
    for mesh in [
        lathe_profile(&tiny, 8).unwrap(),
        extrude_profile(&tiny, 1., false, false).unwrap(),
    ] {
        assert!(
            mesh.vertices()
                .iter()
                .all(|v| v.normal.is_normalized() && v.uv.is_finite())
        );
    }
}

#[test]
fn extrusion_preserves_winding_boundary_samples_and_polygon_errors() {
    let mut outline = [
        Vec2::ZERO,
        Vec2::X,
        Vec2::X * 2.,
        Vec2::new(2., 2.),
        Vec2::ONE,
        Vec2::Y,
    ];
    let mesh = extrude(&outline, 1.).unwrap();
    outline[1..].reverse();
    assert_eq!(mesh, extrude(&outline, 1.).unwrap());
    assert_eq!(mesh.indices().len(), (outline.len() - 1) * 12);
    assert!(matches!(
        extrude(&[Vec2::ZERO, Vec2::X, Vec2::X, Vec2::Y], 1.),
        Err(GeometryGenError::InvalidPolygon(_))
    ));
    for invalid in [
        [Vec2::ZERO, Vec2::ONE, Vec2::Y, Vec2::X],
        [Vec2::ZERO, Vec2::X * 2., Vec2::X, Vec2::Y],
    ] {
        assert!(matches!(
            extrude(&invalid, 1.),
            Err(GeometryGenError::SelfIntersectingPolygon)
        ));
    }
}

#[test]
fn cylindrical_and_planar_uv_projection_preserve_preexisting_seams() {
    let mut cyl = cylinder_between(Vec3::ZERO, Vec3::Y, 1., 1., 16, false).unwrap();
    uv_project(
        &mut cyl,
        UvProjection::Cylindrical {
            center: Vec3::ZERO,
            axis: Vec3::Y,
            radius_scale: 1.,
            height_scale: 1.,
        },
    )
    .unwrap();
    cyl.recompute_smooth_normals().unwrap();
    // Every coincident vertex pair along the original +X seam must share identical smooth normals.
    let verts = cyl.vertices();
    let mut seam_pairs = 0usize;
    for i in 0..verts.len() {
        for j in (i + 1)..verts.len() {
            if verts[i].position.distance_squared(verts[j].position) < 1e-10 {
                seam_pairs += 1;
                assert!(
                    verts[i].normal.dot(verts[j].normal) > 0.9999,
                    "preexisting seam lost continuity after cylindrical uv_project: {:?} vs {:?}",
                    verts[i].normal,
                    verts[j].normal
                );
            }
        }
    }
    assert!(seam_pairs >= 2);
}
