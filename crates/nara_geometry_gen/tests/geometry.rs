use nara_core::{Mat4, Vec2, Vec3, Vec4};
use nara_geometry_gen::*;
use nara_scene_data::spline::Spline3d;
use std::{
    collections::BTreeMap,
    f32::consts::{PI, TAU},
};

#[path = "geometry/operators.rs"]
mod operators;

fn corners(mesh: &MeshBuilder3d, tri: &[u32]) -> [Vertex3d; 3] {
    [0, 1, 2].map(|i| mesh.vertices()[tri[i] as usize])
}

// Weld only exact positional duplicates across UV seams and hard edges. A closed
// solid has one forward and one reverse use of every undirected edge.
fn solid(mesh: &MeshBuilder3d) -> (f32, f32) {
    let mut edges = BTreeMap::new();
    let mut area = 0.;
    let mut volume = 0.;
    for tri in mesh.indices().as_chunks::<3>().0 {
        let vs = corners(mesh, tri);
        let [a, b, c] = vs.map(|v| v.position);
        let cross = (b - a).cross(c - a);
        for v in vs {
            assert!(cross.dot(v.normal) > 0., "{vs:?}");
        }
        area += cross.as_dvec3().length() / 2.;
        volume += a.as_dvec3().dot(cross.as_dvec3()) / 6.;
        let key = |p: Vec3| p.to_array().map(|x| if x == 0. { 0 } else { x.to_bits() });
        for (p, q) in [(a, b), (b, c), (c, a)] {
            let (x, y) = (key(p), key(q));
            edges.entry((x.min(y), x.max(y))).or_insert([0, 0])[usize::from(x < y)] += 1;
        }
    }
    assert!(volume > 0.);
    assert!(edges.values().all(|&pair| pair == [1, 1]));
    let asset = mesh.clone().build().unwrap();
    let attrs = asset.attributes();
    for (v, t) in mesh.vertices().iter().zip(attrs.tangents.as_ref().unwrap()) {
        assert!(v.normal.dot(t.truncate()).abs() < 1e-4);
    }
    (area as f32, volume as f32)
}

#[test]
fn vertical_and_oblique_beams_have_exact_box_dimensions() {
    for end in [Vec3::Y * 5., Vec3::new(3., 4., 0.), Vec3::NEG_Y * 5.] {
        let mesh = beam_between(Vec3::ZERO, end, 2., 3., Vec3::Y).unwrap();
        let (area, volume) = solid(&mesh);
        assert!((area - 62.).abs() < 1e-4 && (volume - 30.).abs() < 1e-4);
        assert_eq!(mesh.vertices().len(), 24);
        for face in mesh.vertices().as_chunks::<4>().0 {
            assert_eq!(
                face.iter().map(|v| v.uv).collect::<Vec<_>>(),
                [Vec2::ZERO, Vec2::X, Vec2::ONE, Vec2::Y]
            );
        }
    }
}
#[test]
fn cylinder_frustum_and_pipe() {
    for r in [1., 0.4] {
        let end = Vec3::new(0., 3., 4.);
        let mesh = cylinder_between(Vec3::ZERO, end, 1., r, 64, true).unwrap();
        let (_, volume) = solid(&mesh);
        let expected = 32. * (TAU / 64.).sin() * 5. * (1. + r + r * r) / 3.;
        assert!((volume - expected).abs() < 1e-4);
        let open = cylinder_between(Vec3::ZERO, end, 1., r, 64, false).unwrap();
        assert_eq!(open.indices().len(), 64 * 6);
        assert!(
            open.vertices()
                .iter()
                .all(|v| (v.normal.dot(end.normalize()) - (1. - r).atan2(5.).sin()).abs() < 1e-5)
        );
    }
}
#[test]
fn parametric_sphere_has_exact_poles_and_analytic_normals() {
    let sphere = parametric_grid(96, 48, true, false, |u, v| {
        let (s, c) = (TAU * u).sin_cos();
        // Supply an exact pole at the far endpoint (sin(f32::PI) is nonzero).
        let (r, y) = if v == 1. {
            (0., -1.)
        } else {
            (PI * v).sin_cos()
        };
        Vec3::new(c * r, y, s * r)
    })
    .unwrap();
    assert_eq!(sphere.indices().len(), 96 * 47 * 6);
    assert!((solid(&sphere).0 - 4. * PI).abs() < 0.02);
    for v in sphere.vertices() {
        assert!(v.normal.dot(v.position) > 0.9999);
    }
}
#[test]
fn torus_wraps_both_axes() {
    let torus = parametric_grid(96, 64, true, true, |u, v| {
        let (s, c) = (TAU * u).sin_cos();
        let (y, r) = (TAU * v).sin_cos();
        Vec3::new(c * (2. + r), y, -s * (2. + r))
    })
    .unwrap();
    assert!((solid(&torus).0 / (8. * PI * PI) - 1.).abs() < 0.002);
    assert_seams(&torus, 97, 65, true, true);
    for v in torus.vertices() {
        let p = v.position;
        let radial = Vec3::new(p.x, 0., p.z).normalize();
        assert!(v.normal.dot(p - 2. * radial) > 0.9999);
        assert!(v.uv.min_element() >= 0. && v.uv.max_element() <= 1.);
    }
}

#[test]
fn long_thin_tube_is_not_a_pair_of_poles() {
    let tube = parametric_grid(1, 16, false, true, |u, v| {
        let (s, c) = (TAU * v).sin_cos();
        Vec3::new(c, 1_000_000. * u, s)
    })
    .unwrap();
    assert_eq!(tube.indices().len(), 16 * 6);
    for vertex in tube.vertices() {
        assert!(
            vertex
                .normal
                .dot(Vec3::new(vertex.position.x, 0., vertex.position.z))
                > 0.9999
        );
    }
}
fn elbow() -> Profile2d {
    Profile2d::from_points(
        [[0., 0.], [0., 3.], [1., 3.], [1., 1.], [3., 1.], [3., 0.]].map(Vec2::from_array),
        true,
    )
    .unwrap()
}
#[test]
fn concave_extrusion_and_individual_caps() {
    let p = elbow();
    assert_eq!(p.signed_area(), -5.);
    let mesh = extrude_profile(&p, 2., true, true).unwrap();
    assert_eq!(solid(&mesh), (34., 10.));
    for front in [true, false] {
        let open = extrude_profile(&p, 2., front, !front).unwrap();
        assert_eq!(open.indices().len(), 48);
        assert_eq!(
            open.vertices().last().unwrap().normal.z,
            if front { 1. } else { -1. }
        );
    }
}
#[test]
fn lathe_poles_and_reverse_order() {
    let mut points = [Vec2::ZERO, Vec2::X, Vec2::ONE, Vec2::Y];
    for _ in 0..2 {
        let p = Profile2d::from_points(points, false).unwrap();
        let m = lathe_profile(&p, 48).unwrap();
        assert!((solid(&m).1 - PI).abs() < 0.01);
        points.reverse();
    }
}
fn bend() -> Spline3d {
    Spline3d::try_catmull_rom(
        [
            [-3., 0., 0.],
            [-1.5, 1., 0.],
            [0., 0., 0.],
            [1.5, -1., 0.],
            [3., 0., 0.],
        ]
        .map(Vec3::from_array),
        Default::default(),
        false,
    )
    .unwrap()
}
#[test]
fn sweep_and_ribbon_transport_across_inflections() {
    let spline = bend();
    let profile = Profile2d::circle(0.08, 12).unwrap();
    let tube = sweep_profile(&profile, &spline, 97, true).unwrap();
    solid(&tube);
    let ribbon = ribbon_along_spline(&spline, 97, 0.08, Some(&|v| v * 0.3)).unwrap();
    for (mesh, stride) in [(&tube, 13), (&ribbon, 2)] {
        mesh.clone().build().unwrap();
        for i in 0..97 {
            let row = &mesh.vertices()[i * stride..(i + 1) * stride];
            let v = i as f32 / 96.;
            for (j, vertex) in row.iter().enumerate() {
                assert_eq!(vertex.uv.y, v);
                if i > 0 {
                    assert!(
                        vertex
                            .normal
                            .dot(mesh.vertices()[(i - 1) * stride + j].normal)
                            > 0.98
                    );
                }
            }
            let center = (row[0].position + row[stride / 2].position) * 0.5;
            assert!(center.distance(spline.sample_at_distance(v * spline.total_length())) < 1e-5);
        }
    }
}
#[test]
fn closed_sweep_matches_frames_at_seam() {
    let path = Spline3d::try_catmull_rom(
        [Vec3::X, Vec3::Z, Vec3::NEG_X, Vec3::NEG_Z],
        Default::default(),
        true,
    )
    .unwrap();
    assert!(matches!(
        ribbon_along_spline(&path, 64, 0.1, Some(&|v| v)),
        Err(GeometryGenError::InvalidParameter(
            "closed ribbon twist must match modulo TAU"
        ))
    ));
    let ribbon = ribbon_along_spline(&path, 64, 0.1, Some(&|v| v * TAU)).unwrap();
    for i in 0..2 {
        let a = ribbon.vertices()[i];
        let b = ribbon.vertices()[128 + i];
        let bits = |p: Vec3| p.to_array().map(f32::to_bits);
        assert_eq!(bits(a.position), bits(b.position));
        assert_eq!(bits(a.normal), bits(b.normal));
        assert_eq!(b.uv, a.uv + Vec2::Y);
    }
    assert_seams(&ribbon, 2, 65, false, true);
    let mesh = sweep_profile(&Profile2d::rect(Vec2::splat(0.1)).unwrap(), &path, 64, true).unwrap();
    solid(&mesh);
    assert_eq!(mesh.vertices().len(), 65 * 5);
    assert_seams(&mesh, 5, 65, true, true);
    for i in 0..5 {
        assert_eq!(mesh.vertices()[i].normal, mesh.vertices()[320 + i].normal);
    }
}
#[test]
fn polyline_uvs_use_distance_and_reject_reversals() {
    let mesh = ribbon_along_points(&[Vec3::ZERO, Vec3::X, Vec3::X * 4.], 0.2, None).unwrap();
    assert_eq!(mesh.vertices()[2].uv.y, 0.25);
    assert!(ribbon_along_points(&[Vec3::ZERO, Vec3::X, Vec3::ZERO], 0.1, None).is_err());
    assert!(ribbon_along_spline(&bend(), 10, 0.1, Some(&|_| f32::NAN)).is_err());
}

fn assert_seams(mesh: &MeshBuilder3d, w: usize, h: usize, wrap_u: bool, wrap_v: bool) {
    let asset = mesh.clone().build().unwrap();
    let ts = asset.attributes().tangents.as_ref().unwrap();
    let check = |a: usize, b: usize| {
        assert_eq!(mesh.vertices()[a].position, mesh.vertices()[b].position);
        assert_eq!(mesh.vertices()[a].normal, mesh.vertices()[b].normal);
        assert_eq!(ts[a], ts[b]);
    };
    if wrap_u {
        for y in 0..h {
            check(w * y, w * y + w - 1);
        }
    }
    if wrap_v {
        for x in 0..w {
            check(x, w * (h - 1) + x);
        }
    }
}

#[test]
fn coarse_frustum_and_lathe_have_continuous_tangent_frames() {
    let frustum = cylinder_between(Vec3::ZERO, Vec3::Y, 2., 1., 4, false).unwrap();
    assert_seams(&frustum, 5, 2, true, false);
    let profile = Profile2d::from_points([Vec2::new(2., 0.), Vec2::ONE], false).unwrap();
    assert_seams(&lathe_profile(&profile, 4).unwrap(), 2, 5, false, true);
}

#[test]
fn tiny_open_frustum_keeps_its_boundary_ring() {
    let mesh = parametric_grid(8, 1, true, false, |u, v| {
        let r = if v == 0. { 1e-7 } else { 1. };
        let (s, c) = (TAU * u).sin_cos();
        Vec3::new(c * r, v, s * r)
    })
    .unwrap();
    assert_eq!(mesh.indices().len(), 48);
    assert_eq!(mesh.vertices().len(), 18);
    assert!(
        mesh.vertices()[0]
            .position
            .distance(mesh.vertices()[4].position)
            > 1e-7
    );
}

#[test]
fn twisted_ribbon_normals_follow_each_edge() {
    let mesh = ribbon_along_points(
        &[Vec3::ZERO, Vec3::Z, Vec3::Z * 2.],
        1.,
        Some(&|v| v * PI * 0.5),
    )
    .unwrap();
    let v = mesh.vertices();
    for j in 0..2 {
        let n = v[2 + j].normal;
        assert!(n.dot(v[4 + j].position - v[j].position).abs() < 1e-5);
        assert!(n.dot(v[3].position - v[2].position).abs() < 1e-5);
        assert!(n.z.abs() > 0.5);
    }
    assert!(v[2].normal.z * v[3].normal.z < 0.);
}
