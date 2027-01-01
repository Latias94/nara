use nara_core::{Mat3, Quat, Vec4, camera::rh::proj::directx};

use super::*;

const STROKE: OverlayStroke = OverlayStroke::new(Color::WHITE, 2.0);
const DEPTH: DepthMode3d = DepthMode3d::DepthDimmed {
    occluded_alpha_scale: 0.3,
};

#[test]
fn box_and_segment_keep_the_affine_pose() {
    let pose = Affine3A::from_scale_rotation_translation(
        Vec3::new(2.0, -3.0, 4.0),
        Quat::from_rotation_z(FRAC_PI_2),
        Vec3::new(4.0, -2.0, 1.0),
    );
    let half_extents = Vec3::new(0.5, 1.0, 2.0);
    assert_eq!(
        collider_3d_primitives(pose, ColliderOverlay3d::Box { half_extents }, STROKE, DEPTH),
        [OverlayPrimitive3d::BoxWire {
            min: -half_extents,
            max: half_extents,
            transform: pose.into(),
            stroke: STROKE,
            depth: DEPTH,
        }]
    );
    let (start, end) = (Vec3::X, Vec3::Y);
    assert_eq!(
        collider_3d_primitives(
            pose,
            ColliderOverlay3d::Segment { start, end },
            STROKE,
            DEPTH
        ),
        [OverlayPrimitive3d::Line {
            from: pose.transform_point3(start),
            to: pose.transform_point3(end),
            stroke: STROKE,
            depth: DEPTH,
        }]
    );
}

#[test]
fn sphere_keeps_three_orthogonal_rings_under_a_similarity_transform() {
    let center = Vec3::new(2.0, 3.0, 4.0);
    let rotation = Quat::from_rotation_y(0.7);
    let pose = Affine3A::from_scale_rotation_translation(Vec3::splat(2.0), rotation, center);
    let rings = collider_3d_primitives(
        pose,
        ColliderOverlay3d::Sphere { radius: 1.5 },
        STROKE,
        DEPTH,
    );
    assert_eq!(rings.len(), 3);
    for (ring, axis) in rings.into_iter().zip([Vec3::Z, Vec3::Y, Vec3::X]) {
        let OverlayPrimitive3d::Ring {
            center: drawn,
            normal,
            radius,
            stroke,
            depth,
        } = ring
        else {
            panic!("expected a sphere section ring");
        };
        assert_eq!(drawn, center);
        assert!(normal.abs_diff_eq(rotation * axis, 1.0e-6));
        assert!((radius - 3.0).abs() < 1.0e-6);
        assert_eq!((stroke, depth), (STROKE, DEPTH));
    }
}

#[test]
fn transformed_sphere_sections_form_closed_curves_under_scale_and_shear() {
    let pose = Affine3A::from_mat3_translation(
        Mat3::from_cols(Vec3::X * 2.0, Vec3::X + Vec3::Y, Vec3::Z * 3.0),
        Vec3::new(2.0, 3.0, 4.0),
    );
    let primitives = collider_3d_primitives(
        pose,
        ColliderOverlay3d::Sphere { radius: 1.0 },
        STROKE,
        DEPTH,
    );
    let inverse = pose.inverse();
    assert_eq!(primitives.len(), 3 * RING_SEGMENTS);
    for (ring, normal_axis) in primitives
        .as_chunks::<RING_SEGMENTS>()
        .0
        .iter()
        .zip([2, 1, 0])
    {
        for (line, next) in ring.iter().zip(ring.iter().cycle().skip(1)) {
            let OverlayPrimitive3d::Line { from, to, .. } = *line else {
                panic!("expected a segment on an affine curve");
            };
            assert!(matches!(*next, OverlayPrimitive3d::Line { from, .. } if from == to));
            let local = inverse.transform_point3(from);
            assert!(local[normal_axis].abs() < 1.0e-6);
            assert!((local.length() - 1.0).abs() < 1.0e-6);
        }
    }
}

#[test]
fn cylinder_and_cone_draw_the_caps_and_four_sides() {
    for (shape, cone, ring_count) in [
        (
            ColliderOverlay3d::Cylinder {
                half_height: 2.0,
                radius: 1.0,
            },
            false,
            2,
        ),
        (
            ColliderOverlay3d::Cone {
                half_height: 2.0,
                radius: 1.0,
            },
            true,
            1,
        ),
    ] {
        let primitives = collider_3d_primitives(Affine3A::IDENTITY, shape, STROKE, DEPTH);
        assert_eq!(primitives.len(), ring_count + 4);
        for (&ring, center) in primitives[..ring_count]
            .iter()
            .zip([Vec3::NEG_Y * 2.0, Vec3::Y * 2.0])
        {
            assert_eq!(
                ring,
                OverlayPrimitive3d::Ring {
                    center,
                    normal: Vec3::Y,
                    radius: 1.0,
                    stroke: STROKE,
                    depth: DEPTH
                }
            );
        }
        for (line, axis) in primitives[ring_count..].iter().zip(RADIAL_AXES) {
            let base = axis - Vec3::Y * 2.0;
            let (from, to) = if cone {
                (Vec3::Y * 2.0, base)
            } else {
                (base, Vec3::Y * 2.0 + axis)
            };
            assert_eq!(
                *line,
                OverlayPrimitive3d::Line {
                    from,
                    to,
                    stroke: STROKE,
                    depth: DEPTH
                }
            );
        }
    }
}

#[test]
fn capsule_draws_two_hemispheres_about_the_cap_centers() {
    let shape = ColliderOverlay3d::Capsule {
        half_height: 2.0,
        radius: 1.0,
    };
    let primitives = collider_3d_primitives(Affine3A::IDENTITY, shape, STROKE, DEPTH);
    assert_eq!(primitives.len(), 2 + 4 + 4 * CAP_SEGMENTS);
    for (ring, y) in primitives[..2].iter().zip([-2.0, 2.0]) {
        assert_eq!(
            *ring,
            OverlayPrimitive3d::Ring {
                center: Vec3::Y * y,
                normal: Vec3::Y,
                radius: 1.0,
                stroke: STROKE,
                depth: DEPTH
            }
        );
    }
    for (line, side) in primitives[2..6].iter().zip(RADIAL_AXES) {
        assert_eq!(
            *line,
            OverlayPrimitive3d::Line {
                from: side - Vec3::Y * 2.0,
                to: side + Vec3::Y * 2.0,
                stroke: STROKE,
                depth: DEPTH
            }
        );
    }
    for (arc, (plane_axis, sign)) in primitives[6..].as_chunks::<CAP_SEGMENTS>().0.iter().zip([
        (2, -1.0),
        (2, 1.0),
        (0, -1.0),
        (0, 1.0),
    ]) {
        let center = Vec3::Y * (2.0 * sign);
        let mut touches_pole = false;
        for line in arc {
            let OverlayPrimitive3d::Line { from, to, .. } = *line else {
                panic!("expected a cap meridian segment");
            };
            for point in [from, to] {
                assert!(point.y * sign >= 2.0);
                assert_eq!(point[plane_axis], 0.0);
                assert!(((point - center).length() - 1.0).abs() < 1.0e-6);
                touches_pole |= (point.y * sign - 3.0).abs() < 1.0e-6;
            }
        }
        assert!(touches_pole);
    }
    assert_eq!(
        collider_3d_primitives(
            Affine3A::IDENTITY,
            ColliderOverlay3d::Capsule {
                half_height: 0.0,
                radius: 1.5,
            },
            STROKE,
            DEPTH,
        ),
        collider_3d_primitives(
            Affine3A::IDENTITY,
            ColliderOverlay3d::Sphere { radius: 1.5 },
            STROKE,
            DEPTH,
        )
    );
}

#[test]
fn colliders_skip_singular_poses_and_invalid_dimensions() {
    let sphere = ColliderOverlay3d::Sphere { radius: 1.0 };
    for pose in [
        Affine3A::from_scale(Vec3::new(1.0, 0.0, 1.0)),
        Affine3A::from_translation(Vec3::splat(f32::NAN)),
        Affine3A::from_scale(Vec3::splat(f32::INFINITY)),
    ] {
        assert!(collider_3d_primitives(pose, sphere, STROKE, DEPTH).is_empty());
    }
    for shape in [
        ColliderOverlay3d::Box {
            half_extents: Vec3::new(1.0, 0.0, 1.0),
        },
        ColliderOverlay3d::Box {
            half_extents: Vec3::splat(f32::INFINITY),
        },
        ColliderOverlay3d::Sphere { radius: -1.0 },
        ColliderOverlay3d::Capsule {
            half_height: -0.5,
            radius: 1.0,
        },
        ColliderOverlay3d::Capsule {
            half_height: f32::NAN,
            radius: 1.0,
        },
        ColliderOverlay3d::Cylinder {
            half_height: 1.0,
            radius: 0.0,
        },
        ColliderOverlay3d::Cone {
            half_height: -1.0,
            radius: 1.0,
        },
        ColliderOverlay3d::Segment {
            start: Vec3::ZERO,
            end: Vec3::ZERO,
        },
        ColliderOverlay3d::Segment {
            start: Vec3::ZERO,
            end: Vec3::splat(f32::NAN),
        },
    ] {
        assert!(collider_3d_primitives(Affine3A::IDENTITY, shape, STROKE, DEPTH).is_empty());
    }
    let invalid_stroke = OverlayStroke::new(Color::WHITE, f32::NAN);
    assert!(collider_3d_primitives(Affine3A::IDENTITY, sphere, invalid_stroke, DEPTH).is_empty());
}

#[test]
fn bones_draw_a_collar_and_highlight_selection() {
    let parent = Vec3::new(1.0, 2.0, 3.0);
    let child = parent + Vec3::Y * 10.0;
    let normal = BoneOverlay3d {
        parent,
        child,
        selected: false,
    };
    let idle = skeleton_3d_primitives(&[normal], DEPTH);
    let selected = skeleton_3d_primitives(
        &[BoneOverlay3d {
            selected: true,
            ..normal
        }],
        DEPTH,
    );
    assert_eq!(idle.len(), 12);
    assert_eq!(selected.len(), 12);
    let collar_center = parent + Vec3::Y * 2.0;
    let mut collar = Vec::new();
    for (edges, highlighted) in idle
        .as_chunks::<3>()
        .0
        .iter()
        .zip(selected.as_chunks::<3>().0.iter())
    {
        let [
            OverlayPrimitive3d::Line {
                from,
                to: corner,
                stroke,
                depth,
            },
            OverlayPrimitive3d::Line {
                from: to_child,
                to: tip,
                ..
            },
            OverlayPrimitive3d::Line {
                from: rim_start,
                to: rim_end,
                ..
            },
        ] = edges
        else {
            panic!("expected three edges at each collar corner");
        };
        assert_eq!(
            (*from, *to_child, *tip, *rim_start, *depth),
            (parent, *corner, child, *corner, DEPTH)
        );
        assert_eq!((corner.y, rim_end.y), (collar_center.y, collar_center.y));
        assert!(((*corner - collar_center).length() - 1.0).abs() < 1.0e-6);
        assert!(((*rim_end - *corner).length() - 2.0_f32.sqrt()).abs() < 1.0e-6);
        let OverlayPrimitive3d::Line {
            from: selected_from,
            to: selected_corner,
            stroke: selected_stroke,
            ..
        } = highlighted[0]
        else {
            panic!("expected a highlighted edge");
        };
        assert_eq!((selected_from, selected_corner), (parent, *corner));
        assert!(selected_stroke.width_px > stroke.width_px);
        assert_ne!(selected_stroke.color, stroke.color);
        collar.push(*corner);
    }
    assert_eq!(collar.into_iter().sum::<Vec3>() / 4.0, collar_center);

    let mixed = skeleton_3d_primitives(
        &[
            BoneOverlay3d {
                selected: true,
                ..normal
            },
            normal,
        ],
        DEPTH,
    );
    assert_eq!(&mixed[..12], idle.as_slice());
    assert_eq!(&mixed[12..], selected.as_slice());
}

#[test]
fn short_bones_keep_a_joint_marker_and_nonfinite_bones_are_skipped() {
    let parent = Vec3::ONE;
    let invalid = BoneOverlay3d {
        parent,
        child: Vec3::splat(f32::NAN),
        selected: false,
    };
    for child in [parent, parent + Vec3::X * 1.0e-6] {
        let joint = BoneOverlay3d {
            parent,
            child,
            selected: true,
        };
        let primitives = skeleton_3d_primitives(&[invalid, joint], DEPTH);
        assert_eq!(primitives.len(), 3);
        for (line, axis) in primitives.into_iter().zip(AXES) {
            let OverlayPrimitive3d::Line {
                from, to, depth, ..
            } = line
            else {
                panic!("expected a joint marker segment");
            };
            assert!(((from + to) * 0.5).abs_diff_eq(parent, 1.0e-6));
            assert!((to - from).abs_diff_eq(axis * 0.05, 1.0e-6));
            assert_eq!(depth, DEPTH);
        }
    }
}

#[test]
fn navmesh_fills_faces_and_classifies_their_undirected_perimeters() {
    let vertices = [
        Vec3::ZERO,
        Vec3::X,
        Vec3::X + Vec3::Z,
        Vec3::Z,
        Vec3::X * 2.0,
        Vec3::splat(f32::NAN),
    ];
    let polygons: &[&[u32]] = &[
        &[0, 1, 2, 3],
        &[2, 1, 4],
        &[0, 1, u32::MAX],
        &[1, 4, 5],
        &[0, 3, 0],
        &[0, 4],
    ];
    let y_offset = 0.125;
    let fill = Color::rgba(0.1, 0.8, 0.2, 0.35);
    let interior = OverlayStroke::new(Color::rgb(0.0, 0.5, 1.0), 1.0);
    let primitives =
        navmesh_3d_primitives(&vertices, polygons, fill, interior, STROKE, y_offset, DEPTH);
    assert_eq!(
        primitives,
        NavMeshOverlay3d {
            vertices: &vertices,
            polygons
        }
        .primitives(fill, interior, STROKE, y_offset, DEPTH)
    );

    let point = |index: usize| vertices[index] + Vec3::Y * y_offset;
    assert_eq!(primitives.len(), 9);
    assert_eq!(
        primitives[..3],
        [[0, 1, 2], [0, 2, 3], [2, 1, 4]].map(|indices| OverlayPrimitive3d::Triangle {
            corners: indices.map(point),
            color: fill,
            depth: DEPTH,
        })
    );
    for (line, (a, b, stroke)) in primitives[3..].iter().zip([
        (1, 2, interior),
        (0, 1, STROKE),
        (0, 3, STROKE),
        (1, 4, STROKE),
        (2, 3, STROKE),
        (2, 4, STROKE),
    ]) {
        assert_eq!(
            *line,
            OverlayPrimitive3d::Line {
                from: point(a),
                to: point(b),
                stroke,
                depth: DEPTH
            }
        );
    }
}

#[test]
fn navmesh_skips_degenerate_triangles_and_counts_an_edge_once_per_polygon() {
    let vertices = [Vec3::ZERO, Vec3::X, Vec3::X * 2.0, Vec3::Z];
    let polygons: &[&[u32]] = &[&[0, 1, 0, 1, 2, 3, 3]];
    let primitives = navmesh_3d_primitives(
        &vertices,
        polygons,
        Color::WHITE,
        OverlayStroke::new(Color::BLACK, 1.0),
        STROKE,
        0.0,
        DEPTH,
    );
    assert_eq!(primitives.len(), 5);
    assert_eq!(
        primitives[0],
        OverlayPrimitive3d::Triangle {
            corners: [vertices[0], vertices[2], vertices[3]],
            color: Color::WHITE,
            depth: DEPTH,
        }
    );
    assert!(primitives[1..].iter().all(|line| matches!(line, OverlayPrimitive3d::Line { from, to, stroke, .. } if from != to && *stroke == STROKE)));
    assert!(
        navmesh_3d_primitives(
            &vertices,
            polygons,
            Color::WHITE,
            STROKE,
            STROKE,
            f32::NAN,
            DEPTH
        )
        .is_empty()
    );
}

#[test]
fn directional_light_emits_four_parallel_arrows_from_its_ring() {
    let position = Vec3::new(2.0, 3.0, 4.0);
    let color = Color::rgb(0.9, 0.7, 0.1);
    let primitives = light_3d_primitives(
        LightOverlay3d::Directional {
            position,
            direction: Vec3::NEG_Z * 7.0,
            color,
            length: 10.0,
        },
        DEPTH,
    );
    assert_eq!(primitives.len(), 5);
    assert_eq!(
        primitives[0],
        OverlayPrimitive3d::Ring {
            center: position,
            normal: Vec3::NEG_Z,
            radius: 2.0,
            stroke: OverlayStroke::new(color, 1.5),
            depth: DEPTH,
        }
    );
    let mut origins = Vec::new();
    for &arrow in &primitives[1..] {
        let OverlayPrimitive3d::Arrow {
            origin,
            direction,
            length,
            head_length,
            head_radius,
            color: drawn,
            depth,
            ..
        } = arrow
        else {
            panic!("expected a directional ray with an arrowhead");
        };
        assert_eq!(
            (direction, length, drawn, depth),
            (Vec3::NEG_Z, 10.0, color, DEPTH)
        );
        assert!(head_length > 0.0 && head_length < length && head_radius > 0.0);
        assert_eq!(origin.z, position.z);
        assert_eq!((origin - position).length(), 2.0);
        assert!(!origins.contains(&origin));
        origins.push(origin);
    }
    assert_eq!(origins.into_iter().sum::<Vec3>() / 4.0, position);
}

#[test]
fn point_light_draws_range_rings_and_a_center_cross() {
    let position = Vec3::new(2.0, 3.0, 4.0);
    let color = Color::rgb(0.25, 0.5, 1.0);
    let primitives = light_3d_primitives(
        LightOverlay3d::Point {
            position,
            range: 5.0,
            color,
        },
        DEPTH,
    );
    assert_eq!(primitives.len(), 6);
    let stroke = OverlayStroke::new(color, 1.5);
    for (i, axis) in AXES.into_iter().enumerate() {
        assert_eq!(
            primitives[i],
            OverlayPrimitive3d::Ring {
                center: position,
                normal: axis,
                radius: 5.0,
                stroke,
                depth: DEPTH
            }
        );
        assert_eq!(
            primitives[i + 3],
            OverlayPrimitive3d::Line {
                from: position - axis * 0.5,
                to: position + axis * 0.5,
                stroke,
                depth: DEPTH
            }
        );
    }
}

#[test]
fn spot_cone_rims_follow_the_light_range_and_inner_falloff() {
    let position = Vec3::new(1.0, 2.0, 3.0);
    let color = Color::rgba(1.0, 0.75, 0.25, 0.8);
    let outer_angle = PI / 3.0;
    let spot = |inner_angle| LightOverlay3d::Spot {
        position,
        direction: Vec3::Y * 2.0,
        range: 4.0,
        inner_angle,
        outer_angle,
        color,
    };
    let primitives = light_3d_primitives(spot(PI / 6.0), DEPTH);
    assert_eq!(primitives.len(), 6);
    for (index, y, radius, alpha) in [
        (0, 2.0, 2.0 * 3.0_f32.sqrt(), 0.8),
        (5, 2.0 * 3.0_f32.sqrt(), 2.0, 0.4),
    ] {
        let OverlayPrimitive3d::Ring {
            center,
            normal,
            radius: drawn,
            stroke,
            depth,
        } = primitives[index]
        else {
            panic!("expected a spot cone rim");
        };
        assert!(center.abs_diff_eq(position + Vec3::Y * y, 1.0e-6));
        assert!((drawn - radius).abs() < 1.0e-6);
        assert_eq!(
            (normal, stroke.color, depth),
            (Vec3::Y, Color { a: alpha, ..color }, DEPTH)
        );
    }
    for &line in &primitives[1..5] {
        let OverlayPrimitive3d::Line {
            from,
            to,
            stroke,
            depth,
        } = line
        else {
            panic!("expected a spot ray");
        };
        assert_eq!((from, stroke.color, depth), (position, color, DEPTH));
        assert!((to.y - position.y - 2.0).abs() < 1.0e-6);
        assert!(((to - from).length() - 4.0).abs() < 1.0e-6);
    }
    for angle in [0.0, -0.5, outer_angle, FRAC_PI_2, f32::NAN] {
        assert_eq!(light_3d_primitives(spot(angle), DEPTH), primitives[..5]);
    }
}

#[test]
fn invalid_light_geometry_is_skipped() {
    for light in [
        LightOverlay3d::Directional {
            position: Vec3::ZERO,
            direction: Vec3::ZERO,
            color: Color::WHITE,
            length: 1.0,
        },
        LightOverlay3d::Directional {
            position: Vec3::ZERO,
            direction: Vec3::X,
            color: Color::WHITE,
            length: f32::INFINITY,
        },
        LightOverlay3d::Point {
            position: Vec3::splat(f32::NAN),
            range: 1.0,
            color: Color::WHITE,
        },
        LightOverlay3d::Point {
            position: Vec3::ONE,
            range: -1.0,
            color: Color::WHITE,
        },
        LightOverlay3d::Point {
            position: Vec3::ONE,
            range: 1.0,
            color: Color::rgb(f32::NAN, 1.0, 1.0),
        },
    ] {
        assert!(light_3d_primitives(light, DEPTH).is_empty());
    }
    for (direction, outer_angle) in [
        (Vec3::splat(f32::NAN), 1.0),
        (Vec3::Z, 0.0),
        (Vec3::Z, 2.0),
        (Vec3::Z, f32::NAN),
    ] {
        let spot = LightOverlay3d::Spot {
            position: Vec3::ZERO,
            direction,
            range: 1.0,
            inner_angle: 0.0,
            outer_angle,
            color: Color::WHITE,
        };
        assert!(light_3d_primitives(spot, DEPTH).is_empty());
    }
}

#[test]
fn camera_frusta_cover_finite_reverse_z_and_cap_infinite_far_planes() {
    for (projection, near, far_z, far_distance) in [
        (
            directx::perspective(FRAC_PI_2, 1.0, 32.0, 0.125),
            0.125,
            0.0,
            32.0,
        ),
        (
            directx::perspective(FRAC_PI_2, 1.0, 20_000.0, 0.01),
            0.01,
            0.0,
            20_000.0,
        ),
        (
            directx::orthographic(-4.0, 4.0, -3.0, 3.0, 32.0, 0.125),
            0.125,
            0.0,
            32.0,
        ),
        (
            directx::perspective_infinite_reverse(FRAC_PI_2, 1.0, 0.125),
            0.125,
            0.001,
            125.0,
        ),
    ] {
        let inverse = projection.inverse();
        let expected = [OverlayPrimitive3d::BoxWire {
            min: Vec3::new(-1.0, -1.0, far_z),
            max: Vec3::ONE,
            transform: inverse,
            stroke: STROKE,
            depth: DEPTH,
        }];
        assert_eq!(
            camera_frustum_3d_primitives(inverse, STROKE, DEPTH),
            expected
        );
        assert_eq!(
            camera_frustum_3d_primitives(-inverse, STROKE, DEPTH),
            expected
        );
        for (z, distance) in [(1.0, near), (far_z, far_distance)] {
            let tolerance = 1.0e-4_f32.max(distance * 1.0e-3);
            for x in [-1.0, 1.0] {
                for y in [-1.0, 1.0] {
                    let corner = inverse.project_point3(Vec3::new(x, y, z));
                    assert!(corner.is_finite());
                    assert!((corner.z + distance).abs() < tolerance);
                }
            }
        }
    }
}

#[test]
fn invalid_frusta_cannot_emit_nonfinite_or_mixed_sign_corners() {
    let mixed_w = Mat4::from_cols(Vec4::X, Vec4::Y, Vec4::Z - 2.0 * Vec4::W, Vec4::W);
    let nonfinite = Mat4::from_translation(Vec3::splat(f32::NAN));
    for inverse in [Mat4::ZERO, mixed_w, nonfinite] {
        assert!(camera_frustum_3d_primitives(inverse, STROKE, DEPTH).is_empty());
    }
}

fn assert_all_primitives_finite(primitives: &[OverlayPrimitive3d]) {
    assert!(!primitives.is_empty());
    for primitive in primitives {
        match *primitive {
            OverlayPrimitive3d::Line {
                from, to, stroke, ..
            } => {
                assert!(from.is_finite() && to.is_finite() && from != to);
                assert!(stroke.width_px.is_finite() && stroke.width_px > 0.0);
            }
            OverlayPrimitive3d::Ring {
                center,
                normal,
                radius,
                stroke,
                ..
            } => {
                assert!(
                    center.is_finite() && normal.is_finite() && radius.is_finite() && radius > 0.0
                );
                assert!(valid_stroke(stroke));
            }
            OverlayPrimitive3d::Arrow {
                origin,
                direction,
                length,
                head_length,
                head_radius,
                shaft_width_px,
                color,
                ..
            } => {
                assert!(origin.is_finite() && direction.is_finite());
                assert!(length.is_finite() && length > 0.0);
                assert!(
                    head_length.is_finite()
                        && head_length > 0.0
                        && head_radius.is_finite()
                        && head_radius > 0.0
                );
                assert!(valid_stroke(OverlayStroke::new(color, shaft_width_px)));
            }
            OverlayPrimitive3d::BoxWire {
                min,
                max,
                transform,
                ..
            } => {
                assert!(min.is_finite() && max.is_finite() && transform.is_finite());
            }
            _ => {}
        }
    }
}

#[test]
fn joint_overlay_emits_finite_anchors_axis_and_angular_limits_and_rejects_invalid() {
    let primitives = joint_3d_primitives(
        JointOverlay3d {
            anchor_a: Vec3::new(0.0, 1.0, 0.0),
            anchor_b: Vec3::new(0.5, 1.0, 0.0),
            axis: Vec3::Y,
            angular_limits: Some((-FRAC_PI_2, FRAC_PI_2)),
            scale: 0.6,
            selected: true,
        },
        DEPTH,
    );
    assert_all_primitives_finite(&primitives);
    assert!(primitives.iter().any(|p| matches!(
        p,
        OverlayPrimitive3d::Arrow { direction, .. }
            if direction.abs_diff_eq(Vec3::Y, 1e-6)
    )));

    assert!(
        joint_3d_primitives(
            JointOverlay3d {
                anchor_a: Vec3::ZERO,
                anchor_b: Vec3::X,
                axis: Vec3::ZERO,
                angular_limits: None,
                scale: 0.5,
                selected: false,
            },
            DEPTH
        )
        .is_empty()
    );
    assert!(
        joint_3d_primitives(
            JointOverlay3d {
                anchor_a: Vec3::splat(f32::NAN),
                anchor_b: Vec3::X,
                axis: Vec3::Y,
                angular_limits: None,
                scale: 0.5,
                selected: false,
            },
            DEPTH
        )
        .is_empty()
    );
}

#[test]
fn character_clearance_and_doorway_overlays_color_green_vs_red_with_finite_geometry() {
    let clear_primitives = character_clearance_3d_primitives(
        CharacterClearanceOverlay3d {
            center: Vec3::new(0.0, 0.95, 0.0),
            half_height: 0.5,
            radius: 0.45,
            clear: true,
            clearance_deficit: 0.0,
            contact_point: None,
            contact_normal: None,
            block_kind: None,
        },
        DEPTH,
    );
    assert_all_primitives_finite(&clear_primitives);
    assert!(clear_primitives.iter().any(|p| matches!(
        p,
        OverlayPrimitive3d::Ring { stroke, .. } if stroke.color.g > stroke.color.r
    )));

    let blocked_primitives = character_clearance_3d_primitives(
        CharacterClearanceOverlay3d {
            center: Vec3::new(0.0, 0.95, 0.0),
            half_height: 0.5,
            radius: 0.45,
            clear: false,
            clearance_deficit: 0.15,
            contact_point: Some(Vec3::new(-0.35, 0.95, 0.0)),
            contact_normal: Some(Vec3::X),
            block_kind: Some(ClearanceBlockKind3d::Radius),
        },
        DEPTH,
    );
    assert_all_primitives_finite(&blocked_primitives);
    assert!(blocked_primitives.len() > clear_primitives.len());
    assert!(blocked_primitives.iter().any(|p| matches!(
        p,
        OverlayPrimitive3d::Ring { stroke, .. } if stroke.color.r > stroke.color.g
    )));
    assert!(blocked_primitives.iter().any(|p| matches!(
        p,
        OverlayPrimitive3d::Arrow { origin, direction, .. }
            if origin.abs_diff_eq(Vec3::new(-0.35, 0.95, 0.0), 1e-6)
                && direction.abs_diff_eq(Vec3::X, 1e-6)
    )));

    let walkable_door = doorway_callout_3d_primitives(
        DoorwayCalloutOverlay3d {
            center: Vec3::ZERO,
            width_axis: Vec3::X,
            opening_width: 1.2,
            opening_height: 2.1,
            required_width: 0.9,
            required_height: 1.9,
            walkable: true,
        },
        DEPTH,
    );
    assert_all_primitives_finite(&walkable_door);
    assert_eq!(walkable_door.len(), 4);

    let blocked_door = doorway_callout_3d_primitives(
        DoorwayCalloutOverlay3d {
            center: Vec3::ZERO,
            width_axis: Vec3::X,
            opening_width: 0.7,
            opening_height: 1.65,
            required_width: 0.9,
            required_height: 1.9,
            walkable: false,
        },
        DEPTH,
    );
    assert_all_primitives_finite(&blocked_door);
    assert!(blocked_door.len() > walkable_door.len());
}

#[test]
fn joint_arrow_skips_underflowed_head_dimensions() {
    let joint = JointOverlay3d {
        anchor_a: Vec3::ZERO,
        anchor_b: Vec3::X,
        axis: Vec3::Y,
        angular_limits: None,
        scale: f32::from_bits(1),
        selected: false,
    };
    let primitives = joint_3d_primitives(joint, DEPTH);
    assert!(
        !primitives
            .iter()
            .any(|p| matches!(p, OverlayPrimitive3d::Arrow { .. }))
    );
}
