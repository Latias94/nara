use std::collections::BTreeMap;

use nara_asset::model::{MeshAsset, MeshTopology};
use nara_core::{Vec2, Vec3};
use nara_render_3d::geometry::{GeometryGenError, extrude, lathe, tube_along_spline};
use nara_scene::spline::{BezierKnot3d, CatmullRomKind, Spline3d};

const EPSILON: f32 = 2e-5;

fn scalars_match(actual: f32, expected: f32) {
    assert!(
        (actual - expected).abs() <= EPSILON,
        "{actual} != {expected}"
    );
}

fn assert_mesh_frames(mesh: &MeshAsset) {
    assert_eq!(mesh.topology(), MeshTopology::TriangleList);
    let positions = mesh.positions();
    let attributes = mesh.attributes();
    let normals = attributes.normals.as_ref().unwrap();
    let tangents = attributes.tangents.as_ref().unwrap();
    let uvs = attributes.tex_coords_0.as_ref().unwrap();
    for ((normal, tangent), uv) in normals.iter().zip(tangents).zip(uvs) {
        scalars_match(normal.length_squared(), 1.0);
        scalars_match(tangent.truncate().length_squared(), 1.0);
        scalars_match(normal.dot(tangent.truncate()), 0.0);
        assert_eq!(tangent.w, 1.0);
        assert!(uv.cmpge(Vec2::ZERO).all() && uv.cmple(Vec2::ONE).all());
    }
    let indices: Vec<_> = mesh.indices().iter().map(|index| index as usize).collect();
    for &[first, second, third] in indices.as_chunks::<3>().0 {
        let edge1 = positions[second].as_dvec3() - positions[first].as_dvec3();
        let edge2 = positions[third].as_dvec3() - positions[first].as_dvec3();
        let uv1 = uvs[second] - uvs[first];
        let uv2 = uvs[third] - uvs[first];
        assert!(
            edge1
                .cross(edge2)
                .dot((normals[first] + normals[second] + normals[third]).as_dvec3())
                > 0.0
        );
        let uv_area = f64::from(uv1.perp_dot(uv2));
        assert!(uv_area > 0.0);
        let along_u = (edge1 * f64::from(uv2.y) - edge2 * f64::from(uv1.y)) / uv_area;
        let along_v = (edge2 * f64::from(uv1.x) - edge1 * f64::from(uv2.x)) / uv_area;
        for corner in [first, second, third] {
            let tangent = tangents[corner].truncate();
            let bitangent = normals[corner].cross(tangent);
            assert!(tangent.as_dvec3().dot(along_u) > 0.0);
            assert!(bitangent.as_dvec3().dot(along_v) > 0.0);
        }
    }
}

fn assert_welded_mesh_closed(mesh: &MeshAsset) {
    let mut positions = BTreeMap::new();
    let welded: Vec<_> = mesh
        .positions()
        .iter()
        .map(|position| {
            let key = position
                .to_array()
                .map(|value| if value == 0.0 { 0 } else { value.to_bits() });
            let next = positions.len();
            *positions.entry(key).or_insert(next)
        })
        .collect();
    let indices: Vec<_> = mesh
        .indices()
        .iter()
        .map(|index| welded[index as usize])
        .collect();
    let mut edges = BTreeMap::<_, (usize, usize)>::new();
    for &[first, second, third] in indices.as_chunks::<3>().0 {
        for (from, to) in [(first, second), (second, third), (third, first)] {
            assert_ne!(from, to);
            if from < to {
                edges.entry((from, to)).or_default().0 += 1;
            } else {
                edges.entry((to, from)).or_default().1 += 1;
            }
        }
    }
    assert!(edges.values().all(|&counts| counts == (1, 1)));
}

fn assert_ring_wrap(mesh: &MeshAsset, first: usize, last: usize) {
    let attributes = mesh.attributes();
    let normals = attributes.normals.as_ref().unwrap();
    let tangents = attributes.tangents.as_ref().unwrap();
    let uvs = attributes.tex_coords_0.as_ref().unwrap();
    assert_eq!(mesh.positions()[first], mesh.positions()[last]);
    assert_eq!(normals[first], normals[last]);
    assert_eq!(tangents[first], tangents[last]);
    assert_eq!(uvs[first], Vec2::new(0.0, uvs[last].y));
    assert_eq!(uvs[last].x, 1.0);
}

fn uneven_straight_spline() -> Spline3d {
    Spline3d::try_bezier(
        [
            BezierKnot3d {
                position: Vec3::ZERO,
                handle_in: Vec3::ZERO,
                handle_out: Vec3::X * 0.1,
            },
            BezierKnot3d {
                position: Vec3::X * 6.0,
                handle_in: Vec3::X,
                handle_out: Vec3::X * 6.0,
            },
        ],
        false,
    )
    .unwrap()
}

fn nonplanar_loop() -> Spline3d {
    Spline3d::try_catmull_rom(
        [
            Vec3::new(4.0, 0.0, 0.0),
            Vec3::new(1.0, 1.0, 3.0),
            Vec3::new(-3.0, -0.5, 2.0),
            Vec3::new(-4.0, 0.0, -1.0),
            Vec3::new(-1.0, 1.5, -3.0),
            Vec3::new(3.0, -1.0, -2.0),
        ],
        CatmullRomKind::Centripetal,
        true,
    )
    .unwrap()
}

#[test]
fn open_tube_samples_arc_length_and_builds_flat_uv_mapped_caps() {
    let spline = uneven_straight_spline();
    assert!(spline.sample_position(0.5).x < 2.0);
    let (rows, sectors) = (4, 8);
    let width = sectors + 1;
    let side_count = (rows + 1) * width;
    let open = tube_along_spline(&spline, 0.5, rows as u32, sectors as u32, false).unwrap();
    let capped = tube_along_spline(&spline, 0.5, rows as u32, sectors as u32, true).unwrap();
    assert_eq!(open.positions().len(), side_count);
    assert_eq!(capped.positions().len(), side_count + 2 * width);
    assert_eq!(open.indices().len(), rows * sectors * 6);
    assert_eq!(
        capped.indices().len(),
        open.indices().len() + 2 * sectors * 3
    );
    assert_eq!(open.positions(), &capped.positions()[..side_count]);
    assert!(
        capped
            .bounds()
            .min()
            .abs_diff_eq(Vec3::new(0.0, -0.5, -0.5), EPSILON)
    );
    assert!(
        capped
            .bounds()
            .max()
            .abs_diff_eq(Vec3::new(6.0, 0.5, 0.5), EPSILON)
    );
    let attributes = capped.attributes();
    let normals = attributes.normals.as_ref().unwrap();
    let uvs = attributes.tex_coords_0.as_ref().unwrap();
    for (row, ring) in open.positions().chunks_exact(width).enumerate() {
        let along = row as f32 / rows as f32;
        for (col, &point) in ring.iter().enumerate() {
            scalars_match(point.x, along * 6.0);
            scalars_match(Vec2::new(point.y, point.z).length(), 0.5);
            assert_eq!(uvs[row * width + col].y, along);
        }
        assert_ring_wrap(&capped, row * width, row * width + sectors);
    }
    for (offset, ring, sign, center_x) in [(0, 0, -1.0, 0.0), (width, rows * width, 1.0, 6.0)] {
        let cap = side_count + offset;
        assert!(
            normals[cap..cap + width]
                .iter()
                .all(|&normal| normal == sign * Vec3::X)
        );
        assert_eq!(capped.positions()[cap], Vec3::X * center_x);
        assert_eq!(uvs[cap], Vec2::splat(0.5));
        for (col, &point) in capped.positions()[cap + 1..cap + width].iter().enumerate() {
            assert_eq!(point, open.positions()[ring + col]);
            let expected = Vec2::new(point.y, sign * point.z) + Vec2::splat(0.5);
            assert!(uvs[cap + 1 + col].abs_diff_eq(expected, EPSILON));
        }
    }
    assert_mesh_frames(&open);
    assert_mesh_frames(&capped);
    assert_welded_mesh_closed(&capped);
}

#[test]
fn closed_tube_preserves_the_transported_frame_across_both_seams() {
    let spline = nonplanar_loop();
    let (rows, sectors) = (64, 8);
    let width = sectors + 1;
    let mesh = tube_along_spline(&spline, 0.2, rows as u32, sectors as u32, true).unwrap();
    assert_eq!(
        mesh,
        tube_along_spline(&spline, 0.2, rows as u32, sectors as u32, false).unwrap()
    );
    assert_eq!(mesh.positions().len(), (rows + 1) * width);
    assert_eq!(mesh.indices().len(), rows * sectors * 6);
    let attributes = mesh.attributes();
    let normals = attributes.normals.as_ref().unwrap();
    let tangents = attributes.tangents.as_ref().unwrap();
    let uvs = attributes.tex_coords_0.as_ref().unwrap();
    let seam = rows * width;
    assert_eq!(mesh.positions()[..width], mesh.positions()[seam..]);
    assert_eq!(normals[..width], normals[seam..]);
    assert_eq!(tangents[..width], tangents[seam..]);
    assert!(uvs[..width].iter().all(|uv| uv.y == 0.0));
    assert!(uvs[seam..].iter().all(|uv| uv.y == 1.0));
    for row in 0..=rows {
        let along = row as f32 / rows as f32;
        let frame = spline.sample_frame(spline.distance_to_t(along * spline.total_length()));
        let first = row * width;
        assert!(normals[first].abs_diff_eq(frame.normal, EPSILON));
        assert!(
            tangents[first]
                .truncate()
                .abs_diff_eq(frame.binormal, EPSILON)
        );
        assert!(mesh.positions()[first].abs_diff_eq(frame.position + 0.2 * frame.normal, EPSILON));
        assert_ring_wrap(&mesh, first, first + sectors);
    }
    assert!(normals[seam - width].dot(normals[0]) > 0.95);
    assert_mesh_frames(&mesh);
    assert_welded_mesh_closed(&mesh);
}

#[test]
fn tube_reports_invalid_dimensions_segments_and_unrepresentable_geometry() {
    let spline = uneven_straight_spline();
    for radius in [0.0, -1.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        assert!(matches!(
            tube_along_spline(&spline, radius, 1, 3, false),
            Err(GeometryGenError::InvalidDimension("radius"))
        ));
    }
    for (length, radial, minimum) in [(0, 3, 1), (1, 2, 3)] {
        assert!(
            matches!(tube_along_spline(&spline, 1.0, length, radial, false), Err(GeometryGenError::TooFewSegments(_, value)) if value == minimum)
        );
    }
    assert!(matches!(
        tube_along_spline(&nonplanar_loop(), 0.2, 2, 8, false),
        Err(GeometryGenError::TooFewSegments(_, 3))
    ));
    assert!(matches!(
        tube_along_spline(&spline, 1.0, u32::MAX, u32::MAX, true),
        Err(GeometryGenError::TessellationLimit)
    ));

    let translated = Spline3d::try_catmull_rom(
        [Vec3::splat(100_000.0), Vec3::splat(100_000.0) + Vec3::X],
        CatmullRomKind::Centripetal,
        false,
    )
    .unwrap();
    assert!(matches!(
        tube_along_spline(&translated, 0.001, 1, 3, false),
        Err(GeometryGenError::DegenerateTriangle(_))
    ));
    assert_mesh_frames(&tube_along_spline(&spline, 0.25, 1, 3, true).unwrap());
}

#[test]
fn lathe_has_smooth_outward_frames_and_arc_length_uvs_for_either_profile_order() {
    let mut profile = [
        Vec2::new(1.0, 0.0),
        Vec2::new(1.0, 2.0),
        Vec2::new(2.0, 3.0),
    ];
    let sectors = 16;
    let width = sectors + 1;
    let forward = lathe(&profile, sectors as u32).unwrap();
    profile.reverse();
    let reverse = lathe(&profile, sectors as u32).unwrap();
    assert_eq!(forward.indices().len(), 2 * sectors * 6);
    assert_eq!(forward.bounds(), reverse.bounds());
    assert!(
        forward
            .bounds()
            .min()
            .abs_diff_eq(Vec3::new(-2.0, 0.0, -2.0), EPSILON)
    );
    assert!(
        forward
            .bounds()
            .max()
            .abs_diff_eq(Vec3::new(2.0, 3.0, 2.0), EPSILON)
    );
    let forward_normals = forward.attributes().normals.as_ref().unwrap();
    let reverse_normals = reverse.attributes().normals.as_ref().unwrap();
    let expected = (Vec3::X + Vec3::new(1.0, -1.0, 0.0).normalize()).normalize();
    assert!(forward_normals[width].abs_diff_eq(expected, EPSILON));
    for (mesh, middle_v) in [(&forward, 2.0), (&reverse, 2.0_f32.sqrt())] {
        let uvs = mesh.attributes().tex_coords_0.as_ref().unwrap();
        scalars_match(uvs[width].y, middle_v / (2.0 + 2.0_f32.sqrt()));
        assert_eq!(uvs[0].y, 0.0);
        assert_eq!(uvs[2 * width].y, 1.0);
        for row in 0..3 {
            assert_ring_wrap(mesh, row * width, row * width + sectors);
        }
        assert_mesh_frames(mesh);
    }
    for row in 0..3 {
        assert_eq!(
            forward.positions()[row * width],
            reverse.positions()[(2 - row) * width]
        );
        assert!(
            forward_normals[row * width].abs_diff_eq(reverse_normals[(2 - row) * width], EPSILON)
        );
    }
}

#[test]
fn lathe_poles_close_the_surface_with_one_triangle_per_sector() {
    let mut profile = [Vec2::ZERO, Vec2::X, Vec2::ONE, Vec2::Y];
    let sectors = 16;
    let width = sectors + 1;
    for _ in 0..2 {
        let mesh = lathe(&profile, sectors as u32).unwrap();
        assert_eq!(mesh.indices().len(), 4 * sectors * 3);
        let normals = mesh.attributes().normals.as_ref().unwrap();
        let start_normal = if profile[0].y == 0.0 {
            Vec3::NEG_Y
        } else {
            Vec3::Y
        };
        let uvs = mesh.attributes().tex_coords_0.as_ref().unwrap();
        for (start, row, expected_normal) in [
            (0, 0, start_normal),
            (sectors + 2 * width, 3, -start_normal),
        ] {
            for col in 0..sectors {
                assert_eq!(normals[start + col], expected_normal);
                assert_eq!(mesh.positions()[start + col], Vec3::Y * profile[row].y);
                assert_eq!(uvs[start + col].x, (col as f32 + 0.5) / sectors as f32);
            }
        }
        for start in [sectors, sectors + width] {
            assert_ring_wrap(&mesh, start, start + sectors);
        }
        assert_mesh_frames(&mesh);
        assert_welded_mesh_closed(&mesh);
        profile.reverse();
    }
}

#[test]
fn lathe_handles_axis_only_spans_and_profile_coordinates_at_large_scale() {
    let flat_disk = lathe(&[Vec2::ZERO, Vec2::X], 8).unwrap();
    assert_eq!(flat_disk.indices().len(), 8 * 3);
    assert_mesh_frames(&flat_disk);
    let axis_start = lathe(&[Vec2::ZERO, Vec2::Y, Vec2::ONE, Vec2::new(0.0, 2.0)], 8).unwrap();
    assert_eq!(axis_start.indices().len(), 2 * 8 * 3);
    assert_eq!(
        axis_start.attributes().normals.as_ref().unwrap()[0],
        Vec3::NEG_Y
    );
    assert_eq!(axis_start.bounds().min().y, 1.0);
    assert_mesh_frames(&axis_start);
    assert_welded_mesh_closed(&axis_start);

    let wide = lathe(&[Vec2::new(1.0, -f32::MAX), Vec2::new(1.0, f32::MAX)], 8).unwrap();
    assert_eq!(wide.bounds().min().y, -f32::MAX);
    assert_eq!(wide.bounds().max().y, f32::MAX);
    assert_eq!(wide.attributes().tex_coords_0.as_ref().unwrap()[9].y, 1.0);
    assert_mesh_frames(&wide);
}

#[test]
fn lathe_three_sector_pole_fans_have_positive_tangent_frames_in_both_orders() {
    for profile in [[Vec2::ZERO, Vec2::X], [Vec2::X, Vec2::ZERO]] {
        let mesh = lathe(&profile, 3).unwrap();
        assert_eq!(mesh.indices().len(), 9);
        assert_mesh_frames(&mesh);
    }
}

#[test]
fn lathe_reserves_uv_space_for_a_short_final_ring() {
    let profile = [
        Vec2::new(1.0, 0.0),
        Vec2::new(1.0, 1_000_000.0),
        Vec2::new(1.01, 1_000_000.0),
    ];
    let mesh = lathe(&profile, 8).unwrap();
    let uvs = mesh.attributes().tex_coords_0.as_ref().unwrap();
    assert!(uvs[0].y < uvs[9].y && uvs[9].y < uvs[18].y);
    assert_eq!(uvs[18].y, 1.0);
    assert_mesh_frames(&mesh);
}

#[test]
fn lathe_reuses_smooth_normals_at_a_closed_profile_seam() {
    let profile = [
        Vec2::X,
        Vec2::new(2.0, -1.0),
        Vec2::new(3.0, 0.0),
        Vec2::new(2.0, 1.0),
        Vec2::X,
    ];
    let mesh = lathe(&profile, 16).unwrap();
    let normals = mesh.attributes().normals.as_ref().unwrap();
    let uvs = mesh.attributes().tex_coords_0.as_ref().unwrap();
    assert_eq!(normals[0], Vec3::NEG_X);
    assert_eq!(normals[..17], normals[68..]);
    assert_eq!(mesh.positions()[..17], mesh.positions()[68..]);
    assert_eq!(uvs[0].y, 0.0);
    assert_eq!(uvs[68].y, 1.0);
    assert_mesh_frames(&mesh);
    assert_welded_mesh_closed(&mesh);
}

#[test]
fn lathe_rejects_invalid_profiles_and_unbounded_tessellation() {
    let valid = [Vec2::X, Vec2::ONE];
    assert!(matches!(
        lathe(&valid, 2),
        Err(GeometryGenError::TooFewSegments(_, 3))
    ));
    assert!(matches!(
        lathe(&valid, u32::MAX),
        Err(GeometryGenError::TessellationLimit)
    ));
    for profile in [
        &[][..],
        &[Vec2::X],
        &[Vec2::ZERO, Vec2::Y],
        &[Vec2::ZERO, Vec2::NEG_X],
        &[Vec2::X, Vec2::X],
        &[Vec2::X, Vec2::new(1.0, f32::NAN)],
        &[Vec2::X, Vec2::new(f32::INFINITY, 1.0)],
        &[Vec2::X, Vec2::ONE, Vec2::X],
    ] {
        assert!(matches!(
            lathe(profile, 8),
            Err(GeometryGenError::InvalidProfile(_))
        ));
    }
}

#[test]
fn extrusion_triangulates_concave_caps_and_assigns_sharp_sides_and_uvs() {
    let outline = [
        Vec2::ZERO,
        Vec2::new(3.0, 0.0),
        Vec2::new(3.0, 1.0),
        Vec2::ONE,
        Vec2::new(1.0, 3.0),
        Vec2::new(0.0, 3.0),
    ];
    let mesh = extrude(&outline, 4.0).unwrap();
    let mut clockwise = outline;
    clockwise[1..].reverse();
    assert_eq!(mesh, extrude(&clockwise, 4.0).unwrap());
    assert_eq!(mesh.positions().len(), outline.len() * 6);
    assert_eq!(mesh.indices().len(), (outline.len() - 1) * 12);
    assert_eq!(mesh.bounds().min(), Vec3::new(0.0, 0.0, -2.0));
    assert_eq!(mesh.bounds().max(), Vec3::new(3.0, 3.0, 2.0));
    let attributes = mesh.attributes();
    let normals = attributes.normals.as_ref().unwrap();
    let uvs = attributes.tex_coords_0.as_ref().unwrap();
    for (i, &point) in outline.iter().enumerate() {
        assert_eq!(normals[i], Vec3::Z);
        assert_eq!(normals[outline.len() + i], Vec3::NEG_Z);
        assert_eq!(uvs[i], point / 3.0);
        assert_eq!(
            uvs[outline.len() + i],
            Vec2::new(point.x / 3.0, 1.0 - point.y / 3.0)
        );
    }
    let mut cap_area = [0.0, 0.0];
    let indices: Vec<_> = mesh.indices().iter().map(|index| index as usize).collect();
    for &[a, b, c] in indices.as_chunks::<3>().0 {
        let [a, b, c] = [a, b, c].map(|index| mesh.positions()[index]);
        if a.z == b.z && a.z == c.z {
            let center = (a + b + c) / 3.0;
            assert!(center.x <= 1.0 || center.y <= 1.0);
            cap_area[usize::from(a.z < 0.0)] += (b - a).cross(c - a).length() * 0.5;
        }
    }
    assert_eq!(cap_area, [5.0, 5.0]);
    let mut distance = 0.0;
    for (i, &a) in outline.iter().enumerate() {
        let b = outline[(i + 1) % outline.len()];
        let edge = b - a;
        let normal = Vec3::new(edge.y, -edge.x, 0.0).normalize();
        let start = 2 * outline.len() + 4 * i;
        assert!(normals[start..start + 4].iter().all(|&n| n == normal));
        assert_eq!(uvs[start], Vec2::new(distance / 12.0, 0.0));
        distance += edge.length();
        assert_eq!(uvs[start + 3], Vec2::new(distance / 12.0, 1.0));
    }
    assert_mesh_frames(&mesh);
    assert_welded_mesh_closed(&mesh);
}

#[test]
fn extrusion_preserves_collinear_boundary_vertices_and_accepts_closing_point() {
    for outline in [
        &[Vec2::ZERO, Vec2::X, Vec2::Y][..],
        &[Vec2::ZERO, Vec2::X, Vec2::ONE, Vec2::Y],
        &[
            Vec2::ZERO,
            Vec2::X,
            Vec2::X * 2.0,
            Vec2::new(2.0, 1.0),
            Vec2::ONE,
            Vec2::Y,
        ],
    ] {
        let mesh = extrude(outline, 1.0).unwrap();
        let mut closed_outline = outline.to_vec();
        closed_outline.push(outline[0]);
        assert_eq!(mesh, extrude(&closed_outline, 1.0).unwrap());
        assert_eq!(mesh.indices().len(), (outline.len() - 1) * 12);
        assert_mesh_frames(&mesh);
        assert_welded_mesh_closed(&mesh);
    }
}

#[test]
fn extrusion_triangulates_a_forty_thousand_vertex_rectangle_quickly() {
    use std::time::{Duration, Instant};

    let mut outline: Vec<_> = (0..39_998).map(|x| Vec2::new(x as f32, 0.0)).collect();
    outline.extend([Vec2::new(39_997.0, 1.0), Vec2::Y]);
    let start = Instant::now();
    let mesh = extrude(&outline, 1.0).unwrap();
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_secs(2),
        "extrusion took {elapsed:?}"
    );
    assert_eq!(mesh.positions().len(), 6 * outline.len());
    assert_eq!(mesh.indices().len(), 12 * (outline.len() - 1));
}

#[test]
fn extrusion_keeps_subdivisions_on_every_convex_side_and_avoids_collinear_chords() {
    let mut square = Vec::new();
    for (corner, direction) in [
        (Vec2::ZERO, Vec2::X),
        (Vec2::X, Vec2::Y),
        (Vec2::ONE, Vec2::NEG_X),
        (Vec2::Y, Vec2::NEG_Y),
    ] {
        square.extend((0..32).map(|step| corner + (step as f32 / 32.0) * direction));
    }
    let triangle = [Vec2::Y, Vec2::ZERO, Vec2::X, Vec2::X * 2.0, Vec2::X * 3.0];
    for outline in [&square[..], &triangle] {
        let mesh = extrude(outline, 1.0).unwrap();
        assert_eq!(mesh.indices().len(), 12 * (outline.len() - 1));
        assert_mesh_frames(&mesh);
        assert_welded_mesh_closed(&mesh);
    }
}

#[test]
fn extrusion_bounds_ear_checks_for_a_deeply_concave_comb() {
    let width = 4_000;
    let mut outline = vec![Vec2::ZERO, Vec2::new(width as f32, 0.0)];
    outline.extend(
        (0..=width)
            .rev()
            .map(|x| Vec2::new(x as f32, 2.0 + (x % 2) as f32)),
    );
    assert!(matches!(
        extrude(&outline, 1.0),
        Err(GeometryGenError::TessellationLimit)
    ));
}

#[test]
fn extrusion_reserves_uv_space_for_a_short_final_side() {
    let outline = [
        Vec2::ZERO,
        Vec2::new(1_000_000.0, 0.0),
        Vec2::new(1_000_000.0, 1.0),
        Vec2::Y,
        Vec2::new(0.0, 0.01),
    ];
    let mesh = extrude(&outline, 1.0).unwrap();
    let uvs = mesh.attributes().tex_coords_0.as_ref().unwrap();
    for side in uvs[2 * outline.len()..].as_chunks::<4>().0.iter() {
        assert!(side[0].x < side[1].x);
    }
    assert_eq!(uvs.last().unwrap().x, 1.0);
    assert_mesh_frames(&mesh);
}

#[test]
fn extrusion_resolves_near_collinear_turns_across_large_coordinate_differences() {
    let high = (1_u64 << 60) as f32;
    let outline = [Vec2::splat(high), Vec2::ZERO, Vec2::Y];
    let mesh = extrude(&outline, 1.0).unwrap();
    assert_eq!(mesh.indices().len(), 24);
    assert_welded_mesh_closed(&mesh);

    let [a, b, c] =
        [0, 1, 2].map(|i| mesh.positions()[mesh.indices().iter().nth(i).unwrap() as usize]);
    let [a, b, c] = [a, b, c].map(|point| point.as_dvec3());
    let area = (b - a).cross(c - a).z;
    assert_eq!(area, f64::from(high));
}

#[test]
fn extrusion_keeps_valid_frames_when_f32_area_would_underflow_or_overflow() {
    for scale in [1e-30, 1e30] {
        let outline = [
            Vec2::ZERO,
            scale * Vec2::X,
            scale * Vec2::ONE,
            scale * Vec2::Y,
        ];
        let mesh = extrude(&outline, scale).unwrap();
        assert_eq!(mesh.bounds().min(), Vec3::new(0.0, 0.0, -scale * 0.5));
        assert_eq!(mesh.bounds().max(), Vec3::new(scale, scale, scale * 0.5));
        assert_mesh_frames(&mesh);
        assert_welded_mesh_closed(&mesh);
    }
}

#[test]
fn extrusion_rejects_self_intersections_contacts_and_retraced_edges() {
    for invalid in [
        &[Vec2::ZERO, Vec2::ONE, Vec2::Y, Vec2::X][..],
        &[Vec2::ZERO, Vec2::ONE, Vec2::Y, Vec2::new(2.0, 0.0)],
        &[
            Vec2::ZERO,
            Vec2::new(2.0, 0.0),
            Vec2::splat(2.0),
            Vec2::X,
            Vec2::new(0.0, 2.0),
        ],
        &[Vec2::ZERO, Vec2::new(2.0, 0.0), Vec2::X, Vec2::ONE, Vec2::Y],
        &[
            Vec2::ZERO,
            Vec2::new(3.0, 0.0),
            Vec2::new(3.0, 1.0),
            Vec2::new(2.0, 0.0),
            Vec2::X,
            Vec2::Y,
        ],
    ] {
        assert!(matches!(
            extrude(invalid, 2.0),
            Err(GeometryGenError::SelfIntersectingPolygon)
        ));
    }
    // Each local turn of this pentagram is positive even though the outline crosses itself.
    let star = [0, 2, 4, 1, 3].map(|i| Vec2::from_angle(i as f32 * std::f32::consts::TAU / 5.0));
    assert!(matches!(
        extrude(&star, 1.0),
        Err(GeometryGenError::SelfIntersectingPolygon)
    ));
}

#[test]
fn extrusion_rejects_invalid_dimensions_and_bounds_work_before_triangulation() {
    let valid = [Vec2::ZERO, Vec2::X, Vec2::Y];
    for depth in [
        0.0,
        -1.0,
        f32::NAN,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::from_bits(1),
    ] {
        assert!(matches!(
            extrude(&valid, depth),
            Err(GeometryGenError::InvalidDimension("extrusion depth"))
        ));
    }
    for outline in [
        &valid[..2],
        &[Vec2::ZERO, Vec2::X, Vec2::X, Vec2::Y],
        &[Vec2::ZERO, Vec2::X, 2.0 * Vec2::X],
        &[Vec2::ZERO, Vec2::X, Vec2::new(f32::NAN, 1.0)],
        &[Vec2::ZERO, Vec2::X, Vec2::new(1.0, f32::INFINITY)],
    ] {
        assert!(matches!(
            extrude(outline, 2.0),
            Err(GeometryGenError::InvalidPolygon(_))
        ));
    }
    let mut oversized = vec![Vec2::X; 262_144 / 6 + 1];
    oversized[0] = Vec2::ZERO;
    assert!(matches!(
        extrude(&oversized, 2.0),
        Err(GeometryGenError::TessellationLimit)
    ));
}

#[cfg(not(target_family = "wasm"))]
#[test]
#[ignore = "requires a native Vulkan adapter"]
fn vulkan_renders_all_procedural_meshes() {
    use std::time::Duration;

    use nara_app::App;
    use nara_asset::AssetPlugin;
    use nara_core::Color;
    use nara_render_3d::{Camera, CameraProjection, Mesh3d, Render3dCorePlugin, StandardMaterial};
    use nara_render_core::{
        Extent2d, RenderFrameTarget, RenderPlugin, RenderTarget,
        gpu::{post_process::HdrSettings, wgpu},
    };
    use nara_render_host::{OffscreenRunner, OffscreenRunnerConfig};
    use nara_scene::spatial::{SpatialPlugin, Transform};

    let gpu = OffscreenRunner::request_gpu(
        Some(if cfg!(target_os = "macos") {
            wgpu::Backends::METAL
        } else {
            wgpu::Backends::VULKAN
        }),
        None,
    )
    .unwrap();
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        SpatialPlugin,
        RenderPlugin::default(),
        Render3dCorePlugin,
    ))
    .unwrap();
    let extent = Extent2d::new(192, 72).unwrap();
    let config = OffscreenRunnerConfig {
        warmup_frames: 2,
        assert_zero_steady_allocations: true,
        ..Default::default()
    };
    let mut builder = OffscreenRunner::builder(gpu, app, extent, config).unwrap();
    let image = builder.primary_image();
    let world = builder.app_mut().world_mut().unwrap();
    world.spawn((
        HdrSettings::linear(),
        Camera {
            target: RenderTarget::Image(image.image()),
            projection: CameraProjection::Orthographic {
                zoom: 1.0,
                height: 2.0,
                near: 0.1,
                far: 10.0,
            },
            ..Camera::pbr_3d()
        },
        Transform::from_translation(4.0 * Vec3::Z),
    ));
    let spline = Spline3d::try_catmull_rom(
        [
            Vec3::new(-0.44, -0.32, 0.0),
            Vec3::new(0.0, 0.35, 0.1),
            Vec3::new(0.44, -0.32, 0.2),
        ],
        CatmullRomKind::Centripetal,
        false,
    )
    .unwrap();
    let [tube, turned, plate] = [
        tube_along_spline(&spline, 0.11, 24, 12, true).unwrap(),
        lathe(
            &[
                Vec2::new(0.0, -0.55),
                Vec2::new(0.44, -0.31),
                Vec2::new(0.28, 0.2),
                Vec2::new(0.4, 0.43),
                Vec2::new(0.0, 0.54),
            ],
            36,
        )
        .unwrap(),
        extrude(
            &[
                Vec2::new(-0.45, -0.47),
                Vec2::new(0.45, -0.47),
                Vec2::new(0.45, -0.14),
                Vec2::new(-0.08, -0.14),
                Vec2::new(-0.08, 0.47),
                Vec2::new(-0.45, 0.47),
            ],
            0.24,
        )
        .unwrap(),
    ];
    for (mesh, x, color) in [
        (tube, -1.65, Color::rgb(1.0, 0.10, 0.07)),
        (turned, 0.0, Color::rgb(0.06, 1.0, 0.10)),
        (plate, 1.65, Color::rgb(0.06, 0.10, 1.0)),
    ] {
        world.spawn((
            Mesh3d::from_mesh(mesh),
            StandardMaterial::unlit(color),
            Transform::from_translation(Vec3::X * x),
        ));
    }

    let mut runner = builder.start().unwrap();
    let output = runner.step_frames(4, Duration::from_millis(16)).unwrap();
    assert_eq!(
        output
            .report
            .world_instances(RenderFrameTarget::Image(image)),
        3
    );
    let rgba = runner.readback_primary(&output).unwrap();
    let mut covered = [0; 3];
    for (index, pixel) in rgba.as_chunks::<4>().0.iter().enumerate() {
        let region = (index % extent.width as usize) / 64;
        if pixel[region] > 210 && (0..3).all(|ch| ch == region || pixel[ch] < 120) {
            covered[region] += 1;
        }
    }
    assert!(
        covered.iter().all(|&area| area > 120),
        "missing visible geometry: {covered:?}"
    );
    if let Some(path) = std::env::var_os("NARA_PROCEDURAL_GEOMETRY_PNG") {
        runner.write_primary_png(&output, path).unwrap();
    }
    runner.finish().unwrap();
}
